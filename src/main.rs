use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};
use kuang::config::{APP, Settings};
use kuang::config_file::{deployment, read, settings};
use kuang::sandbox::{self, Sandbox, policy};
use kuang::service::Service;
use kuang::{Error, app, client, db, eval};
use oc_kit::OcError;
use oc_kit::config::OcConfig;
use oc_kit::identity::{password, users};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

/// How the server ends for a restart. systemd takes it for a failure, after which the unit starts it again.
const RESTART: u8 = 75;
/// For the requests that are still being answered once no run is worked on any more.
const LAST_REQUESTS: Duration = Duration::from_secs(2);

#[derive(Parser)]
#[command(name = "kuang", version, about = "A personal agent with a web chat and a terminal client")]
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
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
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
        Command::CheckConfig => check_config(config).map(|()| ExitCode::SUCCESS),
        Command::Serve => {
            // First, because a signal that comes before this ends the process as if it had crashed.
            let stopping = stop_on_signal()?;
            tokio::select! {
                biased;
                () = stopping.cancelled() => Ok(ExitCode::SUCCESS),
                ready = prepare(config) => serve(ready?, stopping.clone()).await,
            }
        }
        Command::SandboxRun | Command::SandboxExec | Command::Client(_) => Err(Error::Impossible),
        Command::Eval(command) => eval::run(config, command).await.map(|()| ExitCode::SUCCESS),
        Command::User(UserCommand::Add { username, admin, display_name }) => {
            let (pool, data) = open(config).await?;
            let pw = password::generate(20);
            let name = display_name.unwrap_or_else(|| username.clone());
            users::create(&pool, &username, &name, admin, Some(&pw), OffsetDateTime::now_utc()).await?;
            println!("Created {username} in {}. Password (shown once): {pw}", data.display());
            Ok(ExitCode::SUCCESS)
        }
        Command::User(UserCommand::SetPassword { username }) => {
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

fn confinement(cfg: &OcConfig, settings: &Settings, config: Option<&Path>) -> Result<policy::Policy, Error> {
    let data = cfg.data_dir(APP);
    let mut protected = policy::protected(&data, config);
    protected.extend(policy::secret_files(config)?);
    policy::build(&settings.sandbox, &data.join("workspace"), &protected)
}

fn check_config(config: Option<&Path>) -> Result<(), Error> {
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
    println!("bind={}\npublic_url={}", cfg.bind, deployment(&cfg)?.origin);
    Ok(())
}

fn provisions(cfg: &OcConfig) -> bool {
    cfg.auth.oidc.as_ref().is_some_and(|oidc| oidc.auto_provision)
}

fn add_owner(settings: &Settings) -> String {
    format!("{APP} user add {} --admin", quoted(settings.owner.trim()))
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
        let named = cfg.data_dir.is_some() || std::env::var_os("STATE_DIRECTORY").is_some();
        let root = rustix::process::geteuid().is_root();
        if let Some(reason) = not_of_this_user(config, root).filter(|_| !named) {
            let (data, command) = (data.display(), in_the_unit(config));
            return Err(Error::Config(format!(
                "There is no database in {data}, and {reason}; run this instead:\n{command}"
            )));
        }
        belongs_here(&data, config)?;
    }
    Ok((db::open(&data).await?, data))
}

/// An account in a database that the server does not use would look as if it had been created.
fn belongs_here(data: &Path, config: Option<&Path>) -> Result<(), Error> {
    let in_unit = std::env::var_os("STATE_DIRECTORY").is_some();
    // While the service runs, root can read its credentials too, so being readable proves nothing for them.
    let of_service = |key: &Path| key.starts_with("/run/credentials");
    let foreign = |key: &PathBuf| File::open(key).is_err() || (of_service(key) && !in_unit);
    let Some(key) = policy::secret_files(config)?.into_iter().find(foreign) else { return Ok(()) };
    let advice = if !of_service(&key) {
        "run the command as the user who runs the Kuang server.".to_owned()
    } else if in_unit {
        "start the service once and repeat the command.".to_owned()
    } else {
        format!("run this instead:\n{}", in_the_unit(config))
    };
    let why = if of_service(&key) { "belongs to the service" } else { "cannot be read by this user" };
    Err(Error::Config(format!("There is no database in {}, and {} {why}; {advice}", data.display(), key.display())))
}

