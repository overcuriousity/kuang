//! What a run did, step by step, and the decisions about it.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{CopyButton, Fact, Facts, Html, Icon, Page};
use serde::Deserialize;
use time::OffsetDateTime;

use super::turn::{input, step_state, visible, waits};
use super::{Ctx, Fields, Hx, Id, workbench};
use crate::engine::prompt::zoned;
use crate::service::RunDetail;
use crate::state::AppState;
use crate::store::{RunStatus, Step};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/runs/{id}", get(run))
        .route("/runs/{id}/cancel", post(cancel))
        .route("/steps/{id}/decision", post(decide))
}

#[derive(Template)]
#[template(path = "run.html")]
struct RunPage {
    id: i64,
    facts: Facts,
    error: Option<String>,
    steps: Vec<StepView>,
}

struct StepView {
    id: i64,
    seq: i64,
    name: String,
    state: Html,
    backend: Option<String>,
    duration: Option<String>,
    input: Vec<(Html, Html)>,
    output: Option<(Html, CopyButton)>,
}

impl From<Step> for StepView {
    fn from(step: Step) -> Self {
        Self {
            id: step.id,
            seq: step.seq,
            name: step.name,
            state: step_state(step.status, false),
            backend: step.backend,
            duration: step.ended_at.map(|ended| duration(step.started_at, ended)),
            input: input(&step.input),
            output: step
                .output
                .filter(|output| !output.is_empty())
                .map(|output| (visible(&output), CopyButton::new(output, "output"))),
        }
    }
}

async fn run(State(st): State<AppState>, ctx: Ctx, Id(id): Id) -> Result<Page, OcError> {
    let RunDetail { run, steps, .. } = st.service.run(&ctx.user, id).await?;
    let thread = st.service.thread(&ctx.user, run.thread_id).await?;
    let place = format!("/threads/{}", thread.id);
    let status = match run.status {
        RunStatus::Queued => "Waiting to start",
        RunStatus::Running if !waits(&steps) => "Under way",
        RunStatus::Running | RunStatus::Waiting => "Waits for approval in the thread",
        RunStatus::Done => "Answered",
        RunStatus::Failed => "Failed",
        RunStatus::Cancelled => "Stopped",
    };
    let mut rows = vec![
        Fact::new("Status", status),
        Fact::new("Thread", thread.name.clone()).href(format!("{place}#run-{id}")),
        Fact::new("Started", started(run.created_at, &st.settings.timezone)),
        Fact::new("Tokens", run.tokens.to_string()),
    ];
    if let Some(ended) = run.ended_at {
        rows.insert(3, Fact::new("Duration", duration(run.created_at, ended)));
    }
    let steps = steps.into_iter().map(StepView::from).collect();
    let body = Html::render(&RunPage { id, facts: Facts { rows }, error: run.error, steps });
    let title = format!("Run {id}");
    let trail = [(place, thread.name), (format!("/runs/{id}"), title.clone())];
    Ok(workbench(&st, &ctx, &trail, &title, body))
}

fn started(at: OffsetDateTime, timezone: &str) -> String {
    let (time, name) = zoned(at, timezone);
    format!("{} ({name})", time.strftime("%Y-%m-%d %H:%M:%S"))
}

fn duration(from: OffsetDateTime, to: OffsetDateTime) -> String {
    // The clock may have been set back in between.
    let ms = (to - from).whole_milliseconds().max(0);
    match ms {
        0..1000 => format!("{ms} ms"),
        1000..60_000 => format!("{}.{} s", ms / 1000, ms % 1000 / 100),
        _ => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}

/// Where to go back to without JavaScript.
#[derive(Deserialize)]
struct Decision {
    allow: bool,
    thread: i64,
}

async fn decide(
    State(st): State<AppState>,
    ctx: Ctx,
    Hx(hx): Hx,
    Id(id): Id,
    Fields(decision): Fields<Decision>,
) -> Result<Response, OcError> {
    st.service.decide(&ctx.user, id, decision.allow).await?;
    Ok(done(hx, decision.thread))
}

async fn cancel(State(st): State<AppState>, ctx: Ctx, Hx(hx): Hx, Id(id): Id) -> Result<Response, OcError> {
    st.service.cancel(&ctx.user, id).await?;
    Ok(done(hx, st.service.turn(&ctx.user, id).await?.run.thread_id))
}

/// The page hears of the change through its stream.
fn done(hx: bool, thread: i64) -> Response {
    if hx {
        return StatusCode::NO_CONTENT.into_response();
    }
    Redirect::to(&format!("/threads/{thread}")).into_response()
}
