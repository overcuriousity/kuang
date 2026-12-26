//! The JSON API under /api/v1, for the terminal client and for scripts. Every handler is registered through
//! utoipa-axum, so the description cannot drift from the routes.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use futures_util::StreamExt;
use oc_kit::OcError;
use oc_kit::identity::extract::resolve_user;
use oc_kit::identity::users::User;
use oc_kit::security::rate_limit;
use oc_kit::sse::{SseEvent, sse_response};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::{IntoParams, OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::error::Error;
use crate::service::{self, RunDetail, Sent};
use crate::state::AppState;
use crate::store::{Message, Origin, Role, RunStatus, Step, StepKind, StepStatus, Thread, ToolCall, Verdict};
use crate::tools::path::{Envelope, Event};

/// Requests a minute from one address, and how many of them may come at once.
const PER_MINUTE: u32 = 120;
const BURST: u32 = 30;

#[derive(OpenApi)]
#[openapi(info(
    title = "Kuang API",
    description = "Authenticate with `Authorization: Bearer <token>` or a session. Every refusal is \
`{\"error\": \"<sentence>\"}`."
))]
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
    let (router, spec) = OpenApiRouter::with_openapi(Doc::openapi()).nest("/api/v1", api).split_for_parts();
    let spec: Arc<str> = serde_json::to_string(&spec).unwrap_or_default().into();
    router.layer(Extension(spec))
}

