use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::OcError;
use oc_kit::assets::{AssetSet, app_assets, asset_router};
use oc_kit::auth::{AuthState, resource_metadata_router};
use oc_kit::config::OcConfig;
use oc_kit::security::{Limits, secure};
use rust_embed::RustEmbed;
use sqlx::SqlitePool;

use crate::api;
use crate::checks::{Decider, Judges};
use crate::config::{APP, Settings, secrets};
use crate::engine::prompt::Prompts;
use crate::engine::{Engine, EngineParts, Runner};
use crate::error::Error;
use crate::evolution::night::Nights;
use crate::files::Files;
use crate::llm::transcribe::Transcriber;
use crate::llm::{DecisionClient, NamedBackend, Pool};
use crate::memory::embed::Embedder;
use crate::memory::search::Search;
use crate::sandbox::Sandbox;
use crate::service::{Service, ServiceParts};
use crate::state::{AppState, BRANDING};
use crate::store::Store;
use crate::streams::OpenStreams;
use crate::tools::Toolbox;
use crate::tools::path::{Events, ToolPath};
use crate::tools::redact::Redactor;
use crate::web;
use crate::web::SentKeys;

#[derive(RustEmbed)]
#[folder = "assets/"]
#[exclude = "*.test.mjs"]
struct Assets;

/// For the routes under a thread. A `/compact` is answered only once the model has, and a model server is given up
/// after five minutes.
const THREADS_TIMEOUT: Duration = Duration::from_secs(330);

/// For `/api/v1/night`, which is answered after 2 hours at the latest.
const NIGHT_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60 + 60);

/// How many events a page or a client may fall behind.
const EVENTS: usize = 1024;

/// What is logged for a value of `RUST_LOG`. The SDK of Matrix has addresses and requests in lines of every level, so it
/// says nothing unless it is named or everything is wanted.
pub fn log_filter(wanted: Option<&str>) -> String {
    let wanted = wanted.map(str::trim).filter(|wanted| !wanted.is_empty()).unwrap_or("info");
    let is_wanted = |rule: &str| {
        let rule = rule.trim().to_lowercase();
        rule.starts_with("matrix_sdk") || rule == "debug" || rule == "trace"
    };
    if wanted.split(',').any(is_wanted) { wanted.to_owned() } else { format!("{wanted},matrix_sdk=off") }
}

/// Puts together what works on the threads. Nothing begins before `Service::resume`.
pub fn service(
    cfg: &OcConfig,
    settings: Arc<Settings>,
    data: &Path,
    pool: SqlitePool,
    sandbox: Sandbox,
) -> Result<Service, Error> {
    let store = Store::new(pool).owned_by(&settings.owner);
    let redactor = Redactor::new(secrets(cfg, &settings));
    let events = Events::new(EVENTS);
    let prompts = Prompts::load(data)?;
    let shell = sandbox.shell_available().map_err(|reason| reason.to_string());
    let backends = settings
        .backends
        .iter()
        .map(|config| Ok(Arc::new(NamedBackend::new(config)?)))
        .collect::<Result<Vec<_>, Error>>()?;
    // The names have passed `Settings::validate`.
    let pool = |names: &[String]| {
        Pool::new(names.iter().filter_map(|n| backends.iter().find(|b| b.config.name == *n).cloned()).collect())
    };
    let embedder = settings.memory.embeddings.as_ref().map(|settings| Embedder::new(settings, redactor.clone()));
    let embedder = embedder.transpose()?.map(Arc::new);
    let transcriber = settings.transcription.as_ref().map(Transcriber::new).transpose()?;
    let search = Arc::new(Search::new(store.clone(), &settings.owner, embedder.clone()));
    let files = Files::new(data);
    let client = settings.decision.as_ref().map(DecisionClient::new).transpose()?.map(Arc::new);
    let decider = |language: &[String]| {
        let (store, redactor) = (store.clone(), redactor.clone());
        Decider::new(client.clone(), pool(language), data, &settings, store, redactor).map(Arc::new)
    };
    let judge = decider(settings.roles.for_checks())?;
    let tools = Toolbox::new(store.clone(), search.clone(), sandbox, files.clone(), &settings, redactor.clone(), judge);
    let engine = Arc::new(Engine::new(EngineParts {
        store: store.clone(),
        base: pool(&settings.roles.base),
        compaction: pool(&settings.roles.compaction),
        translation: pool(&settings.roles.translation),
        judging: pool(&settings.roles.checks),
        judges: Judges::new(data, &settings, store.clone(), redactor.clone())?,
        checks: settings.checks.clone(),
        backends: backends.clone(),
        plain_calls: settings.plain_calls.enabled,
        path: ToolPath::new(store.clone(), tools, settings.clone(), redactor.clone(), events.clone()),
        prompts: prompts.clone(),
        limits: settings.limits.clone(),
        workers: settings.workers.clone(),
        context: settings.context.clone(),
        memory: settings.memory.clone(),
        skills: settings.skills.clone(),
        evolution: settings.evolution.clone(),
        leave_out: settings.left_out(),
        search,
        events,
        redactor: redactor.clone(),
        timezone: settings.timezone.clone(),
    }));
    let runner = Runner::start(engine.clone(), Vec::new());
    let remembering = pool(settings.roles.for_memory());
    let decider = decider(settings.roles.for_memory())?;
    // It is inherited like INVOCATION_ID, but tells a service from a server that was started by hand within one.
    let supervised = std::env::var("SYSTEMD_EXEC_PID").is_ok_and(|pid| pid == std::process::id().to_string());
    Ok(Service::new(ServiceParts {
        store,
        files,
        engine,
        runner,
        settings,
        prompts,
        backends,
        embedder,
        transcriber,
        remembering,
        decider,
        redactor,
        shell,
        nights: Nights::default(),
        supervised,
    }))
}

