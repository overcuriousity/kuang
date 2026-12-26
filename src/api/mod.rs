//! The JSON API under /api/v1, for the terminal client and for scripts. Every handler is registered through
//! utoipa-axum, so the description cannot drift from the routes.

mod types;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use futures_util::StreamExt;
use oc_kit::OcError;
use oc_kit::auth::AuthState;
use oc_kit::identity::extract::resolve_user;
use oc_kit::identity::users::User;
use oc_kit::security::rate_limit;
use oc_kit::sse::{SseEvent, sse_response};
use serde::de::DeserializeOwned;
use tower_sessions::Session;
use utoipa::OpenApi;
use utoipa::openapi::path::Operation;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{ContentBuilder, Ref, ResponseBuilder};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::error::Error;
use crate::service::Sent;
use crate::state::AppState;
use crate::tools::path::Envelope;
use types::{
    After, CommandReply, Decision, ErrorBody, EventData, EventKind, Latest, Me, MessageView, OpenThread, Queued,
    RunView, SendMessage, StatusQuery, StatusView, ThreadView,
};

/// Requests a minute from one address, and how many of them may come at once.
const PER_MINUTE: u32 = 120;
const BURST: u32 = 30;
/// Each one holds a connection, of which the server has only so many.
const STREAMS: usize = 16;
const RECHECK: Duration = Duration::from_secs(60);
/// What a client that was refused a stream should wait, in seconds.
const STREAM_RETRY: HeaderValue = HeaderValue::from_static("10");
const SLOW_COMMAND: &str = "This took too long to wait for. A long /compact may still finish; look again in a moment.";

/// How often an open event stream looks again at the credentials it was opened with. A request extension, so that a
/// test need not wait a minute.
#[derive(Debug, Clone, Copy)]
pub struct Recheck(pub Duration);

#[derive(OpenApi)]
#[openapi(
    info(
        title = "Kuang API",
        description = "Authenticate with `Authorization: Bearer <token>` or with the session cookie, which is named \
`kuang-session` on a server without https. Every refusal is `{\"error\": \"<sentence>\"}`.\n\nOne address may \
send 120 requests a minute, 30 at once; a 429 says in `Retry-After` how many seconds to wait.\n\nA write that \
carries a cookie has to carry this server's `Origin` too. That also holds beside a bearer token, so a client that uses \
a token should send no cookie, or the write is refused with 403."
    ),
    security(("bearer" = []), ("session" = []))
)]
struct Doc;

pub fn router() -> Router<AppState> {
    let api = OpenApiRouter::new()
        .routes(routes!(me))
        .routes(routes!(threads, open_thread))
        .routes(routes!(latest_thread))
        .routes(routes!(messages, send))
        .routes(routes!(events))
        .routes(routes!(run))
        .routes(routes!(cancel))
        .routes(routes!(decide))
        .routes(routes!(status))
        .routes(routes!(openapi))
        .fallback(unknown)
        .layer(rate_limit(PER_MINUTE, BURST));
    let (router, mut spec) = OpenApiRouter::with_openapi(Doc::openapi()).nest("/api/v1", api).split_for_parts();
    complete(&mut spec);
    let spec = serde_json::to_string(&spec)
        .inspect_err(|error| tracing::error!(%error, "the OpenAPI document cannot be written"))
        .ok();
    router.layer(Extension(Spec(spec.map(Arc::from)))).layer(Extension(OpenStreams::default()))
}

/// The OpenAPI document, if it could be written.
#[derive(Clone)]
struct Spec(Option<Arc<str>>);

/// Adds what holds for many routes alike: how to sign in, and the refusals of the layers around the handlers.
fn complete(spec: &mut utoipa::openapi::OpenApi) {
    let components = spec.components.get_or_insert_default();
    let bearer = HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build();
    components.add_security_scheme("bearer", SecurityScheme::Http(bearer));
    let cookie = ApiKey::Cookie(ApiKeyValue::new("__Host-kuang-session"));
    components.add_security_scheme("session", SecurityScheme::ApiKey(cookie));
    for item in spec.paths.paths.values_mut() {
        if let Some(read) = &mut item.get {
            declare(read, false);
        }
        if let Some(write) = &mut item.post {
            declare(write, true);
        }
    }
}

