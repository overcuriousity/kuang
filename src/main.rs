use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use kuang::config::{APP, Settings};
use kuang::{Error, app, db};
use oc_kit::OcError;
use oc_kit::config::{OcConfig, load, load_for_check};
use oc_kit::identity::{password, users};
use sqlx::SqlitePool;
use time::OffsetDateTime;
use tracing_subscriber::EnvFilter;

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

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_writer(std::io::stderr)
        .init();
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let Error::Kit(OcError::Internal(detail)) = &e {
                tracing::error!(%detail, "internal error");
            }
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), Error> {
    let config = cli.config.as_deref();
    match cli.command.unwrap_or(Command::Serve) {
        Command::CheckConfig => check_config(config),
        Command::Serve => {
            let (cfg, settings, pool) = open(config).await?;
            serve(cfg, settings, pool).await
        }
        Command::User(UserCommand::Add { username, admin, display_name }) => {
            let (_, _, pool) = open(config).await?;
            let pw = password::generate(20);
            let name = display_name.unwrap_or_else(|| username.clone());
            users::create(&pool, &username, &name, admin, Some(&pw), OffsetDateTime::now_utc()).await?;
            println!("Created {username}. Password (shown once): {pw}");
            Ok(())
        }
        Command::User(UserCommand::SetPassword { username }) => {
            let (_, _, pool) = open(config).await?;
            let Some(user) = users::by_username(&pool, &username).await? else {
                return Err(OcError::BadRequest(format!(
                    "There is no user named {username}. Create the account with `kuang user add {username}`."
                ))
                .into());
            };
            let pw = password::generate(20);
            users::set_password(&pool, user.id, &pw).await?;
            println!("New password for {username} (shown once): {pw}");
            Ok(())
        }
    }
}

fn settings(cfg: &OcConfig) -> Result<Settings, Error> {
    let settings: Settings = cfg.app()?;
    settings.validate()?;
    Ok(settings)
}

fn check_config(config: Option<&Path>) -> Result<(), Error> {
    let cfg: OcConfig = load_for_check(APP, config)?;
    settings(&cfg)?;
    println!("bind={}\npublic_url={}", cfg.bind, cfg.deployment()?.origin);
    Ok(())
}

async fn open(config: Option<&Path>) -> Result<(OcConfig, Settings, SqlitePool), Error> {
    let cfg: OcConfig = load(APP, config)?;
    let settings = settings(&cfg)?;
    let pool = db::open(&cfg.data_dir(APP)).await?;
    Ok((cfg, settings, pool))
}

async fn serve(cfg: OcConfig, settings: Settings, pool: SqlitePool) -> Result<(), Error> {
    let (router, _) = app::build(&cfg, settings, pool).await?;
    let listener = tokio::net::TcpListener::bind(cfg.bind)
        .await
        .map_err(|e| Error::Config(format!("Cannot listen on {}: {e}.", cfg.bind)))?;
    tracing::info!("Listening on {}", cfg.deployment()?.origin);
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Ready]);
    spawn_watchdog();
    axum::serve(listener, router.into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await
        .map_err(|e| OcError::internal(e).into())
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

async fn shutdown() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => return std::future::pending().await,
    };
    tokio::select! {
        _ = ctrl_c => {},
        _ = term.recv() => {},
    }
    let _ = sd_notify::notify(&[sd_notify::NotifyState::Stopping]);
}