pub async fn build(
    cfg: &OcConfig,
    settings: Arc<Settings>,
    pool: SqlitePool,
    service: Service,
) -> Result<(Router, AppState), Error> {
    let dep = cfg.deployment()?;
    let auth = AuthState::new(pool.clone(), dep.clone(), cfg.auth.clone(), APP, BRANDING, APP).await?;
    let (assets, assets_router) = assets().clone();
    let (streams, sent) = (OpenStreams::default(), SentKeys::default());
    let st = AppState { pool: pool.clone(), auth: auth.clone(), assets, settings, service, streams, sent };
    let sessions = oc_kit::session::session_layer(&pool, APP, &dep).await?;
    let app = Router::new()
        .route("/healthz", get(health))
        .route("/favicon.ico", get(|st: State<AppState>| icon(st, "favicon.ico", "image/x-icon")))
        .route("/apple-touch-icon.png", get(|st: State<AppState>| icon(st, "apple-touch-icon.png", "image/png")))
        .merge(web::routes())
        .merge(api::router())
        .nest("/auth", oc_kit::auth::router(auth.clone()).with_state(auth.clone()))
        .nest("/_oc/prefs", oc_kit::prefs::prefs_router().with_state(auth.clone()))
        .merge(resource_metadata_router().with_state(auth))
        .with_state(st.clone())
        .fallback(web::errors::not_found)
        .layer(axum::middleware::from_fn_with_state(st.clone(), web::errors::html_errors))
        .layer(sessions)
        .merge(asset_router())
        .merge(assets_router);
    let limits = Limits { body_bytes: 1024 * 1024, ..Limits::default() };
    let threads = Limits { timeout: THREADS_TIMEOUT, ..limits.clone() };
    let night = Limits { timeout: NIGHT_TIMEOUT, ..limits.clone() };
    // The kit matches by the start of the path, so the thread's id cannot be left open to name one route.
    let overrides = vec![("/api/v1/threads", threads.clone()), ("/threads", threads), ("/api/v1/night", night)];
    let limits = Limits { overrides, ..limits };
    // Outermost, so that what the security layers refuse has a sentence too.
    let app = secure(app, &dep, &cfg.trusted_proxies, limits).layer(axum::middleware::from_fn(api::worded_refusals));
    Ok((app, st))
}

async fn health(State(st): State<AppState>) -> Result<&'static str, OcError> {
    sqlx::query!("SELECT 1 AS one").fetch_one(&st.pool).await?;
    Ok("ok")
}

/// Browsers ask for these addresses by themselves, so the pages of the kit, such as the one for signing in, have the
/// icon too.
async fn icon(State(st): State<AppState>, name: &str, kind: &'static str) -> Response {
    let headers = [(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "public, max-age=86400")];
    match st.assets.get(name) {
        Some(data) => (headers, data.into_owned()).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn assets() -> &'static (&'static AssetSet, Router) {
    static ASSETS: OnceLock<(&'static AssetSet, Router)> = OnceLock::new();
    ASSETS.get_or_init(|| app_assets::<Assets>("_kuang"))
}
