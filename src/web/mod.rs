pub mod account;
mod chat;
pub mod errors;
mod live;
pub mod markdown;
mod runs;
mod turn;

use std::convert::Infallible;

use axum::Router;
use axum::extract::FromRequestParts;
use axum::http::Method;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use oc_kit::auth::CurrentUser;
use oc_kit::identity::User;
use oc_kit::identity::extract::AuthRejection;
use oc_kit::prefs::{PagePrefs, Prefs, PrefsSource};
use oc_kit::ui::{Html, Page, Profile, TopBar};

pub use chat::SentKeys;

use crate::state::{AppState, BRANDING};

pub fn routes() -> Router<AppState> {
    Router::new().merge(chat::routes()).merge(live::routes()).merge(runs::routes()).merge(account::routes())
}

/// Everything a signed-in page needs to render its shell.
pub struct Ctx {
    pub user: User,
    pub prefs: Prefs,
    pub source: PrefsSource,
}

impl FromRequestParts<AppState> for Ctx {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        let user = CurrentUser::from_request_parts(parts, st).await.map_err(|refused| match refused {
            // The address of an action is no page to come back to.
            AuthRejection::SignIn { .. } if parts.method != Method::GET => AuthRejection::SignIn { next: "/".into() },
            refused => refused,
        });
        let CurrentUser(user) = user.map_err(IntoResponse::into_response)?;
        let PagePrefs(prefs, source) =
            PagePrefs::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        Ok(Ctx { user, prefs, source })
    }
}

/// Whether the request comes from htmx, which wants a fragment and no redirect.
pub struct Hx(pub bool);

impl<S: Sync> FromRequestParts<S> for Hx {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Hx(parts.headers.contains_key("hx-request")))
    }
}

/// `trail` leads from the start page to this one, as (address, text).
pub fn workbench(st: &AppState, ctx: &Ctx, trail: &[(String, String)], title: &str, body: Html) -> Page {
    let mut top = TopBar::new(BRANDING, "/", ctx.prefs, Some(ctx.user.clone()));
    top.breadcrumb = trail.to_vec();
    let mut page = Page::new(title, Profile::Workbench, top, body, ctx.source);
    page.extra_css = vec![st.assets.url("kuang.css")];
    page.shortcuts = vec![("?", "Show shortcuts"), ("Esc", "Close the open layer")];
    page
}
