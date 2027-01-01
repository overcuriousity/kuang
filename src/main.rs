use std::ffi::OsString;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};
use kuang::channels::check;
use kuang::channels::running::Messengers;
use kuang::channels::signal;
use kuang::config::{APP, GUESTS, Settings};
use kuang::config_file::{deployment, read, settings};
use kuang::eval::tasks::bench::remove_stale;
use kuang::sandbox::{self, Sandbox, policy};
use kuang::service::Service;
use kuang::signals::{Hangup, stop_on_signal};
use kuang::{Error, app, beside_service, client, db, eval};
use oc_kit::OcError;
use oc_kit::config::OcConfig;
use oc_kit::identity::{password, users};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// How the server ends for a restart. systemd takes it for a failure, after which the unit starts it again.
const RESTART: u8 = 75;
/// For the requests that are still being answered once no run is worked on any more.
const LAST_REQUESTS: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(name = "kuang", version, about = "况 Kuang, a cybernetically evolving inference harness")]
struct Cli {
    /// TOML config file; KUANG__SECTION__KEY environment variables override it.
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (the default).
    Serve,
    /// Validate the config without touching data; prints bind and public_url.
    CheckConfig,
    /// Manage accounts.
    #[command(subcommand)]
    User(UserCommand),
    /// Measure how good the configured models are.
    #[command(subcommand)]
    Eval(eval::Command),
    #[command(flatten)]
    Client(client::Command),
    /// Supervise one confined operation.
    #[command(hide = true)]
    SandboxRun,
    /// Confine this process, then do the operation.
    #[command(hide = true)]
    SandboxExec,
    /// Become a program that ends with this one's parent.
    #[command(hide = true)]
    SignalRun {
        /// The process of that parent.
        parent: u32,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<OsString>,
    },
}

#[derive(Subcommand)]
enum UserCommand {
    /// Create an account and print its one-time password.
    Add {
        username: String,
        #[arg(long)]
        admin: bool,
        #[arg(long)]
        display_name: Option<String>,
    },
    /// Replace an account's password and print the new one.
    SetPassword { username: String },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // These two handle hostile commands, so they start with no threads, settings or open files.
    match cli.command {
        Some(Command::SandboxRun) => sandbox::child::supervise(),
        Some(Command::SandboxExec) => sandbox::child::confined(),
        Some(Command::SignalRun { parent, command }) => signal::become_program(parent, &command),
        // Before the log is set up, so that nothing the client does ends up in one.
        Some(Command::Client(command)) => {
            if cli.config.is_some() {
                let sentence = "--config is for the server; this command reads only what `kuang login` has saved.";
                Cli::command().error(ErrorKind::ArgumentConflict, sentence).exit();
            }
            client::run(command)
        }
        _ => start(cli),
    }
}

