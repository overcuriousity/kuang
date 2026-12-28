//! Workers, as the chat and the page of their workflow show them.

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use oc_kit::OcError;
use oc_kit::identity::User;
use oc_kit::ui::{Html, Icon, IconSize, Page};
use time::OffsetDateTime;

use super::markdown::to_html;
use super::runs::duration;
use super::turn::asks;
use super::{Ctx, Id, owners_only, workbench};
use crate::engine::prompt::shown;
use crate::error::Error;
use crate::service::WorkerDetail;
use crate::state::AppState;
use crate::store::{RunStatus, Step, Verdict, Worker};
use crate::tools::path::{line, one_line};

pub fn routes() -> Router<AppState> {
    Router::new().route("/workflows/{id}", get(workflow))
}

/// The open workers of a chat, for the place above its message box.
pub(super) struct Strip {
    pub(super) html: Html,
    /// The calls that wait for the owner, by step, with what there is to say of each.
    pub(super) asked: Vec<(i64, String)>,
    pub(super) is_empty: bool,
}

#[derive(Template)]
#[template(path = "workers.html")]
struct StripView {
    workers: Vec<Row>,
    approvals: Vec<Html>,
}

impl StripView {
    fn count(&self) -> String {
        let count = self.workers.len();
        if count == 1 { "1 worker".into() } else { format!("{count} workers") }
    }
}

struct Row {
    id: i64,
    workflow: i64,
    state: Html,
    age: String,
    objective: String,
}

/// Empty for a guest, who has no workers.
pub(super) async fn strip(st: &AppState, user: &User, thread: i64) -> Result<Strip, Error> {
    let workers = if st.service.is_owner(user) { st.service.open_workers(user, thread).await? } else { Vec::new() };
    let now = OffsetDateTime::now_utc();
    let rows = workers.iter().map(|detail| Row {
        id: detail.worker.run.id,
        workflow: detail.worker.workflow,
        state: state(detail, &workers, &st.settings.timezone),
        age: age(detail.worker.run.created_at, now),
        objective: one_line(&detail.worker.objective),
    });
    let mut steps: Vec<(i64, &Step)> =
        workers.iter().filter_map(|detail| Some((detail.worker.run.id, detail.approval.as_ref()?))).collect();
    // A new one goes below the others, so that no button moves away under the finger.
    steps.sort_by_key(|(_, step)| step.id);
    let view = StripView {
        workers: rows.collect(),
        approvals: steps.iter().map(|(worker, step)| asks(step, true, Some(*worker))).collect(),
    };
    let asked = |(worker, step): &(i64, &Step)| {
        (step.id, asking(&format!("Worker {worker}"), &line(&step.name, &step.input), step.why.as_deref()))
    };
    Ok(Strip { html: Html::render(&view), asked: steps.iter().map(asked).collect(), is_empty: workers.is_empty() })
}

/// A question of the owner as a screen reader gives it.
pub(super) fn asking(who: &str, line: &str, why: Option<&str>) -> String {
    let why = why.map(|why| format!(" {why}")).unwrap_or_default();
    format!("{who} asks for approval. {line}{why}")
}

/// The state of a worker as a symbol and words. `others` are those that it may still wait for.
pub(super) fn state(detail: &WorkerDetail, others: &[WorkerDetail], timezone: &str) -> Html {
    let worker = &detail.worker;
    let is_open =
        |id: &i64| others.iter().any(|other| other.worker.run.id == *id && !other.worker.run.status.has_ended());
    let words = |kind: &str, icon: Icon, text: &str| {
        let icon = icon.sized(IconSize::Row);
        Html::raw(format!("<span class=\"oc-status oc-status--{kind}\">{icon}<span>{text}</span></span>"))
    };
    let quiet = |text: &str| Html::raw(format!("<span class=\"oc-secondary\">{text}</span>"));
    match worker.run.status {
        RunStatus::Running | RunStatus::Waiting if detail.approval.is_some() => {
            words("warning", Icon::Warning, "Waits for approval")
        }
        RunStatus::Running => quiet("At work"),
        RunStatus::Waiting => quiet("Waits for its own workers"),
        RunStatus::Queued => quiet("Waits for a place"),
        RunStatus::Held if worker.needs.iter().any(is_open) => quiet("Waits for other workers"),
        RunStatus::Held => match worker.not_before.filter(|time| *time > OffsetDateTime::now_utc()) {
            Some(time) => quiet(&shown(time, timezone, "Starts on %Y-%m-%d at %H:%M")),
            None => quiet("Not released yet"),
        },
        RunStatus::Done if worker.run.verdict == Verdict::NotMet => words("warning", Icon::Warning, "Not confirmed"),
        RunStatus::Done if worker.run.verdict == Verdict::Blocked => words("warning", Icon::Warning, "Blocked"),
        RunStatus::Done => words("success", Icon::Success, "Done"),
        RunStatus::Failed => words("danger", Icon::Danger, "Failed"),
        RunStatus::Cancelled => words("warning", Icon::Warning, "Stopped"),
        RunStatus::Skipped => words("warning", Icon::Warning, "Skipped"),
    }
}

