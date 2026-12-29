//! A file of a conversation, for whoever the conversation belongs to.

use axum::Router;
use axum::extract::State;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG, IF_NONE_MATCH,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use oc_kit::OcError;
use oc_kit::identity::User;

use super::{Ctx, Id};
use crate::error::Error;
use crate::files::{IMAGES, disposition};
use crate::service::Service;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new().route("/files/{id}", get(file))
}

async fn file(ctx: Ctx, State(st): State<AppState>, Id(id): Id, asked: HeaderMap) -> Result<Response, OcError> {
    Ok(respond(&st.service, &ctx.user, id, &asked).await?)
}

/// Only an image keeps its type. Anything else could be a page with a script in it, which would run as this server.
/// As a page, it would also be given the policy of the pages by the kit.
pub(crate) async fn respond(service: &Service, user: &User, id: i64, asked: &HeaderMap) -> Result<Response, Error> {
    let file = service.file(user, id).await?;
    let tag = format!("\"{}\"", file.sha256);
    let shown = IMAGES.contains(&file.mime.as_str());
    let headers = [
        // The page is drawn anew with every event of a run, and asks for its images each time.
        (ETAG, tag.clone()),
        (CACHE_CONTROL, "private, no-cache".to_owned()),
        (CONTENT_TYPE, if shown { file.mime.clone() } else { "application/octet-stream".to_owned() }),
        (CONTENT_DISPOSITION, disposition(&file.name, shown)),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (CONTENT_SECURITY_POLICY, "default-src 'none'; sandbox".to_owned()),
    ];
    if asked.get(IF_NONE_MATCH).is_some_and(|known| known.as_bytes() == tag.as_bytes()) {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }
    Ok((headers, service.content(&file).await?).into_response())
}
