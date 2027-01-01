//! The tasks of the owner, and the form for a new one.

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::identity::users::User;
use oc_kit::trash::UNDO_MS;
use oc_kit::ui::{Html, HxAttrs, Icon, Select};
use serde::Deserialize;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::learned::{Refused, done, log};
use super::markdown::to_html;
use super::workflows::finding;
use super::{Ctx, Fields, owners_only, workbench};
use crate::commands::TaskAction;
use crate::engine::prompt::shown;
use crate::engine::to_the_end;
use crate::state::AppState;
use crate::store::changes::Area;
use crate::store::{FIRED, NOT_RUN, RunStatus, Task, TaskFilter, TaskMode, TaskStatus, Thread};
use crate::tools::path::one_line;
use crate::tools::tasks::parts_of;
use crate::tools::workers::DEFAULT_PROFILE;

const DAYS: [(&str, &str); 7] = [
    ("mon", "Monday"),
    ("tue", "Tuesday"),
    ("wed", "Wednesday"),
    ("thu", "Thursday"),
    ("fri", "Friday"),
    ("sat", "Saturday"),
    ("sun", "Sunday"),
];
const UNITS: [(&str, u64); 3] = [("minutes", 60), ("hours", 3600), ("days", 86_400)];

/// Of the completed or the deleted tasks, on one page.
const ON_A_PAGE: u32 = 20;

pub fn routes() -> Router<AppState> {
    Router::new().route("/tasks", get(tasks).post(add)).route("/tasks/{id}/{action}", post(act))
}

#[derive(Template)]
#[template(path = "tasks.html")]
struct TasksPage {
    groups: Vec<Group>,
    timezone: String,
    /// Nothing on the later pages, which have only completed or only deleted tasks.
    form: Option<Form>,
    /// About a task that is not on the page.
    refused: Option<String>,
    /// Why a change was not undone.
    not_undone: Html,
    /// Nothing on the later pages.
    log: Html,
}

/// Says what was deleted, with the way back.
#[derive(Template)]
#[template(
    source = "<div class=\"oc-notice oc-notice--success\" role=\"status\" data-oc-autohide=\"{{ UNDO_MS }}\">\
              {{ Icon::Success }}<span class=\"oc-notice__text\">Deleted '{{ name }}'</span>\
              <form method=\"post\" action=\"/tasks/{{ id }}/restore\"><button type=\"submit\" class=\"oc-btn\">Undo\
              </button></form></div>\n",
    ext = "html"
)]
struct Undo {
    id: i64,
    name: String,
}

struct Group {
    /// As the address names it.
    id: &'static str,
    name: &'static str,
    /// With those that are on other pages.
    count: usize,
    tasks: Vec<TaskView>,
    newer: Option<String>,
    older: Option<String>,
}

/// Those of which the first page has only the latest.
#[derive(Clone, Copy)]
enum Long {
    Completed,
    Deleted,
}

struct TaskView {
    id: i64,
    content: String,
    status: TaskStatus,
    when: Option<String>,
    next: Option<String>,
    mode: Option<&'static str>,
    outside: bool,
    /// Of a call that has added it.
    run: Option<i64>,
    prompt: Option<String>,
    profile: String,
    last: Option<String>,
    result: Option<Html>,
    /// Of the last result.
    finding: Option<Finding>,
    reason: Option<String>,
    deleted: Option<String>,
    worker: Option<i64>,
    thread: i64,
    thread_name: String,
    /// Why what was just asked for could not be done.
    refused: Option<String>,
}

struct Finding {
    worker: i64,
    words: &'static str,
    reason: Option<String>,
}

struct Form {
    is_open: bool,
    draft: Draft,
    key: String,
    threads: Option<Select>,
    days: Select,
    units: Select,
    profiles: Select,
    refused: Option<String>,
}

