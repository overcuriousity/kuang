use std::sync::Arc;

use axum::extract::FromRef;
use oc_kit::assets::AssetSet;
use oc_kit::auth::{AuthState, Branding};
use sqlx::SqlitePool;

use crate::config::Settings;

pub const BRANDING: Branding = Branding { app_name: "Kuang", logo_svg: include_str!("../assets/logo.svg") };

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub auth: AuthState,
    pub assets: &'static AssetSet,
    pub settings: Arc<Settings>,
}

impl FromRef<AppState> for AuthState {
    fn from_ref(s: &AppState) -> AuthState {
        s.auth.clone()
    }
}