#[tokio::main]
async fn start(cli: Cli) -> ExitCode {
    let wanted = std::env::var(EnvFilter::DEFAULT_ENV).ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_new(app::log_filter(wanted.as_deref()))
                .unwrap_or_else(|_| EnvFilter::new(app::log_filter(None))),
        )
        .with_writer(std::io::stderr)
        .init();
    match run(cli).await {
        Ok(code) => code,
        Err(e) => {
            if let Error::Kit(OcError::Internal(detail)) = &e {
                tracing::error!(%detail, "internal error");
            }
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode, Error> {
    let config = cli.config.as_deref();
    match cli.command.unwrap_or(Command::Serve) {
        Command::CheckConfig => check_config(config).await.map(|()| ExitCode::SUCCESS),
        Command::Serve => {
            // First, because a signal that comes before this ends the process as if it had crashed.
            let stopping = stop_on_signal(Hangup::Ends)?;
            tokio::select! {
                biased;
                () = stopping.cancelled() => Ok(ExitCode::SUCCESS),
                ready = prepare(config) => serve(ready?, stopping.clone()).await,
            }
        }
        Command::SandboxRun | Command::SandboxExec | Command::SignalRun { .. } | Command::Client(_) => {
            Err(Error::Impossible)
        }
        Command::Eval(command) => eval::run(config, command).await.map(|()| ExitCode::SUCCESS),
        Command::User(UserCommand::Add { username, admin, display_name }) => {
            may_sign_in(&username)?;
            let (pool, data) = open(config).await?;
            let pw = password::generate(20);
            let name = display_name.unwrap_or_else(|| username.clone());
            users::create(&pool, &username, &name, admin, Some(&pw), OffsetDateTime::now_utc()).await?;
            println!("Created {username} in {}. Password (shown once): {pw}", data.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::User(UserCommand::SetPassword { username }) => {
            may_sign_in(&username)?;
            let (pool, data) = open(config).await?;
            let Some(user) = users::by_username(&pool, &username).await? else {
                return Err(OcError::BadRequest(format!(
                    "There is no user named {username}. Create the account with `kuang user add {username}`."
                ))
                .into());
            };
            let pw = password::generate(20);
            users::set_password(&pool, user.id, &pw).await?;
            println!("Changed {username} in {}. New password (shown once): {pw}", data.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Whoever could sign in as the guests would read what all of them have written.
fn may_sign_in(username: &str) -> Result<(), Error> {
    if username.trim().eq_ignore_ascii_case(GUESTS) {
        return Err(OcError::BadRequest(format!(
            "{GUESTS} is the account of the guests in Matrix and Signal, and nobody can sign in to it; use another name."
        ))
        .into());
    }
    Ok(())
}

fn confinement(cfg: &OcConfig, settings: &Settings, config: Option<&Path>) -> Result<policy::Policy, Error> {
    let data = cfg.data_dir(APP);
    let mut protected = policy::protected(&data, config);
    protected.extend(policy::secret_files(config)?);
    policy::build(&settings.sandbox, &data.join("workspace"), &protected)
}

async fn check_config(config: Option<&Path>) -> Result<(), Error> {
    let cfg = read(config, true)?;
    let settings = settings(&cfg)?;
    confinement(&cfg, &settings, config)?;
    if provisions(&cfg) {
        // Only a warning, because the data is not looked at here.
        eprintln!(
            "Warning: auth.oidc.auto_provision is on, so the server starts only once the account of app.owner exists; \
             create it with `{}`.",
            add_owner(&settings)
        );
    }
    let (data, of_service) = beside_service::data_of_server(&cfg, config);
    for warning in check::warnings(&settings, &data, of_service).await {
        eprintln!("Warning: {warning}");
    }
    println!("bind={}\npublic_url={}", cfg.bind, deployment(&cfg)?.origin);
    Ok(())
}

fn provisions(cfg: &OcConfig) -> bool {
    cfg.auth.oidc.as_ref().is_some_and(|oidc| oidc.auto_provision)
}

fn add_owner(settings: &Settings) -> String {
    format!("{APP} user add {} --admin", beside_service::quoted(settings.owner.trim()))
}

/// The owner is known by name only, so the name must be taken before strangers can get accounts.
async fn owner_exists(cfg: &OcConfig, settings: &Settings, pool: &SqlitePool) -> Result<(), Error> {
    let owner = settings.owner.trim();
    if !provisions(cfg) || users::by_username(pool, owner).await?.is_some() {
        return Ok(());
    }
    Err(Error::Config(format!(
        "auth.oidc.auto_provision is on and there is no account named {owner}, so whoever signs in first under that \
         name would become the owner; create it with `{}` and start the server again.",
        add_owner(settings)
    )))
}

/// For the commands about accounts. They run outside the service, which may be the only one to have its secrets.
async fn open(config: Option<&Path>) -> Result<(SqlitePool, PathBuf), Error> {
    let cfg = read(config, true)?;
    settings(&cfg)?;
    let data = cfg.data_dir(APP);
    if !db::exists(&data)? {
        beside_service::belongs_here(&cfg, &data, config)?;
    }
    Ok((db::open(&data).await?, data))
}

/// A server that has begun nothing yet.
struct Ready {
    listener: TcpListener,
    router: Router,
    service: Service,
    origin: String,
    data: PathBuf,
    exe: PathBuf,
    /// Held until the server has stopped; the port alone does not stop one that listens elsewhere.
    _lock: File,
}

async fn prepare(config: Option<&Path>) -> Result<Ready, Error> {
    let cfg = read(config, false)?;
    let settings = settings(&cfg)?;
    let origin = deployment(&cfg)?.origin;
    confinement(&cfg, &settings, config)?;
    // Before anything is touched, so that a second server started by mistake fails here.
    let listener =
        TcpListener::bind(cfg.bind).await.map_err(|e| Error::Config(format!("Cannot listen on {}: {e}.", cfg.bind)))?;
    let data = cfg.data_dir(APP);
    db::keep_private(&data)?;
    let lock = db::lock(&data)?;
    remove_stale();
    // Once more, because a folder that was closed before may show links that lead elsewhere.
    let policy = confinement(&cfg, &settings, config)?;
    let exe = std::env::current_exe()
        .map_err(|e| Error::Config(format!("The program file of Kuang cannot be found: {e}.")))?;
    let sandbox = Sandbox::new(exe.clone(), policy, data.join("workspace"));
    let pool = db::open(&data).await?;
    owner_exists(&cfg, &settings, &pool).await?;
    let settings = Arc::new(settings);
    let service = app::service(&cfg, settings.clone(), &data, pool.clone(), sandbox)?;
    let (router, _) = app::build(&cfg, settings, pool, service.clone()).await?;
    Ok(Ready { listener, router, service, origin, data, exe, _lock: lock })
}

async fn serve(ready: Ready, stopping: CancellationToken) -> Result<ExitCode, Error> {
    let Ready { listener, router, service, origin, data, exe, _lock } = ready;
    // Only now, so that a start that fails has begun nothing.
    service.resume().await?;
    let messengers = Messengers::start(service.clone(), &data, exe);
    tracing::info!("Listening on {origin}");
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    spawn_watchdog();
    let app = router.into_make_service_with_connect_info::<std::net::SocketAddr>();
    let ending = CancellationToken::new();
    // It still answers the requests it has begun, so the one that asked for a restart too.
    let server = axum::serve(listener, app).with_graceful_shutdown(ending.clone().cancelled_owned());
    let server = tokio::spawn(server.into_future());
    tokio::select! {
        () = stopping.cancelled() => {},
        () = service.restarting() => tracing::info!("The owner has asked for a restart"),
    }
    ending.cancel();
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
    messengers.shutdown().await;
    service.shutdown().await;
    // Not for longer, because a page that follows a thread keeps its connection open.
    match tokio::time::timeout(LAST_REQUESTS, server).await {
        Ok(Ok(served)) => served.map_err(OcError::internal)?,
        Ok(Err(e)) => return Err(OcError::internal(e).into()),
        Err(_) => {}
    }
    // Whoever stops the server while it restarts wants it to stay down.
    Ok(if stopping.is_cancelled() { ExitCode::SUCCESS } else { ExitCode::from(RESTART) })
}

fn spawn_watchdog() {
    let Some(timeout) = sd_notify::watchdog_enabled() else {
        return;
    };
    let every = timeout / 2;
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let _ = sd_notify::notify(&[sd_notify::NotifyState::Watchdog]);
        }
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use kuang::config::Settings;

    use super::*;

    const README: &str = include_str!("../README.md");

    fn blocks(kind: &str) -> Vec<&'static str> {
        let start = format!("```{kind}\n");
        README.split(&start).skip(1).map(|rest| rest.split("```").next().unwrap()).collect()
    }

    /// As a shell would, for the little that the README uses of one.
    fn words(line: &str) -> Vec<String> {
        let command = line.split(" <").next().unwrap();
        let part = |(index, part): (usize, &str)| match index % 2 {
            0 => part.split_whitespace().map(str::to_owned).collect(),
            _ => vec![part.to_owned()],
        };
        command.split('"').enumerate().flat_map(part).collect()
    }

    #[test]
    fn the_commands_in_the_readme_can_be_given() {
        let in_text = README.split('`').skip(1).step_by(2);
        let lines = blocks("sh").into_iter().flat_map(str::lines).chain(in_text);
        let commands: Vec<&str> = lines.filter(|line| line.starts_with("kuang ")).collect();
        assert!(commands.iter().any(|line| line.contains("eval tasks")), "{commands:?}");
        for command in commands {
            assert!(Cli::try_parse_from(words(command)).is_ok(), "{command}");
        }
    }

    #[test]
    fn the_settings_in_the_readme_can_be_read() {
        let blocks = blocks("toml");
        assert!(blocks.len() >= 3);
        for block in blocks {
            // The service has it, and nothing here.
            let block = block.replace("file:///run/credentials/kuang.service/matrix-password", "password");
            let app = block.parse::<toml::Table>().unwrap()["app"].clone();
            let settings: Settings = app.try_into().unwrap();
            if !settings.owner.is_empty() {
                settings.validate().unwrap();
            }
        }
    }
}