/// The fields as they were typed.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Draft {
    key: String,
    thread: String,
    content: String,
    schedule_type: String,
    at: String,
    day_of_week: String,
    day_of_month: String,
    every: String,
    unit: String,
    window_start: String,
    window_end: String,
    execution_mode: String,
    ai_prompt: String,
    profile: String,
}

impl Draft {
    fn empty() -> Self {
        Self { execution_mode: "reminder".into(), unit: "minutes".into(), ..Self::default() }
    }

    /// What the tool `task` would be called with. Fields that do not belong to the chosen schedule or mode are hidden
    /// in the form, so what is left in them is not meant.
    fn arguments(&self) -> Map<String, Value> {
        let mut args = Map::new();
        let mut put = |name: &str, value: &str| drop(args.insert(name.to_owned(), value.into()));
        // Browsers send the line breaks of a text field as CRLF.
        put("content", &self.content.replace("\r\n", "\n"));
        put("execution_mode", &self.execution_mode);
        if self.execution_mode != "reminder" {
            put("ai_prompt", &self.ai_prompt.replace("\r\n", "\n"));
            put("profile", &self.profile);
        }
        if !self.schedule_type.is_empty() {
            put("schedule_type", &self.schedule_type);
        }
        let seconds = self.seconds();
        for name in parts_of(&self.schedule_type).unwrap_or_default() {
            let value = match *name {
                "at" => &self.at,
                "day_of_week" => &self.day_of_week,
                "day_of_month" => self.day_of_month.trim(),
                "interval_seconds" => &seconds,
                "window_start" => &self.window_start,
                "window_end" => &self.window_end,
                _ => continue,
            };
            put(name, value);
        }
        args
    }

    /// As it was typed if it is no number, so that it is refused.
    fn seconds(&self) -> String {
        let every = self.every.trim();
        let unit = UNITS.iter().find(|(name, _)| *name == self.unit).map(|(_, seconds)| *seconds);
        let seconds = every.parse::<u64>().ok().zip(unit).and_then(|(every, unit)| every.checked_mul(unit));
        seconds.map_or_else(|| every.to_owned(), |seconds| seconds.to_string())
    }

    fn is(&self, name: &str) -> bool {
        self.schedule_type == name
    }

    fn does(&self, mode: &str) -> bool {
        self.execution_mode == mode
    }
}

#[derive(Default, Deserialize)]
struct Asked {
    /// Of the completed tasks, from 1 on.
    page: Option<u32>,
    /// As `page`, of the deleted ones.
    deleted_page: Option<u32>,
    /// The task that was just deleted.
    deleted: Option<i64>,
    /// The first change in the log.
    changes: Option<i64>,
    /// The change that was just made.
    done: Option<i64>,
}

/// What the page says besides the tasks.
#[derive(Default)]
struct Said {
    status: StatusCode,
    /// The task that was just deleted.
    deleted: Option<i64>,
    changes: Option<i64>,
    done: Option<i64>,
    not_undone: Html,
}

/// The page with the reason why a change of a task was not undone.
pub(super) async fn refused(st: &AppState, ctx: &Ctx, status: StatusCode, why: Refused) -> Result<Response, OcError> {
    page(st, ctx, Draft::empty(), None, None, Said { status, not_undone: Html::render(&why), ..Said::default() }).await
}

async fn tasks(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    for (long, number) in [(Long::Completed, asked.page), (Long::Deleted, asked.deleted_page)] {
        if let Some(number) = number.filter(|number| *number != 1) {
            return later_page(&st, &ctx, long, number).await;
        }
    }
    let Asked { deleted, changes, done, .. } = asked;
    page(&st, &ctx, Draft::empty(), None, None, Said { deleted, changes, done, ..Said::default() }).await
}

