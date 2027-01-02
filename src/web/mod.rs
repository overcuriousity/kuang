pub mod account;
mod chat;
mod checks;
mod connections;
mod dreams;
pub mod errors;
pub(crate) mod files;
mod learned;
mod live;
mod loops;
pub mod markdown;
mod memories;
mod runs;
mod skills;
mod tasks;
mod turn;
mod workflows;

use std::convert::Infallible;

use axum::Router;
use axum::extract::{Form, FromRequest, FromRequestParts, Path, Request};
use axum::http::Method;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use oc_kit::OcError;
use oc_kit::auth::CurrentUser;
use oc_kit::identity::User;
use oc_kit::identity::extract::AuthRejection;
use oc_kit::prefs::{PagePrefs, Prefs, PrefsSource};
use oc_kit::ui::{Html, Page, Profile, TopBar};

use serde::de::DeserializeOwned;

pub use chat::SentKeys;

use crate::api::sentence;
use crate::error::Error;
use crate::state::{AppState, BRANDING};

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(chat::routes())
        .merge(live::routes())
        .merge(runs::routes())
        .merge(files::routes())
        .merge(tasks::routes())
        .merge(checks::routes())
        .merge(connections::routes())
        .merge(memories::routes())
        .merge(skills::routes())
        .merge(learned::routes())
        .merge(loops::routes())
        .merge(workflows::routes())
        .merge(account::routes())
}

/// For pages that only the owner has: to anyone else they do not exist.
fn owners_only(error: Error) -> OcError {
    match error.into() {
        OcError::Forbidden => OcError::NotFound,
        other => other,
    }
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

/// The number in an address. Without one there is no such page.
pub struct Id(pub i64);

impl<S: Send + Sync> FromRequestParts<S> for Id {
    type Rejection = OcError;

    async fn from_request_parts(parts: &mut Parts, st: &S) -> Result<Self, OcError> {
        let Path(id) = Path::from_request_parts(parts, st).await.map_err(|_| OcError::NotFound)?;
        Ok(Id(id))
    }
}

/// The fields of a form. One that cannot be read is refused with a sentence.
pub struct Fields<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Fields<T> {
    type Rejection = Response;

    async fn from_request(req: Request, st: &S) -> Result<Self, Response> {
        match Form::from_request(req, st).await {
            Ok(Form(fields)) => Ok(Fields(fields)),
            Err(refused) => Err((refused.status(), sentence(refused.status())).into_response()),
        }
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