fn declare(operation: &mut Operation, write: bool) {
    let body = operation.request_body.is_some();
    let readable = body || operation.parameters.is_some();
    let refusals = [
        (readable, "400", "The request could not be read."),
        (true, "401", "Not signed in."),
        (write, "403", "Not allowed, or a write with a cookie from elsewhere."),
        (body, "413", "The body is too large."),
        (body, "415", "The body is not sent as JSON."),
        (body, "422", "The body does not fit."),
        (true, "429", "Too many requests or open streams."),
    ];
    for (_, status, description) in refusals.into_iter().filter(|(applies, ..)| *applies) {
        operation.responses.responses.entry(status.to_owned()).or_insert_with(|| {
            let error = ContentBuilder::new().schema(Some(Ref::from_schema_name("ErrorBody"))).build();
            ResponseBuilder::new().description(description).content("application/json", error).build().into()
        });
    }
}

/// Gives every refusal under /api the one form, also those that come from the layers around the handlers.
pub async fn json_errors(req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    let messages = req.uri().path().ends_with("/messages");
    let res = next.run(req).await;
    let status = res.status();
    let json = res.headers().get(header::CONTENT_TYPE).is_some_and(|kind| kind == "application/json");
    if !api || json || !(status.is_client_error() || status.is_server_error()) {
        return res;
    }
    let (mut parts, _) = res.into_parts();
    for name in [header::CONTENT_LENGTH, header::CONTENT_ENCODING, header::CONTENT_TYPE] {
        parts.headers.remove(name);
    }
    let sentence = if messages && status == StatusCode::REQUEST_TIMEOUT { SLOW_COMMAND } else { sentence(status) };
    let (_, body) = Json(ErrorBody { error: sentence.to_owned() }).into_response().into_parts();
    parts.headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if status == StatusCode::TOO_MANY_REQUESTS {
        // One request is free again after half a second.
        parts.headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    Response::from_parts(parts, body)
}

fn sentence(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "The request could not be read; check the address and the body.",
        StatusCode::FORBIDDEN => "This request came from another site and was blocked.",
        StatusCode::NOT_FOUND => "Not found.",
        StatusCode::METHOD_NOT_ALLOWED => {
            "This address does not take that method; /api/v1/openapi.json lists what it takes."
        }
        StatusCode::REQUEST_TIMEOUT => "The request took too long; try again.",
        StatusCode::PAYLOAD_TOO_LARGE => "The request is too large; send at most 1 MiB.",
        StatusCode::MISDIRECTED_REQUEST => "This server does not answer for that host name.",
        StatusCode::TOO_MANY_REQUESTS => "Too many requests; wait a minute and try again.",
        _ => "Something went wrong. Try again later.",
    }
}

struct ApiError(OcError);

impl From<OcError> for ApiError {
    fn from(e: OcError) -> Self {
        Self(e)
    }
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        Self(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let OcError::Internal(detail) = &self.0 {
            tracing::error!(%detail, "API error");
        }
        let status = self.0.status();
        let mut res = (status, Json(ErrorBody { error: self.0.to_string() })).into_response();
        if status == StatusCode::UNAUTHORIZED {
            res.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        res
    }
}

fn refusal(status: StatusCode, sentence: String) -> Response {
    (status, Json(ErrorBody { error: sentence })).into_response()
}

/// A token or a session. Unlike the kit's `CurrentUser`, it never sends a browser to sign in.
struct ApiUser(User);

impl FromRequestParts<AppState> for ApiUser {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, ApiError> {
        resolve_user(parts, &st.auth).await?.map(Self).ok_or_else(|| OcError::Unauthenticated.into())
    }
}

/// A JSON body, refused with a sentence that says what is wrong with it.
struct Sends<T>(T);

impl<T: DeserializeOwned> FromRequest<AppState> for Sends<T> {
    type Rejection = Response;

