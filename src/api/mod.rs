//! The JSON API under /api/v1, for the terminal client and for scripts. Every handler is registered through
//! utoipa-axum, so the description cannot drift from the routes.

mod connections;
mod learned;
mod loops;
mod types;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use oc_kit::OcError;
use oc_kit::identity::extract::resolve_user;
use oc_kit::identity::users::User;
use oc_kit::security::rate_limit;
use oc_kit::sse::{SseEvent, sse_response};
use serde::de::DeserializeOwned;
use utoipa::OpenApi;
use utoipa::openapi::path::Operation;
use utoipa::openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{ContentBuilder, Ref, ResponseBuilder};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use crate::commands::TaskAction;
use crate::error::Error;
use crate::service::Sent;
use crate::state::AppState;
use crate::store::changes::Area;
use crate::store::{OnlyChecks, TaskFilter, TaskStatus};
use crate::streams;
pub use crate::streams::Recheck;
use crate::tools::path::Envelope;
use crate::web::files::respond;
use types::{
    After, AfterRun, CheckView, ChecksQuery, CommandReply, Decision, ErrorBody, EventData, EventKind, Latest,
    MarkCheck, Me, MessageView, NightQuery, NightView, OpenThread, Queued, RunLine, RunView, SendMessage,
    SettingChanges, SettingView, StatusOfTasks, StatusQuery, StatusView, TaskArguments, TaskQuery, TaskView,
    ThreadView, WorkerView, WorkflowView,
};

/// Requests a minute from one address, and how many of them may come at once.
const PER_MINUTE: u32 = 120;
const BURST: u32 = 30;
const SLOW_COMMAND: &str = "This took too long to wait for. A long /compact may still finish; look again in a moment.";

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
    // Types that only parameters have are not found by themselves.
    components(schemas(Area, OnlyChecks, learned::StateOfMemories, StatusOfTasks)),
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
        .routes(routes!(runs))
        .routes(routes!(settings, change_settings))
        .routes(routes!(add_task))
        .routes(routes!(workers))
        .routes(routes!(tasks))
        .routes(routes!(change_task, delete_task))
        .routes(routes!(pause_task))
        .routes(routes!(resume_task))
        .routes(routes!(complete_task))
        .routes(routes!(restore_task))
        .routes(routes!(workflow))
        .routes(routes!(checks))
        .routes(routes!(mark_check, unmark_check))
        .routes(routes!(cancel_worker))
        .routes(routes!(run))
        .routes(routes!(cancel))
        .routes(routes!(file))
        .routes(routes!(decide))
        .routes(routes!(status))
        .routes(routes!(night))
        .routes(routes!(openapi))
        .merge(learned::routes())
        .merge(loops::routes())
        .merge(connections::routes())
        .fallback(unknown)
        .layer(rate_limit(PER_MINUTE, BURST));
    let (router, mut spec) = OpenApiRouter::with_openapi(Doc::openapi()).nest("/api/v1", api).split_for_parts();
    complete(&mut spec);
    let spec = serde_json::to_string(&spec)
        .inspect_err(|error| tracing::error!(%error, "the OpenAPI document cannot be written"))
        .ok();
    router.layer(Extension(Spec(spec.map(Arc::from))))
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
        for write in [&mut item.post, &mut item.put, &mut item.patch, &mut item.delete].into_iter().flatten() {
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

/// Gives every refusal under /api the one form, also those that come from the layers around the handlers. Elsewhere,
/// it adds the sentence that those layers leave out.
pub async fn worded_refusals(req: Request, next: Next) -> Response {
    let api = req.uri().path().starts_with("/api/");
    let messages = req.uri().path().ends_with("/messages");
    let res = next.run(req).await;
    let status = res.status();
    let kind = res.headers().get(header::CONTENT_TYPE);
    let worded = if api { kind.is_some_and(|kind| kind == "application/json") } else { kind.is_some() };
    if worded || !(status.is_client_error() || status.is_server_error()) {
        return res;
    }
    let sentence = if messages && status == StatusCode::REQUEST_TIMEOUT { SLOW_COMMAND } else { sentence(status) };
    let (mut parts, _) = res.into_parts();
    for name in [header::CONTENT_LENGTH, header::CONTENT_ENCODING, header::CONTENT_TYPE] {
        parts.headers.remove(name);
    }
    let worded =
        if api { Json(ErrorBody { error: sentence.to_owned() }).into_response() } else { sentence.into_response() };
    let (of_body, body) = worded.into_parts();
    parts.headers.extend(of_body.headers);
    if status == StatusCode::TOO_MANY_REQUESTS && !parts.headers.contains_key(header::RETRY_AFTER) {
        // One request is free again after half a second.
        parts.headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    Response::from_parts(parts, body)
}

pub(crate) fn sentence(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY | StatusCode::UNSUPPORTED_MEDIA_TYPE => {
            "The request could not be read; check the address and the body."
        }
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

/// Do at once what is otherwise done at night: delete what is too old, and look through the memories. For the owner only.
/// The answer comes once nothing is due any more, or after 2 hours with what is left. A second request while one goes on
/// waits for the same night, which also goes on when nobody waits for it.
#[utoipa::path(post, path = "/night", params(NightQuery), responses((status = 200, body = NightView), (status = 403, body = ErrorBody),
    (status = 409, body = ErrorBody)))]
