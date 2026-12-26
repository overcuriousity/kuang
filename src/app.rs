use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::extract::State;
use axum::routing::get;
use oc_kit::OcError;
use oc_kit::assets::{AssetSet, app_assets, asset_router};
use oc_kit::auth::{AuthState, resource_metadata_router};
use oc_kit::config::OcConfig;
use oc_kit::security::{Limits, secure};
use rust_embed::RustEmbed;
use sqlx::SqlitePool;

use crate::config::{APP, Settings};
use crate::error::Error;
use crate::state::{AppState, BRANDING};
use crate::web;

#[derive(RustEmbed)]
#[folder = "assets/"]
struct Files;

pub async fn build(cfg: &OcConfig, settings: Settings, pool: SqlitePool) -> Result<(Router, AppState), Error> {
    let dep = cfg.deployment()?;
    let auth = AuthState::new(pool.clone(), dep.clone(), cfg.auth.clone(), APP, BRANDING, APP).await?;
    let (assets, assets_router) = assets().clone();
    let st = AppState { pool: pool.clone(), auth: auth.clone(), assets, settings: Arc::new(settings) };
    let sessions = oc_kit::session::session_layer(&pool, APP, &dep).await?;
    let app = Router::new()
        .route("/healthz", get(health))
        .merge(web::routes())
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
    Ok((secure(app, &dep, &cfg.trusted_proxies, limits), st))
}

async fn health(State(st): State<AppState>) -> Result<&'static str, OcError> {
    sqlx::query!("SELECT 1 AS one").fetch_one(&st.pool).await?;
    Ok("ok")
}

fn assets() -> &'static (&'static AssetSet, Router) {
    static ASSETS: OnceLock<(&'static AssetSet, Router)> = OnceLock::new();
    ASSETS.get_or_init(|| app_assets::<Files>("_kuang"))
}