/// `refused` says why the draft was not added, and `undone` why something could not be done with this task.
async fn page(
    st: &AppState,
    ctx: &Ctx,
    draft: Draft,
    refused: Option<String>,
    mut undone: Option<(i64, String)>,
    said: Said,
) -> Result<Response, OcError> {
    let (user, timezone) = (&ctx.user, &st.settings.timezone);
    let of = async |status| st.service.tasks(user, None, TaskFilter::Only(status)).await.map_err(owners_only);
    let (active, paused) = (of(TaskStatus::Active).await?, of(TaskStatus::Paused).await?);
    let (completed, all) = Long::Completed.tasks(st, user, 0).await?;
    let (deleted_ones, all_deleted) = Long::Deleted.tasks(st, user, 0).await?;
    let workers = st.service.open_workers_of_tasks(user).await?;
    let threads = st.service.threads(user).await?;
    let is_open = (active.is_empty() && paused.is_empty() && all == 0) || refused.is_some();

    let mut group = |id, name, count, tasks: Vec<Task>| {
        let tasks = tasks.into_iter().map(|task| {
            let worker = workers.iter().find(|(id, _)| *id == task.id).map(|(_, worker)| *worker);
            let refused = undone.take_if(|(id, _)| *id == task.id).map(|(_, sentence)| sentence);
            TaskView { worker, refused, ..TaskView::new(st, task, &threads) }
        });
        Group { id, name, count, tasks: tasks.collect(), newer: None, older: None }
    };
    let groups = [
        group("active", "Active", active.len(), active),
        group("paused", "Paused", paused.len(), paused),
        Group {
            older: Long::Completed.older(1, all),
            ..group("completed", Long::Completed.name(), all as usize, completed)
        },
        Group {
            older: Long::Deleted.older(1, all_deleted),
            ..group("deleted", Long::Deleted.name(), all_deleted as usize, deleted_ones)
        },
    ];
    let body = TasksPage {
        groups: groups.into_iter().filter(|group| !group.tasks.is_empty()).collect(),
        timezone: timezone.clone(),
        form: Some(Form::new(st, draft, &threads, refused, is_open)),
        refused: undone.map(|(_, sentence)| sentence),
        not_undone: said.not_undone,
        log: log(st, ctx, Area::Tasks, said.changes).await?,
    };
    let mut page = workbench(st, ctx, &[("/tasks".into(), "Tasks".into())], "Tasks", Html::render(&body));
    if let Some(change) = said.done {
        page.notices = done(st, ctx, change).await?;
    }
    if let Some(id) = said.deleted {
        page.notices = match st.service.deleted_task(user, id).await.map_err(OcError::from) {
            Ok(task) => Html::render(&Undo { id, name: one_line(&task.content) }),
            // It has been brought back since, or never was.
            Err(OcError::NotFound) => Html::default(),
            Err(error) => return Err(error),
        };
    }
    Ok((said.status, page).into_response())
}

impl Long {
    fn name(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Deleted => "Deleted in the last 30 days",
        }
    }

    fn address(self, number: u32) -> String {
        match self {
            _ if number == 1 => "/tasks".into(),
            Self::Completed => format!("/tasks?page={number}"),
            Self::Deleted => format!("/tasks?deleted_page={number}"),
        }
    }

    /// The page after this one, if there is something on it.
    fn older(self, number: u32, all: u32) -> Option<String> {
        (all.div_ceil(ON_A_PAGE) > number).then(|| self.address(number + 1))
    }

    async fn tasks(self, st: &AppState, user: &User, skip: u32) -> Result<(Vec<Task>, u32), OcError> {
        let tasks = match self {
            Self::Completed => st.service.completed_tasks(user, skip, ON_A_PAGE).await,
            Self::Deleted => st.service.deleted_tasks(user, skip, ON_A_PAGE).await,
        };
        tasks.map_err(owners_only)
    }
}