/// What the check of a result has found, for a list of facts. Nothing for a worker that has none, and when results are
/// not checked.
pub(super) fn finding(worker: &Worker, checks: bool) -> Option<&'static str> {
    if worker.run.status != RunStatus::Done {
        return None;
    }
    match worker.run.verdict {
        Verdict::Met => Some("Reached"),
        Verdict::NotMet => Some("Not reached"),
        Verdict::Blocked => Some("Not reached, because something stood in the way"),
        Verdict::Unknown => checks.then_some("Not checked"),
    }
}

/// Coarse, because it stands still between two looks at the workers.
fn age(from: OffsetDateTime, now: OffsetDateTime) -> String {
    match (now - from).whole_minutes() {
        ..1 => "under 1 min".into(),
        minutes @ 1..60 => format!("{minutes} min"),
        minutes @ 60..1440 => format!("{} h {} min", minutes / 60, minutes % 60),
        minutes => format!("{} d", minutes / 1440),
    }
}

#[derive(Template)]
#[template(path = "workflow.html")]
struct WorkflowPage {
    id: i64,
    status: &'static str,
    chat: (i64, String),
    parent: Option<i64>,
    task: Option<i64>,
    report: Option<i64>,
    created: String,
    workers: Vec<Item>,
}

struct Item {
    id: i64,
    state: Html,
    objective: String,
    finding: Option<&'static str>,
    reason: Option<String>,
    /// Each with whether it is on this page.
    needs: Vec<(i64, bool)>,
    not_before: Option<String>,
    profile: String,
    time: String,
    allowed: String,
    extensions: u32,
    tokens: u64,
    error: Option<String>,
    is_done: bool,
    text: Option<Html>,
}

async fn workflow(State(st): State<AppState>, ctx: Ctx, Id(id): Id) -> Result<Page, OcError> {
    let (user, timezone) = (&ctx.user, &st.settings.timezone);
    let (workflow, details) = st.service.workflow(user, id).await.map_err(owners_only)?;
    let thread = st.service.thread(user, workflow.thread).await?;
    let mut workers = Vec::with_capacity(details.len());
    // The oldest first, which is the order of what they need: a worker can only need one that is there already.
    for detail in &details {
        let (worker, run) = (&detail.worker, &detail.worker.run);
        let here = |need: &i64| (*need, details.iter().any(|other| other.worker.run.id == *need));
        let ms = |ms: u64| duration(time::Duration::milliseconds(i64::try_from(ms).unwrap_or(i64::MAX)));
        workers.push(Item {
            id: run.id,
            state: state(detail, &details, timezone),
            objective: worker.objective.clone(),
            finding: finding(worker, st.settings.checks.workers),
            reason: worker.reason.clone(),
            needs: worker.needs.iter().map(here).collect(),
            not_before: worker.not_before.map(|time| shown(time, timezone, "%Y-%m-%d %H:%M")),
            profile: worker.profile.clone(),
            time: ms(run.active_ms),
            allowed: ms(u64::from(worker.seconds) * 1000 * (u64::from(worker.extensions) + 1)),
            extensions: worker.extensions,
            tokens: run.tokens,
            error: run.error.clone(),
            is_done: run.status == RunStatus::Done,
            text: st.service.worker_text(user, run.id).await?.map(|text| to_html(&text)),
        });
    }
    let title = format!("Workflow {id}");
    let chat = format!("/threads/{}", thread.id);
    let trail = [(chat, thread.name.clone()), (format!("/workflows/{id}"), title.clone())];
    let body = Html::render(&WorkflowPage {
        id,
        status: match (workflow.ended, workflow.dropped) {
            (false, _) => "Under way",
            (true, false) => "Ended",
            (true, true) => "Ended without a report, because the conversation was started over",
        },
        chat: (thread.id, thread.name),
        parent: workflow.parent_run,
        task: workflow.task,
        report: workflow.report_run,
        created: shown(workflow.created_at, timezone, "%Y-%m-%d %H:%M"),
        workers,
    });
    Ok(workbench(&st, &ctx, &trail, &title, body))
}
