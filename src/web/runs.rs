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
use time::{Duration, OffsetDateTime};

use super::checks::{self, in_words, marked};
use super::turn::{input, is_checking, step_state, visible, waits};
use super::workflows::finding;
use super::{Ctx, Fields, Hx, Id, memories, workbench};
use crate::engine::REPEATED_FINDING;
use crate::engine::prompt::zoned;
use crate::service::RunDetail;
use crate::state::AppState;
use crate::store::memories::MemoryState;
use crate::store::overview::Traces;
use crate::store::shown::Given;
use crate::store::{Found, Run, RunKind, RunStatus, Step, StepKind, Verdict, VerdictSource};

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
    /// Of a worker.
    objective: Option<String>,
    given: Option<GivenView>,
    /// Each verdict with whose word it is, if there are several. The first one counts.
    verdicts: Vec<String>,
    /// What was left out of the prompt by chance, as what was in it.
    withheld: Option<GivenView>,
    /// For the owner.
    can_take_back: bool,
    is_emptied: bool,
    steps: Vec<StepView>,
}

/// What the prompt had of memories, skills and predictions.
struct GivenView {
    /// Such as `1 memory and 2 skills`.
    count: String,
    /// The number and the text of each, where it stands, and what is to be said of it.
    memories: Vec<(i64, Html, String, Vec<&'static str>)>,
    skills: Vec<(String, u32, Vec<&'static str>)>,
    /// The day, and what was expected on it.
    expected: Vec<(String, Html)>,
}

impl GivenView {
    /// Nothing when there was none of these.
    fn new(given: Given, traces: &Traces) -> Option<Self> {
        let of_memory = |id: i64| traces.memories.iter().find(|trace| trace.id == id);
        let memories = given.memories.into_iter().map(|memory| {
            let mut said: Vec<&str> = of_memory(memory.id)
                .map(|trace| marks(trace.relied.then_some("Used"), trace.misled, trace.outside))
                .unwrap_or_default();
            said.extend((memory.state != MemoryState::Active).then(|| memories::state_name(memory.state)));
            (memory.id, visible(&memory.content), memories::place_of(memory.id), said)
        });
        // With those that it has found by itself.
        let shown = traces.skills.iter().filter(|trace| !trace.withheld || trace.read);
        let skills = shown.map(|trace| {
            (trace.name.clone(), trace.version, marks(trace.read.then_some("Read"), trace.misled, trace.outside))
        });
        let expected = given.expected.into_iter().map(|(form, day)| (day.to_string(), visible(&form.text)));
        Self::of(memories.collect(), skills.collect(), expected.collect())
    }

    /// What was left out of the prompt by chance.
    fn withheld(traces: &Traces) -> Option<Self> {
        let memories = traces.memories.iter().filter(|trace| trace.withheld).map(|trace| {
            let said = marks(trace.relied.then_some("Used all the same"), trace.misled, trace.outside);
            (trace.id, visible(&trace.content), memories::place_of(trace.id), said)
        });
        let skills = traces.skills.iter().filter(|trace| trace.withheld && !trace.read);
        let skills = skills.map(|trace| (trace.name.clone(), trace.version, marks(None, false, trace.outside)));
        Self::of(memories.collect(), skills.collect(), Vec::new())
    }

    fn of(
        memories: Vec<(i64, Html, String, Vec<&'static str>)>,
        skills: Vec<(String, u32, Vec<&'static str>)>,
        expected: Vec<(String, Html)>,
    ) -> Option<Self> {
        let some = |count: usize, one: &str, many: &str| match count {
            0 => None,
            1 => Some(format!("1 {one}")),
            count => Some(format!("{count} {many}")),
        };
        let counts = [
            some(memories.len(), "memory", "memories"),
            some(skills.len(), "skill", "skills"),
            some(expected.len(), "prediction", "predictions"),
        ];
        let counts: Vec<String> = counts.into_iter().flatten().collect();
        (!counts.is_empty()).then(|| Self { count: listed(&counts), memories, skills, expected })
    }
}

/// Such as `one, two and three`.
fn listed(parts: &[String]) -> String {
    match parts {
        [before @ .., last] if !before.is_empty() => format!("{} and {last}", before.join(", ")),
        _ => parts.concat(),
    }
}

fn marks(used: Option<&'static str>, misled: bool, outside: bool) -> Vec<&'static str> {
    let outside = outside.then_some("With text from a web page, a file or a command");
    [used, misled.then_some("Misled the answer"), outside].into_iter().flatten().collect()
}

struct StepView {
    id: i64,
    seq: i64,
    name: String,
    state: Html,
    backend: Option<String>,
    duration: Option<String>,
    input: Vec<(Html, Html)>,
    /// Who had led to a change of a task besides the owner, and what it does.
    why: Option<Html>,
    output: Option<(Html, CopyButton)>,
    check: Option<CheckView>,
}

/// What a step that checks has found, in the place of its input and output.
struct CheckView {
    found: Vec<(&'static str, String)>,
    repeated: bool,
    corrected: bool,
    /// Why it has found nothing.
    said: Option<String>,
    /// For the owner, where the checks can be marked.
    place: Option<String>,
}

impl CheckView {
    fn new(step: &Step, (found, correcting): &(Vec<Found>, Option<i64>), owner: bool) -> Self {
        let of_step: Vec<&Found> = found.iter().filter(|found| found.step == step.id).collect();
        let output = step.output.as_deref().unwrap_or_default();
        let repeated = output.split(", ").any(|part| part == REPEATED_FINDING);
        let in_words = |found: &&Found| {
            let mark = marked(found.question, found.answer, found.mark).map(|mark| format!(", {mark}"));
            (found.question.label(), format!("{}{}", in_words(found.answer), mark.unwrap_or_default()))
        };
        Self {
            found: of_step.iter().map(in_words).collect(),
            repeated,
            corrected: *correcting == Some(step.id),
            said: (of_step.is_empty() && !repeated && !output.is_empty()).then(|| output.to_owned()),
            place: of_step.last().filter(|_| owner).map(|last| checks::place_of(last.check, "")),
        }
    }
}

impl From<Step> for StepView {
    fn from(step: Step) -> Self {
        Self {
            id: step.id,
            seq: step.seq,
            name: step.name,
            state: step_state(step.status, false),
            backend: step.backend,
            duration: step.ended_at.map(|ended| duration(ended - step.started_at)),
            input: input(&step.input),
            why: step.why.as_deref().map(visible),
            output: step
                .output
                .filter(|output| !output.is_empty())
                .map(|output| (visible(&output), CopyButton::new(output, "output"))),
            check: None,
        }
    }
}

async fn run(State(st): State<AppState>, ctx: Ctx, Id(id): Id) -> Result<Page, OcError> {
    let RunDetail { run, steps, is_emptied, .. } = st.service.run(&ctx.user, id).await?;
    let worker = st.service.worker(&ctx.user, id).await?;
    // The thread of a worker itself is hidden.
    let chat = worker.as_ref().map(|worker| worker.thread).or((run.kind != RunKind::Worker).then_some(run.thread_id));
    let thread = match chat {
        Some(chat) => Some(st.service.thread(&ctx.user, chat).await?),
        None => None,
    };
    let status = match run.status {
        RunStatus::Held => "Not released yet",
        RunStatus::Queued => "Waiting to start",
        RunStatus::Running if is_checking(&steps) && worker.is_some() => "Checking the result",
        RunStatus::Running if is_checking(&steps) => "Checking the answer",
        RunStatus::Running if !waits(&steps) => "Under way",
        RunStatus::Running | RunStatus::Waiting if thread.is_none() => "Waits for approval",
        RunStatus::Waiting if !waits(&steps) => "Waits for its own workers",
        RunStatus::Running | RunStatus::Waiting => "Waits for approval in the thread",
        RunStatus::Done if worker.is_some() => "Done",
        RunStatus::Done => "Answered",
        RunStatus::Failed => "Failed",
        RunStatus::Cancelled => "Stopped",
        RunStatus::Skipped => "Skipped",
    };
    let title = format!("Run {id}");
    let mut trail = vec![(format!("/runs/{id}"), title.clone())];
    let mut rows = vec![Fact::new("Status", status)];
    if let Some(thread) = thread {
        let place = format!("/threads/{}", thread.id);
        let (label, at) = match &worker {
            Some(_) => ("Chat", place.clone()),
            None => ("Thread", format!("{place}#run-{id}")),
        };
        rows.push(Fact::new(label, thread.name.clone()).href(at));
        trail.insert(0, (place, thread.name));
    }
    if let Some(worker) = &worker {
        let workflow = worker.workflow;
        rows.push(Fact::new("Workflow", format!("Workflow {workflow}")).href(format!("/workflows/{workflow}")));
        rows.push(Fact::new("Profile", worker.profile.clone()));
        if let Some(finding) = finding(&st, worker.run.status, worker.run.verdict) {
            rows.push(Fact::new("Objective", with_source(finding, &worker.run)));
            rows.extend(worker.reason.clone().map(|reason| Fact::new("Reason", reason)));
        }
    }
    if worker.is_none() {
        rows.extend(went(run.verdict).map(|words| Fact::new("Verdict", with_source(words, &run))));
    }
    rows.push(Fact::new("Started", started(run.created_at, &st.settings.timezone)));
    if let Some(ended) = run.ended_at {
        rows.push(Fact::new("Duration", duration(ended - run.created_at)));
    }
    rows.push(Fact::new("Tokens", run.tokens.to_string()));
    let (found, owner) = (st.service.checks_in(&ctx.user, id).await?, st.service.is_owner(&ctx.user));
    let steps = steps.into_iter().map(|step| match step.kind {
        StepKind::Check => StepView {
            check: Some(CheckView::new(&step, &found, owner)),
            name: format!("Check of the {}", if worker.is_some() { "result" } else { "answer" }),
            ..StepView::from(step)
        },
        _ => StepView::from(step),
    });
    let steps = steps.collect();
    let (mut given, mut withheld, mut verdicts) = (None, None, Vec::new());
    if owner {
        let traces = st.service.traces_of(&ctx.user, id).await?;
        given = GivenView::new(st.service.given_to(&ctx.user, id).await?, &traces);
        withheld = GivenView::withheld(&traces);
        if traces.verdicts.len() > 1 {
            let said = |(source, verdict): &(VerdictSource, Verdict)| {
                format!("{}, by {}", went(*verdict).unwrap_or("Not known"), whose(*source))
            };
            verdicts = traces.verdicts.iter().map(said).collect();
        }
    }
    let body = Html::render(&RunPage {
        given,
        withheld,
        verdicts,
        can_take_back: owner && run.ended_at.is_some(),
        is_emptied,
        id,
        facts: Facts { rows },
        error: run.error,
        objective: worker.map(|worker| worker.objective),
        steps,
    });
    Ok(workbench(&st, &ctx, &trail, &title, body))
}

/// Whose word the verdict is, after it.
fn with_source(verdict: &str, run: &Run) -> String {
    match run.verdict_source {
        Some(source) => format!("{verdict}, by {}", whose(source)),
        None => verdict.to_owned(),
    }
}

fn went(verdict: Verdict) -> Option<&'static str> {
    match verdict {
        Verdict::Met => Some("Went well"),
        Verdict::NotMet => Some("Did not go well"),
        Verdict::Blocked => Some("Something stood in the way"),
        Verdict::Unknown => None,
    }
}

fn whose(source: VerdictSource) -> &'static str {
    match source {
        VerdictSource::Owner => "your own rating",
        VerdictSource::Code => "a comparison",
        VerdictSource::FollowUp => "your next message",
        VerdictSource::Model => "a judge",
    }
}

fn started(at: OffsetDateTime, timezone: &str) -> String {
    let (time, name) = zoned(at, timezone);
    format!("{} ({name})", time.strftime("%Y-%m-%d %H:%M:%S"))
}

/// Of a time that is less than nothing, because the clock was set back, nothing.
pub(super) fn duration(time: Duration) -> String {
    let ms = time.whole_milliseconds().max(0);
    match ms {
        0..1000 => format!("{ms} ms"),
        1000..60_000 => format!("{}.{} s", ms / 1000, ms % 1000 / 100),
        _ => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}

#[derive(Deserialize)]
struct Decision {
    allow: bool,
}

async fn decide(
    State(st): State<AppState>,
    ctx: Ctx,
    Hx(hx): Hx,
    Id(id): Id,
    Fields(decision): Fields<Decision>,
) -> Result<Response, OcError> {
    st.service.decide(&ctx.user, id, decision.allow).await?;
    let run = st.service.run_of_step(&ctx.user, id).await?;
    Ok(done(hx, &place_of(&st, &ctx, &run).await?))
}

async fn cancel(State(st): State<AppState>, ctx: Ctx, Hx(hx): Hx, Id(id): Id) -> Result<Response, OcError> {
    st.service.cancel(&ctx.user, id).await?;
    let run = st.service.run(&ctx.user, id).await?.run;
    Ok(done(hx, &place_of(&st, &ctx, &run).await?))
}

/// The chat that the run belongs to, because the thread of a worker itself is hidden.
async fn place_of(st: &AppState, ctx: &Ctx, run: &Run) -> Result<String, OcError> {
    Ok(match st.service.worker(&ctx.user, run.id).await? {
        Some(worker) => format!("/threads/{}", worker.thread),
        None if run.kind == RunKind::Worker => format!("/runs/{}", run.id),
        None => format!("/threads/{}", run.thread_id),
    })
}

/// The page hears of the change through its stream.
fn done(hx: bool, place: &str) -> Response {
    if hx {
        return StatusCode::NO_CONTENT.into_response();
    }
    Redirect::to(place).into_response()
}