/// The tasks that the first page leaves out.
async fn later_page(st: &AppState, ctx: &Ctx, long: Long, number: u32) -> Result<Response, OcError> {
    let (user, timezone) = (&ctx.user, &st.settings.timezone);
    let before = number.checked_sub(1).and_then(|pages| pages.checked_mul(ON_A_PAGE)).ok_or(OcError::NotFound)?;
    let (tasks, all) = long.tasks(st, user, before).await?;
    if tasks.is_empty() {
        return Err(OcError::NotFound);
    }
    let threads = st.service.threads(user).await?;
    let (id, title) = match long {
        Long::Completed => ("completed", "Completed tasks"),
        Long::Deleted => ("deleted", "Deleted tasks"),
    };
    let group = Group {
        id,
        name: long.name(),
        count: all as usize,
        tasks: tasks.into_iter().map(|task| TaskView::new(st, task, &threads)).collect(),
        newer: Some(long.address(number - 1)),
        older: long.older(number, all),
    };
    let body = TasksPage {
        groups: vec![group],
        timezone: timezone.clone(),
        form: None,
        refused: None,
        not_undone: Html::default(),
        log: Html::default(),
    };
    let trail = [("/tasks".into(), "Tasks".into()), (long.address(number), format!("Page {number}"))];
    Ok(workbench(st, ctx, &trail, title, Html::render(&body)).into_response())
}

/// Where the task stands now.
async fn place_of(st: &AppState, ctx: &Ctx, id: i64) -> Result<String, OcError> {
    let task = st.service.task(&ctx.user, id).await?;
    let page = if task.status == TaskStatus::Completed {
        st.service.completed_before(&ctx.user, id).await? / ON_A_PAGE + 1
    } else {
        1
    };
    Ok(format!("{}#task-{id}", Long::Completed.address(page)))
}

impl TaskView {
    fn new(st: &AppState, task: Task, threads: &[Thread]) -> Self {
        let timezone = &st.settings.timezone;
        let local = |time: OffsetDateTime| shown(time, timezone, "%A %Y-%m-%d %H:%M");
        let of_thread = threads.iter().find(|thread| thread.id == task.thread_id);
        Self {
            id: task.id,
            content: task.content,
            status: task.status,
            when: task.schedule.as_ref().map(|schedule| schedule.describe(timezone)),
            // Of any other task it is when it would have been due.
            next: task.next_at.filter(|_| task.status == TaskStatus::Active).map(local),
            mode: match task.mode {
                TaskMode::Reminder => None,
                TaskMode::AutonomousNotify => Some("done by a worker, which reports"),
                TaskMode::AutonomousSilent => Some("done by a worker, which reports only failures"),
            },
            outside: task.outside,
            run: task.asked_run,
            prompt: task.prompt,
            profile: task.profile.unwrap_or_else(|| DEFAULT_PROFILE.to_owned()),
            last: task.last_fired_at.map(local),
            result: task.last_result.filter(|result| !result.trim().is_empty()).map(|result| to_html(&result)),
            finding: task.finding.and_then(|of| {
                // Only a worker that is done leaves a result with a finding.
                let words = finding(st, RunStatus::Done, of.verdict)?;
                Some(Finding { worker: of.worker, words, reason: of.reason })
            }),
            reason: task.reason.map(|reason| match reason.as_str() {
                FIRED => "It was due and has run.".to_owned(),
                NOT_RUN => "It was due, but could not run.".to_owned(),
                _ => reason,
            }),
            deleted: task.deleted_at.map(local),
            worker: None,
            thread: task.thread_id,
            thread_name: of_thread.map(|thread| thread.name.clone()).unwrap_or_default(),
            refused: None,
        }
    }
}

