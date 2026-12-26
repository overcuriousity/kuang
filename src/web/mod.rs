pub mod account;
pub mod errors;

use axum::Router;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::auth::CurrentUser;
use oc_kit::identity::User;
use oc_kit::prefs::{PagePrefs, Prefs, PrefsSource};
use oc_kit::ui::{Html, Icon, Page, Profile, Tab, TopBar};

use crate::state::{AppState, BRANDING};

pub fn routes() -> Router<AppState> {
    Router::new().route("/", get(home)).merge(account::routes())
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
        let CurrentUser(user) =
            CurrentUser::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        let PagePrefs(prefs, source) =
            PagePrefs::from_request_parts(parts, st).await.map_err(IntoResponse::into_response)?;
        Ok(Ctx { user, prefs, source })
    }
}

const NAV: [(&str, Icon, &str); 2] = [("/", Icon::Notes, "Chat"), ("/account", Icon::Account, "Account")];

pub fn workbench(st: &AppState, ctx: &Ctx, current: &str, title: &str, body: Html) -> Page {
    let mut top = TopBar::new(BRANDING, "/", ctx.prefs, Some(ctx.user.clone()));
    top.nav = NAV.iter().map(|(href, icon, label)| Tab::new(*href, *icon, *label, *href == current)).collect();
    let mut page = Page::new(title, Profile::Workbench, top, body, ctx.source);
    page.extra_css = vec![st.assets.url("kuang.css")];
    page
}

async fn home(State(st): State<AppState>, ctx: Ctx) -> Page {
    let body = Html::raw("<div class=\"kg-page\"><p class=\"oc-secondary\">The chat is not available yet.</p></div>");
    workbench(&st, &ctx, "/", "Chat", body)
}