/// Why the default data directory is not the one of the server that this config is for.
fn not_of_this_user(config: Option<&Path>, root: bool) -> Option<String> {
    let of_system = |file: &&Path| {
        file.starts_with("/etc/kuang") || file.canonicalize().is_ok_and(|real| real.starts_with("/etc/kuang"))
    };
    match config.filter(of_system) {
        Some(file) => Some(format!("{} belongs to the service", file.display())),
        None => root.then(|| "the service does not run as root".to_owned()),
    }
}

/// This command, as the user and with the data directory of the service.
fn in_the_unit(config: Option<&Path>) -> String {
    let full = |path: &Path| std::path::absolute(path).unwrap_or_else(|_| path.to_owned()).display().to_string();
    let program = std::env::current_exe().unwrap_or_else(|_| APP.into());
    let mut words = vec![quoted(&program.display().to_string())];
    let mut path_follows = false;
    for argument in std::env::args_os().skip(1) {
        let argument = argument.to_string_lossy();
        let word = match (config, argument.strip_prefix("--config=")) {
            (Some(file), Some(_)) => format!("--config={}", full(file)),
            (Some(file), None) if path_follows => full(file),
            _ => argument.to_string(),
        };
        path_follows = argument == "--config";
        // systemd puts variables into the arguments, whatever the shell has quoted.
        words.push(quoted(&word.replace('$', "$$")));
    }
    format!("systemd-run --pty --wait -p DynamicUser=yes -p User={APP} -p StateDirectory={APP} {}", words.join(" "))
}

/// As one word for the shell.
fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_=+:,./@%".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// A server that has begun nothing yet.
struct Ready {
    listener: TcpListener,
    router: Router,
    service: Service,
    origin: String,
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
    // Once more, because a folder that was closed before may show links that lead elsewhere.
    let policy = confinement(&cfg, &settings, config)?;
    let exe = std::env::current_exe()
        .map_err(|e| Error::Config(format!("The program file of Kuang cannot be found: {e}.")))?;
    let sandbox = Sandbox::new(exe, policy, data.join("workspace"));
    let pool = db::open(&data).await?;
    owner_exists(&cfg, &settings, &pool).await?;
    let settings = Arc::new(settings);
    let service = app::service(&cfg, settings.clone(), &data, pool.clone(), sandbox)?;
    let (router, _) = app::build(&cfg, settings, pool, service.clone()).await?;
    Ok(Ready { listener, router, service, origin, _lock: lock })
}

async fn serve(ready: Ready, stopping: CancellationToken) -> Result<ExitCode, Error> {
    let Ready { listener, router, service, origin, _lock } = ready;
    // Only now, so that a start that fails has begun nothing.
    service.resume().await?;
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

/// Cancelled once the process is asked to stop. The signals are caught from here on.
fn stop_on_signal() -> Result<CancellationToken, Error> {
    let mut terminate = signal(SignalKind::terminate()).map_err(OcError::internal)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(OcError::internal)?;
    let stopping = CancellationToken::new();
    let stop = stopping.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {},
            _ = interrupt.recv() => {},
        }
        stop.cancel();
    });
    Ok(stopping)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_the_config_of_the_system_point_to_the_service() {
        let reason = |config: &str, root| not_of_this_user(Some(Path::new(config)), root);
        assert_eq!(
            reason("/etc/kuang/config.toml", false).as_deref(),
            Some("/etc/kuang/config.toml belongs to the service")
        );
        assert!(reason("/home/alice/kuang.toml", true).is_some());
        assert!(not_of_this_user(None, true).is_some());
        for own in ["/home/alice/kuang.toml", "/etc/kuang-alice/config.toml", "config.toml"] {
            assert_eq!(reason(own, false), None);
        }
        assert_eq!(not_of_this_user(None, false), None);
    }
}