impl Form {
    fn new(st: &AppState, draft: Draft, threads: &[Thread], refused: Option<String>, is_open: bool) -> Self {
        let select = |name: &str, label: &str, options: Vec<(String, String)>, selected: &str| Select {
            name: name.into(),
            label: label.into(),
            options,
            selected: selected.into(),
            attrs: HxAttrs::new(),
        };
        let owned = |(value, text): &(&str, &str)| ((*value).to_owned(), (*text).to_owned());
        let same = |name: &str| (name.to_owned(), name.to_owned());
        let profile = if draft.profile.is_empty() { DEFAULT_PROFILE } else { &draft.profile };
        let of_threads = threads.iter().map(|thread| (thread.id.to_string(), thread.name.clone())).collect();
        Self {
            is_open,
            key: uuid::Uuid::new_v4().to_string(),
            threads: (!threads.is_empty()).then(|| select("thread", "Chat", of_threads, &draft.thread)),
            days: select("day_of_week", "Day of the week", DAYS.iter().map(owned).collect(), &draft.day_of_week),
            units: select("unit", "Unit", UNITS.iter().map(|(name, _)| same(name)).collect(), &draft.unit),
            profiles: select(
                "profile",
                "Tools of the worker",
                st.settings.profile_names().into_iter().map(same).collect(),
                profile,
            ),
            draft,
            refused,
        }
    }
}

async fn add(State(st): State<AppState>, ctx: Ctx, Fields(draft): Fields<Draft>) -> Result<Response, OcError> {
    if !st.service.is_owner(&ctx.user) {
        return Err(OcError::NotFound);
    }
    let thread = draft.thread.parse().map_err(|_| OcError::NotFound)?;
    let arguments = draft.arguments();
    let said = Value::from(arguments.clone()).to_string();
    let Some(claim) = st.sent.claim(ctx.user.id, &draft.key, thread, &format!("/tasks {said}")) else {
        return Ok(Redirect::to("/tasks").into_response());
    };
    let (service, user) = (st.service.clone(), ctx.user.clone());
    // As for a message: it can still be saved when nobody waits for the response any more.
    let added = to_the_end(async move {
        let task = service.add_task(&user, thread, arguments).await?;
        claim.keep();
        Ok(task)
    });
    match added.await.map_err(OcError::from) {
        Ok(task) => Ok(Redirect::to(&format!("/tasks#task-{}", task.id)).into_response()),
        Err(OcError::Unprocessable(sentence)) => {
            let page = page(&st, &ctx, draft, Some(sentence), None, Said::default()).await?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, page).into_response())
        }
        Err(error) => Err(error),
    }
}

async fn act(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Path<(i64, String)>, axum::extract::rejection::PathRejection>,
) -> Result<Response, OcError> {
    let Path((id, action)) = asked.map_err(|_| OcError::NotFound)?;
    let (service, user) = (&st.service, &ctx.user);
    let done = match action.as_str() {
        "pause" => service.task_action(user, id, TaskAction::Pause).await.map(drop),
        "resume" => service.task_action(user, id, TaskAction::Resume).await.map(drop),
        "complete" => service.task_action(user, id, TaskAction::Complete).await.map(drop),
        "delete" => service.task_action(user, id, TaskAction::Delete).await.map(drop),
        "restore" => service.restore_task(user, id).await.map(drop),
        _ => return Err(OcError::NotFound),
    };
    let (status, sentence) = match done.map_err(owners_only) {
        Ok(()) if action == "delete" => return Ok(Redirect::to(&format!("/tasks?deleted={id}")).into_response()),
        Ok(()) => return Ok(Redirect::to(&place_of(&st, &ctx, id).await?).into_response()),
        Err(OcError::Unprocessable(sentence)) => (StatusCode::UNPROCESSABLE_ENTITY, sentence),
        Err(OcError::Conflict(sentence)) => (StatusCode::CONFLICT, sentence),
        Err(error) => return Err(error),
    };
    // A task that could not be brought back still can be, once there is room for it.
    let deleted = (action == "restore").then_some(id);
    let page = page(&st, &ctx, Draft::empty(), None, Some((id, sentence)), Said { deleted, ..Said::default() }).await?;
    Ok((status, page).into_response())
}