    async fn from_request(req: Request, st: &AppState) -> Result<Self, Response> {
        let kind = req.headers().get(header::CONTENT_TYPE).and_then(|kind| kind.to_str().ok()).unwrap_or_default();
        let kind = kind.split(';').next().unwrap_or_default().trim();
        if !kind.eq_ignore_ascii_case("application/json") {
            let sentence = "Send the body as JSON, with the content type application/json.";
            return Err(refusal(StatusCode::UNSUPPORTED_MEDIA_TYPE, sentence.into()));
        }
        let bytes = Bytes::from_request(req, st).await.map_err(|rejected| {
            let status = rejected.status();
            refusal(status, sentence(status).into())
        })?;
        serde_json::from_slice(&bytes).map(Self).map_err(|error| {
            if error.is_data() {
                refusal(StatusCode::UNPROCESSABLE_ENTITY, format!("The body does not fit this address: {error}."))
            } else {
                refusal(StatusCode::BAD_REQUEST, "The body is not valid JSON.".into())
            }
        })
    }
}

async fn unknown() -> ApiError {
    OcError::NotFound.into()
}

type Answer<T> = Result<Json<T>, ApiError>;

/// Who is signed in.
#[utoipa::path(get, path = "/me", responses((status = 200, body = Me), (status = 401, body = ErrorBody)))]
async fn me(ApiUser(user): ApiUser, State(st): State<AppState>) -> Json<Me> {
    let owner = st.service.is_owner(&user);
    Json(Me { username: user.username, owner })
}

/// Your threads, the one used last first.
#[utoipa::path(get, path = "/threads", responses((status = 200, body = Vec<ThreadView>)))]
async fn threads(ApiUser(user): ApiUser, State(st): State<AppState>) -> Answer<Vec<ThreadView>> {
    Ok(Json(st.service.threads(&user).await?.into_iter().map(ThreadView::from).collect()))
}

/// Open the thread of a name, or create it.
#[utoipa::path(post, path = "/threads", request_body = OpenThread,
    responses((status = 200, body = ThreadView), (status = 422, body = ErrorBody)))]
async fn open_thread(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Sends(body): Sends<OpenThread>,
) -> Answer<ThreadView> {
    Ok(Json(st.service.open_thread(&user, body.name.as_deref(), body.origin).await?.into()))
}

/// The thread of this origin that was used last.
#[utoipa::path(get, path = "/threads/latest", params(Latest),
    responses((status = 200, body = ThreadView), (status = 404, body = ErrorBody)))]
async fn latest_thread(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(query): Query<Latest>,
) -> Answer<ThreadView> {
    Ok(Json(st.service.latest_thread(&user, query.origin).await?.into()))
}

/// The messages of a thread in the order they were saved, at most 200 at once. A full page may have more behind it.
#[utoipa::path(get, path = "/threads/{id}/messages", params(("id" = i64, Path), After),
    responses((status = 200, body = Vec<MessageView>), (status = 404, body = ErrorBody)))]
async fn messages(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<After>,
) -> Answer<Vec<MessageView>> {
    let messages = st.service.messages(&user, id, query.after).await?;
    Ok(Json(messages.into_iter().map(MessageView::from).collect()))
}

/// Send a message or a command such as /status.
#[utoipa::path(post, path = "/threads/{id}/messages", params(("id" = i64, Path)), request_body = SendMessage,
    responses((status = 202, body = Queued), (status = 200, body = CommandReply), (status = 404, body = ErrorBody),
        (status = 409, body = ErrorBody), (status = 413, body = ErrorBody), (status = 422, body = ErrorBody)))]
async fn send(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(body): Sends<SendMessage>,
) -> Result<Response, ApiError> {
    Ok(match st.service.send(&user, id, &body.text, body.attachment.as_deref()).await? {
        Sent::Run(run) => (StatusCode::ACCEPTED, Json(Queued { run })).into_response(),
        Sent::Reply(reply) => Json(CommandReply { reply }).into_response(),
    })
}

fn sse_event(envelope: &Envelope) -> Option<SseEvent> {
    let event = EventKind::from(envelope.event.clone());
    let name = event.name();
    let data = serde_json::to_string(&EventData { thread: envelope.thread, run: envelope.run, event });
    data.ok().map(|data| SseEvent { name, data })
}

/// The open event streams of each user.
#[derive(Clone, Default)]
struct OpenStreams(Arc<Mutex<HashMap<i64, usize>>>);

impl OpenStreams {
    /// Nothing when the user has as many as are allowed.
    fn claim(&self, user: i64) -> Option<Place> {
        let mut open = self.count();
        let count = open.entry(user).or_default();
        if *count >= STREAMS {
            return None;
        }
        *count += 1;
        Some(Place { streams: self.clone(), user })
    }