async fn night(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(NightQuery { key }): Query<NightQuery>,
) -> Answer<NightView> {
    Ok(Json(st.service.night_for(&user, key).await?.into()))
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
    Ok(Json(st.service.open_thread(&user, body.name.as_deref(), body.origin.into()).await?.into()))
}

/// The thread of this origin that was used last.
#[utoipa::path(get, path = "/threads/latest", params(Latest),
    responses((status = 200, body = ThreadView), (status = 404, body = ErrorBody)))]
async fn latest_thread(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(query): Query<Latest>,
) -> Answer<ThreadView> {
    Ok(Json(st.service.latest_thread(&user, query.origin.into()).await?.into()))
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
    let event = EventKind::of(envelope.event.clone());
    let name = event.name();
    let run = (!matches!(event, EventKind::Background)).then_some(envelope.run);
    let data = serde_json::to_string(&EventData { thread: envelope.thread, run, event });
    data.ok().map(|data| SseEvent { name, data })
}

/// What happens in a thread from now on, as server-sent events.
///
/// Events are not kept. Fetch the messages of the thread and the run again after every connect and after every event
/// named `resync`, whose data says nothing: it tells a reader that fell behind that some events were lost.
/// Skip events whose name you do not know; later versions may send others.
///
/// The stream ends when the server stops, which can be before the `ended` event of a run, and when the token or session
/// that opened it no longer holds, which is looked at every minute. A user may have 16 streams open.
#[utoipa::path(get, path = "/threads/{id}/events", params(("id" = i64, Path)),
    responses((status = 200, body = EventData, content_type = "text/event-stream"), (status = 404, body = ErrorBody)))]
async fn events(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    parts: Parts,
) -> Result<Response, ApiError> {
    let receiver = st.service.events(&user, id).await?;
    let Some(place) = st.streams.claim(user.id) else {
        let mut refused = refusal(StatusCode::TOO_MANY_REQUESTS, streams::refusal());
        refused.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static(streams::RETRY_AFTER));
        return Ok(refused);
    };
    let response =
        sse_response(receiver, move |envelope| (envelope.thread == id).then(|| sse_event(envelope)).flatten());
    Ok(streams::guarded(&st, place, parts, response))
}

/// The runs of a thread in short, in the order they were asked for, at most 200 at once. One that failed at once has no
/// message, so this tells more of what you missed than the messages do.
#[utoipa::path(get, path = "/threads/{id}/runs", params(("id" = i64, Path), AfterRun),
    responses((status = 200, body = Vec<RunLine>), (status = 404, body = ErrorBody)))]
async fn runs(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<AfterRun>,
) -> Answer<Vec<RunLine>> {
    Ok(Json(st.service.runs(&user, id, query.after).await?.into_iter().map(RunLine::from).collect()))
}

/// The settings of a thread that you can change.
#[utoipa::path(get, path = "/threads/{id}/settings", params(("id" = i64, Path)),
    responses((status = 200, body = Vec<SettingView>), (status = 404, body = ErrorBody)))]