/// Gives every refusal under /api the one form, also those that come from the layers around the handlers.
pub async fn json_errors(req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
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
    let (_, body) = Json(ErrorBody { error: sentence(status).to_owned() }).into_response().into_parts();
    parts.headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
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

#[derive(Serialize, ToSchema)]
struct ErrorBody {
    error: String,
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

#[derive(Serialize, ToSchema)]
struct Me {
    username: String,
    /// Only the owner's threads can use commands and files, and only the owner decides about calls.
    owner: bool,
}

/// Who is signed in.
#[utoipa::path(get, path = "/me", responses((status = 200, body = Me), (status = 401, body = ErrorBody)))]
async fn me(ApiUser(user): ApiUser, State(st): State<AppState>) -> Json<Me> {
    let owner = st.service.is_owner(&user);
    Json(Me { username: user.username, owner })
}

#[derive(Serialize, ToSchema)]
struct ThreadView {
    id: i64,
    name: String,
    origin: Origin,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
}

impl From<Thread> for ThreadView {
    fn from(t: Thread) -> Self {
        Self { id: t.id, name: t.name, origin: t.origin, created_at: t.created_at, updated_at: t.updated_at }
    }
}

/// Your threads, the one used last first.
#[utoipa::path(get, path = "/threads", responses((status = 200, body = Vec<ThreadView>)))]
async fn threads(ApiUser(user): ApiUser, State(st): State<AppState>) -> Answer<Vec<ThreadView>> {
    Ok(Json(st.service.threads(&user).await?.into_iter().map(ThreadView::from).collect()))
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct OpenThread {
    /// Without one, the thread is new and gets a name.
    name: Option<String>,
    origin: Origin,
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

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct Latest {
    origin: Origin,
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

#[derive(Serialize, ToSchema)]
struct MessageView {
    id: i64,
    run: i64,
    role: Role,
    content: String,
    /// What an assistant message asked for.
    tool_calls: Vec<ToolCall>,
    /// Of the call that a tool message answers.
    call_id: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl From<Message> for MessageView {
    fn from(m: Message) -> Self {
        Self {
            id: m.id,
            run: m.run_id,
            role: m.role,
            content: m.content,
            tool_calls: m.tool_calls,
            call_id: m.call_id,
            created_at: m.created_at,
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct After {
    /// The id of the last message you have.
    #[serde(default)]
    after: i64,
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

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SendMessage {
    text: String,
    /// Text from elsewhere, which the model is told apart from yours.
    attachment: Option<String>,
}

#[derive(Serialize, ToSchema)]
struct Queued {
    run: i64,
}

#[derive(Serialize, ToSchema)]
struct CommandReply {
    reply: String,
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

/// The data of one event. The event's name is the same as `type`.
#[derive(Serialize, ToSchema)]
struct EventData {
    thread: i64,
    run: i64,
    #[serde(flatten)]
    event: EventKind,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum EventKind {
    Started,
    /// More text of the answer that is being written.
    Delta {
        text: String,
    },
    /// The text since the last reply does not count.
    DraftDropped,
    ToolStarted {
        step: i64,
        line: String,
    },
    ToolEnded {
        step: i64,
        ok: bool,
    },
    /// The run waits until you decide about this step.
    ApprovalNeeded {
        step: i64,
        line: String,
    },
    /// A saved message of the model, which takes the place of the text before it.
    Reply {
        message: i64,
        markdown: String,
    },
    Ended {
        status: RunStatus,
        error: Option<String>,
    },
}

impl EventKind {
    fn name(&self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Delta { .. } => "delta",
            Self::DraftDropped => "draft_dropped",
            Self::ToolStarted { .. } => "tool_started",
            Self::ToolEnded { .. } => "tool_ended",
            Self::ApprovalNeeded { .. } => "approval_needed",
            Self::Reply { .. } => "reply",
            Self::Ended { .. } => "ended",
        }
    }
}

impl From<Event> for EventKind {
    fn from(event: Event) -> Self {
        match event {
            Event::Started => Self::Started,
            Event::Delta(text) => Self::Delta { text },
            Event::DraftDropped => Self::DraftDropped,
            Event::ToolStarted { step, line } => Self::ToolStarted { step, line },
            Event::ToolEnded { step, ok } => Self::ToolEnded { step, ok },
            Event::ApprovalNeeded { step, line } => Self::ApprovalNeeded { step, line },
            Event::Reply { message, markdown } => Self::Reply { message, markdown },
            Event::Ended { status, error } => Self::Ended { status, error },
        }
    }
}

fn sse_event(envelope: &Envelope) -> Option<SseEvent> {
    let event = EventKind::from(envelope.event.clone());
    let name = event.name();
    let data = serde_json::to_string(&EventData { thread: envelope.thread, run: envelope.run, event });
    data.ok().map(|data| SseEvent { name, data })
}

/// What happens in a thread from now on, as server-sent events. An event named `resync`, whose data says nothing, tells
/// a reader that fell behind that some were lost.
#[utoipa::path(get, path = "/threads/{id}/events", params(("id" = i64, Path)),
    responses((status = 200, body = EventData, content_type = "text/event-stream"), (status = 404, body = ErrorBody)))]
async fn events(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Result<Response, ApiError> {
    let receiver = st.service.events(&user, id).await?;
    let response = sse_response(receiver, move |envelope| sse_event(envelope).filter(|_| envelope.thread == id));
    let closed = st.service.closed();
    Ok(response.map(|body| Body::from_stream(body.into_data_stream().take_until(closed))))
}

#[derive(Serialize, ToSchema)]
struct RunView {
    id: i64,
    thread: i64,
    status: RunStatus,
    verdict: Verdict,
    /// Why the run failed.
    error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
    steps: Vec<StepView>,
    reply: Option<ReplyView>,
}

#[derive(Serialize, ToSchema)]
struct ReplyView {
    message: i64,
    text: String,
}

#[derive(Serialize, ToSchema)]
struct StepView {
    id: i64,
    seq: i64,
    kind: StepKind,
    status: StepStatus,
    /// The tool, or what else the step is.
    name: String,
    call_id: Option<String>,
    /// In full, so that you see what you approve.
    input: Value,
    output: Option<String>,
    backend: Option<String>,
    tokens_in: u32,
    tokens_out: u32,
    #[serde(with = "time::serde::rfc3339")]
    started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    ended_at: Option<OffsetDateTime>,
    /// From start to end, with the time a call waited for its approval.
    duration_ms: Option<i64>,
}

impl From<Step> for StepView {
    fn from(s: Step) -> Self {
        let duration = s.ended_at.map(|ended| (ended - s.started_at).whole_milliseconds());
        Self {
            id: s.id,
            seq: s.seq,
            kind: s.kind,
            status: s.status,
            name: s.name,
            call_id: s.call_id,
            input: s.input,
            output: s.output,
            backend: s.backend,
            tokens_in: s.usage.input,
            tokens_out: s.usage.output,
            started_at: s.started_at,
            ended_at: s.ended_at,
            // The clock may have been set back in between.
            duration_ms: duration.map(|ms| i64::try_from(ms.max(0)).unwrap_or(i64::MAX)),
        }
    }
}

impl From<RunDetail> for RunView {
    fn from(RunDetail { run, steps, reply }: RunDetail) -> Self {
        Self {
            id: run.id,
            thread: run.thread_id,
            status: run.status,
            verdict: run.verdict,
            error: run.error,
            created_at: run.created_at,
            ended_at: run.ended_at,
            steps: steps.into_iter().map(StepView::from).collect(),
            reply: reply.map(|message| ReplyView { message: message.id, text: message.content }),
        }
    }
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

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct Decision {
    allow: bool,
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

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
struct StatusQuery {
    /// Without one, `context_used` is zero.
    thread: Option<i64>,
}

#[derive(Serialize, ToSchema)]
struct StatusView {
    version: String,
    backends: Vec<BackendView>,
    shell: ShellView,
    context_used: u32,
    context_size: u32,
    open_runs: u32,
}

#[derive(Serialize, ToSchema)]
struct BackendView {
    name: String,
    model: String,
    reachable: bool,
}

#[derive(Serialize, ToSchema)]
struct ShellView {
    available: bool,
    /// Why commands are off.
    reason: Option<String>,
}

impl From<service::Status> for StatusView {
    fn from(s: service::Status) -> Self {
        let backend = |b: service::BackendStatus| BackendView { name: b.name, model: b.model, reachable: b.reachable };
        Self {
            version: s.version,
            backends: s.backends.into_iter().map(backend).collect(),
            shell: ShellView { available: s.shell.is_ok(), reason: s.shell.err() },
            context_used: s.context_used,
            context_size: s.context_size,
            open_runs: s.open_runs,
        }
    }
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
async fn openapi(_: ApiUser, Extension(spec): Extension<Arc<str>>) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], spec.to_string()).into_response()
}