    fn count(&self) -> MutexGuard<'_, HashMap<i64, usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One of a user's streams, given back when it is dropped.
struct Place {
    streams: OpenStreams,
    user: i64,
}

impl Drop for Place {
    fn drop(&mut self) {
        if let Some(count) = self.streams.count().get_mut(&self.user) {
            *count -= 1;
        }
    }
}

/// Returns once the request's token or session no longer signs the user in.
async fn lapsed(mut parts: Parts, auth: AuthState, user: i64, every: Duration) {
    let bearer = parts.headers.get(header::AUTHORIZATION).and_then(|value| value.to_str().ok());
    let session = !bearer.is_some_and(|value| value.starts_with("Bearer "));
    loop {
        tokio::time::sleep(every).await;
        // A session keeps what it has read, so it would not notice that it was signed out elsewhere.
        if let Some(session) = parts.extensions.get::<Session>().filter(|_| session)
            && (session.load().await.is_err() || session.is_empty().await)
        {
            return;
        }
        match resolve_user(&mut parts, &auth).await {
            Ok(Some(found)) if found.id == user => {}
            _ => return,
        }
    }
}

/// What happens in a thread from now on, as server-sent events.
///
/// Events are not kept. Fetch the messages of the thread and the run again after every connect and after every event
/// named `resync`, whose data says nothing: it tells a reader that fell behind that some events were lost.
///
/// The stream ends when the server stops, which can be before the `ended` event of a run, and when the token or session
/// that opened it no longer holds, which is looked at every minute. A user may have 16 streams open.
#[utoipa::path(get, path = "/threads/{id}/events", params(("id" = i64, Path)),
    responses((status = 200, body = EventData, content_type = "text/event-stream"), (status = 404, body = ErrorBody)))]
async fn events(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Extension(streams): Extension<OpenStreams>,
    recheck: Option<Extension<Recheck>>,
    parts: Parts,
) -> Result<Response, ApiError> {
    let receiver = st.service.events(&user, id).await?;
    let Some(place) = streams.claim(user.id) else {
        let sentence = format!("You have {STREAMS} event streams open; close one, then try again.");
        let mut refused = refusal(StatusCode::TOO_MANY_REQUESTS, sentence);
        refused.headers_mut().insert(header::RETRY_AFTER, STREAM_RETRY);
        return Ok(refused);
    };
    let response =
        sse_response(receiver, move |envelope| (envelope.thread == id).then(|| sse_event(envelope)).flatten());
    let every = recheck.map_or(RECHECK, |Extension(Recheck(every))| every);
    let (closed, lapsed) = (st.service.closed(), lapsed(parts, st.auth.clone(), user.id, every));
    let over = async move {
        tokio::select! {
            () = closed => {}
            () = lapsed => {}
        }
    };
    Ok(response.map(|body| {
        let events = body.into_data_stream().take_until(over);
        Body::from_stream(events.map(move |chunk| {
            let _held = &place;
            chunk
        }))
    }))
}

/// A run with its steps and its answer.
#[utoipa::path(get, path = "/runs/{id}", params(("id" = i64, Path)),
    responses((status = 200, body = RunView), (status = 404, body = ErrorBody)))]
async fn run(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<RunView> {
    Ok(Json(st.service.run(&user, id).await?.into()))
}

/// Stop a run. A run that has ended stays as it is.
#[utoipa::path(post, path = "/runs/{id}/cancel", params(("id" = i64, Path)),
    responses((status = 204), (status = 404, body = ErrorBody)))]
async fn cancel(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    st.service.cancel(&user, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Allow or decline a call that waits.
#[utoipa::path(post, path = "/steps/{id}/decision", params(("id" = i64, Path)), request_body = Decision,
    responses((status = 204), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, body = ErrorBody)))]
async fn decide(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(decision): Sends<Decision>,
) -> Result<StatusCode, ApiError> {
    st.service.decide(&user, id, decision.allow).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The server, its model servers and, for a thread, its context.
#[utoipa::path(get, path = "/status", params(StatusQuery),
    responses((status = 200, body = StatusView), (status = 404, body = ErrorBody)))]
async fn status(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(query): Query<StatusQuery>,
) -> Answer<StatusView> {
    Ok(Json(st.service.status(&user, query.thread).await?.into()))
}

/// This description.
#[utoipa::path(get, path = "/openapi.json", responses((status = 200, body = serde_json::Value)))]
async fn openapi(_: ApiUser, Extension(Spec(spec)): Extension<Spec>) -> Result<Response, ApiError> {
    let spec = spec.ok_or_else(|| OcError::internal("the OpenAPI document cannot be written"))?;
    Ok(([(header::CONTENT_TYPE, "application/json")], spec.to_string()).into_response())
}