async fn settings(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<Vec<SettingView>> {
    Ok(Json(st.service.settings(&user, id).await?.into_iter().map(SettingView::from).collect()))
}

/// Change settings of a thread, all of them or none.
#[utoipa::path(patch, path = "/threads/{id}/settings", params(("id" = i64, Path)), request_body = SettingChanges,
    responses((status = 200, body = Vec<SettingView>), (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody), (status = 422, body = ErrorBody)))]
async fn change_settings(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(changes): Sends<SettingChanges>,
) -> Answer<Vec<SettingView>> {
    let settings = st.service.set_all(&user, id, &changes.into_text()).await?;
    Ok(Json(settings.into_iter().map(SettingView::from).collect()))
}

/// The tasks of all your threads, the one due next first. For the owner only, like everything about tasks and workers.
#[utoipa::path(get, path = "/tasks", params(TaskQuery),
    responses((status = 200, body = Vec<TaskView>), (status = 403, body = ErrorBody)))]
async fn tasks(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(query): Query<TaskQuery>,
) -> Answer<Vec<TaskView>> {
    let filter = query.status.map_or(TaskFilter::All, TaskFilter::from);
    let mut tasks = st.service.tasks(&user, None, filter).await?;
    if query.status.is_none() {
        tasks.retain(|task| matches!(task.status, TaskStatus::Active | TaskStatus::Paused));
    }
    Ok(Json(tasks.into_iter().map(|task| TaskView::new(task, &st.service)).collect()))
}

/// Add a task to a thread, which is then told of it. A field that is null or empty counts as left out.
#[utoipa::path(post, path = "/threads/{id}/tasks", params(("id" = i64, Path)), request_body = TaskArguments,
    responses((status = 201, body = TaskView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 422, body = ErrorBody)))]
async fn add_task(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(TaskArguments(args)): Sends<TaskArguments>,
) -> Result<(StatusCode, Json<TaskView>), ApiError> {
    let task = st.service.add_task(&user, id, args).await?;
    Ok((StatusCode::CREATED, Json(TaskView::new(task, &st.service))))
}

/// Change a task that is active or paused. What you leave out stays; null and an empty text are refused.
#[utoipa::path(patch, path = "/tasks/{id}", params(("id" = i64, Path)), request_body = TaskArguments,
    responses((status = 200, body = TaskView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The task has been completed, or it was changed at the same moment.",
            body = ErrorBody),
        (status = 422, body = ErrorBody)))]
async fn change_task(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(TaskArguments(args)): Sends<TaskArguments>,
) -> Answer<TaskView> {
    let task = st.service.change_task(&user, id, args).await?;
    Ok(Json(TaskView::new(task, &st.service)))
}

async fn act_on_task(st: &AppState, user: &User, id: i64, action: TaskAction) -> Answer<TaskView> {
    st.service.task_action(user, id, action).await?;
    Ok(Json(TaskView::new(st.service.task(user, id).await?, &st.service)))
}

/// Pause a task. A worker that it has started goes on.
#[utoipa::path(post, path = "/tasks/{id}/pause", params(("id" = i64, Path)),
    responses((status = 200, body = TaskView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The task has been completed, or it was changed at the same moment.",
            body = ErrorBody)))]
async fn pause_task(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<TaskView> {
    act_on_task(&st, &user, id, TaskAction::Pause).await
}

/// Resume a paused task. What it has missed is not made up for.
#[utoipa::path(post, path = "/tasks/{id}/resume", params(("id" = i64, Path)),
    responses((status = 200, body = TaskView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The task has been completed, or it was changed at the same moment.",
            body = ErrorBody),
        (status = 422, body = ErrorBody)))]
async fn resume_task(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<TaskView> {
    act_on_task(&st, &user, id, TaskAction::Resume).await
}

/// Complete a task for good. A worker that it has started goes on.
#[utoipa::path(post, path = "/tasks/{id}/complete", params(("id" = i64, Path)),
    responses((status = 200, body = TaskView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The task was changed at the same moment.", body = ErrorBody)))]
async fn complete_task(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<TaskView> {
    act_on_task(&st, &user, id, TaskAction::Complete).await
}

/// Delete a task. A worker that it has started goes on.
#[utoipa::path(delete, path = "/tasks/{id}", params(("id" = i64, Path)),
    responses((status = 204), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, description = "The task was changed at the same moment.", body = ErrorBody)))]
async fn delete_task(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    st.service.task_action(&user, id, TaskAction::Delete).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Bring a deleted task back. One with a schedule comes back paused, any other as it was.
#[utoipa::path(post, path = "/tasks/{id}/restore", params(("id" = i64, Path)),
    responses((status = 200, body = TaskView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 422, description = "The thread has too many active tasks.", body = ErrorBody)))]
async fn restore_task(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<TaskView> {
    let task = st.service.restore_task(&user, id).await?;
    Ok(Json(TaskView::new(task, &st.service)))
}

/// The workers of a thread that are under way and the last 20 that have ended, the oldest first.
#[utoipa::path(get, path = "/threads/{id}/workers", params(("id" = i64, Path)),
    responses((status = 200, body = Vec<WorkerView>), (status = 403, body = ErrorBody),
        (status = 404, body = ErrorBody)))]
async fn workers(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<Vec<WorkerView>> {
    Ok(Json(st.service.recent_workers(&user, id).await?.into_iter().map(WorkerView::from).collect()))
}

/// A workflow with all of its workers.
#[utoipa::path(get, path = "/workflows/{id}", params(("id" = i64, Path)),
    responses((status = 200, body = WorkflowView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn workflow(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<WorkflowView> {
    Ok(Json(st.service.workflow(&user, id).await?.into()))
}

/// Ask for the end of a worker and of those that it has started, which comes a moment later.
#[utoipa::path(post, path = "/workers/{run}/cancel", params(("run" = i64, Path)),
    responses((status = 202), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 409, body = ErrorBody)))]
async fn cancel_worker(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(run): Path<i64>,
) -> Result<StatusCode, ApiError> {
    st.service.cancel_worker_run(&user, run).await?;
    Ok(StatusCode::ACCEPTED)
}

/// A run with its steps and its answer.
#[utoipa::path(get, path = "/runs/{id}", params(("id" = i64, Path)),
    responses((status = 200, body = RunView), (status = 404, body = ErrorBody)))]
async fn run(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<RunView> {
    Ok(Json(st.service.run(&user, id).await?.into()))
}

/// Stop a run. A run that has ended stays as it is, and a worker ends a moment later with those it has started.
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

/// The content of a file. An image has its own type; anything else is sent as plain bytes, so take the type from the run.
#[utoipa::path(get, path = "/files/{id}", params(("id" = i64, Path)),
    responses((status = 200, body = Vec<u8>, content_type = "application/octet-stream"),
        (status = 304, description = "`If-None-Match` has the `ETag` of the file."),
        (status = 404, body = ErrorBody)))]
async fn file(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    asked: HeaderMap,
) -> Result<Response, ApiError> {
    Ok(respond(&st.service, &user, id, &asked).await?)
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

/// At most 20 checks of answers and workers, the newest first. For the owner only, and only those of the
/// owner's own runs.
#[utoipa::path(get, path = "/checks", params(ChecksQuery),
    responses((status = 200, body = Vec<CheckView>), (status = 403, body = ErrorBody)))]
async fn checks(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Query(query): Query<ChecksQuery>,
) -> Answer<Vec<CheckView>> {
    let (checks, _) = st.service.checks(&user, &query.filter(), query.before).await?;
    Ok(Json(checks.into_iter().map(CheckView::from).collect()))
}

/// Say what the right answer to a check is. For an objective, that also sets the verdict of the worker if it is done.
#[utoipa::path(put, path = "/checks/{id}/mark", params(("id" = i64, Path)), request_body = MarkCheck,
    responses((status = 200, body = CheckView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody),
        (status = 422, body = ErrorBody)))]
async fn mark_check(
    ApiUser(user): ApiUser,
    State(st): State<AppState>,
    Path(id): Path<i64>,
    Sends(mark): Sends<MarkCheck>,
) -> Answer<CheckView> {
    Ok(Json(st.service.mark_check(&user, id, Some(mark.answer)).await?.into()))
}

/// Take your mark of a check back.
#[utoipa::path(delete, path = "/checks/{id}/mark", params(("id" = i64, Path)),
    responses((status = 200, body = CheckView), (status = 403, body = ErrorBody), (status = 404, body = ErrorBody)))]
async fn unmark_check(ApiUser(user): ApiUser, State(st): State<AppState>, Path(id): Path<i64>) -> Answer<CheckView> {
    Ok(Json(st.service.mark_check(&user, id, None).await?.into()))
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
