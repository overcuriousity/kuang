//! The tasks of the owner, and the form for a new one.

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::trash::UNDO_MS;
use oc_kit::ui::{Html, HxAttrs, Icon, Select};
use serde::Deserialize;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::markdown::to_html;
use super::{Ctx, Fields, owners_only, workbench};
use crate::commands::TaskAction;
use crate::engine::prompt::shown;
use crate::engine::to_the_end;
use crate::state::AppState;
use crate::store::{FIRED, NOT_RUN, Task, TaskFilter, TaskMode, TaskStatus, Thread};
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

/// Of the completed tasks, on one page.
const LAST_COMPLETED: u32 = 20;

pub fn routes() -> Router<AppState> {
    Router::new().route("/tasks", get(tasks).post(add)).route("/tasks/{id}/{action}", post(act))
}

#[derive(Template)]
#[template(path = "tasks.html")]
struct TasksPage {
    groups: Vec<Group>,
    timezone: String,
    /// Nothing on the later pages, which have only completed tasks.
    form: Option<Form>,
    /// About a task that is not on the page.
    refused: Option<String>,
    newer: Option<String>,
    older: Option<String>,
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
}

struct TaskView {
    id: i64,
    content: String,
    status: TaskStatus,
    when: Option<String>,
    next: Option<String>,
    mode: Option<&'static str>,
    prompt: Option<String>,
    profile: String,
    last: Option<String>,
    result: Option<Html>,
    reason: Option<String>,
    deleted: Option<String>,
    worker: Option<i64>,
    thread: i64,
    thread_name: String,
    /// Why what was just asked for could not be done.
    refused: Option<String>,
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
    /// The task that was just deleted.
    deleted: Option<i64>,
}

async fn tasks(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Response, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    if let Some(number) = asked.page.filter(|number| *number != 1) {
        return completed_page(&st, &ctx, number).await;
    }
    page(&st, &ctx, Draft::empty(), None, None, asked.deleted).await
}

/// `refused` says why the draft was not added, and `undone` why something could not be done with this task.
async fn page(
    st: &AppState,
    ctx: &Ctx,
    draft: Draft,
    refused: Option<String>,
    mut undone: Option<(i64, String)>,
    deleted: Option<i64>,
) -> Result<Response, OcError> {
    let (user, timezone) = (&ctx.user, &st.settings.timezone);
    let of = async |status| st.service.tasks(user, None, TaskFilter::Only(status)).await.map_err(owners_only);
    let (active, paused) = (of(TaskStatus::Active).await?, of(TaskStatus::Paused).await?);
    let deleted_ones = st.service.deleted_tasks(user).await?;
    let (completed, all) = st.service.completed_tasks(user, 0, LAST_COMPLETED).await?;
    let workers = st.service.open_workers_of_tasks(user).await?;
    let threads = st.service.threads(user).await?;
    let is_open = (active.is_empty() && paused.is_empty() && all == 0) || refused.is_some();

    let mut group = |id, name, count, tasks: Vec<Task>| {
        let tasks = tasks.into_iter().map(|task| {
            let worker = workers.iter().find(|(id, _)| *id == task.id).map(|(_, worker)| *worker);
            let refused = undone.take_if(|(id, _)| *id == task.id).map(|(_, sentence)| sentence);
            TaskView { worker, refused, ..TaskView::new(task, &threads, timezone) }
        });
        Group { id, name, count, tasks: tasks.collect() }
    };
    let groups = [
        group("active", "Active", active.len(), active),
        group("paused", "Paused", paused.len(), paused),
        group("completed", "Completed", all as usize, completed),
        group("deleted", "Deleted in the last 30 days", deleted_ones.len(), deleted_ones),
    ];
    let body = TasksPage {
        groups: groups.into_iter().filter(|group| !group.tasks.is_empty()).collect(),
        timezone: timezone.clone(),
        form: Some(Form::new(st, draft, &threads, refused, is_open)),
        refused: undone.map(|(_, sentence)| sentence),
        newer: None,
        older: (all > LAST_COMPLETED).then(|| "/tasks?page=2".to_owned()),
    };
    let mut page = workbench(st, ctx, &[("/tasks".into(), "Tasks".into())], "Tasks", Html::render(&body));
    if let Some(id) = deleted {
        page.notices = match st.service.deleted_task(user, id).await.map_err(OcError::from) {
            Ok(task) => Html::render(&Undo { id, name: one_line(&task.content) }),
            // It has been brought back since, or never was.
            Err(OcError::NotFound) => Html::default(),
            Err(error) => return Err(error),
        };
    }
    Ok(page.into_response())
}

/// The completed tasks that the first page leaves out.
async fn completed_page(st: &AppState, ctx: &Ctx, number: u32) -> Result<Response, OcError> {
    let (user, timezone) = (&ctx.user, &st.settings.timezone);
    let before = number.checked_sub(1).and_then(|pages| pages.checked_mul(LAST_COMPLETED)).ok_or(OcError::NotFound)?;
    let (tasks, all) = st.service.completed_tasks(user, before, LAST_COMPLETED).await.map_err(owners_only)?;
    if tasks.is_empty() {
        return Err(OcError::NotFound);
    }
    let threads = st.service.threads(user).await?;
    let more = all > before + LAST_COMPLETED;
    let tasks = tasks.into_iter().map(|task| TaskView::new(task, &threads, timezone)).collect();
    let body = TasksPage {
        groups: vec![Group { id: "completed", name: "Completed", count: all as usize, tasks }],
        timezone: timezone.clone(),
        form: None,
        refused: None,
        newer: Some(if number == 2 { "/tasks".into() } else { format!("/tasks?page={}", number - 1) }),
        older: more.then(|| format!("/tasks?page={}", number + 1)),
    };
    let trail = [("/tasks".into(), "Tasks".into()), (format!("/tasks?page={number}"), format!("Page {number}"))];
    Ok(workbench(st, ctx, &trail, "Completed tasks", Html::render(&body)).into_response())
}

impl TaskView {
    fn new(task: Task, threads: &[Thread], timezone: &str) -> Self {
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
            prompt: task.prompt,
            profile: task.profile.unwrap_or_else(|| DEFAULT_PROFILE.to_owned()),
            last: task.last_fired_at.map(local),
            result: task.last_result.filter(|result| !result.trim().is_empty()).map(|result| to_html(&result)),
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
            let page = page(&st, &ctx, draft, Some(sentence), None, None).await?;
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
        Ok(()) => return Ok(Redirect::to(&format!("/tasks#task-{id}")).into_response()),
        Err(OcError::Unprocessable(sentence)) => (StatusCode::UNPROCESSABLE_ENTITY, sentence),
        Err(OcError::Conflict(sentence)) => (StatusCode::CONFLICT, sentence),
        Err(error) => return Err(error),
    };
    // A task that could not be brought back still can be, once there is room for it.
    let deleted = (action == "restore").then_some(id);
    let page = page(&st, &ctx, Draft::empty(), None, Some((id, sentence)), deleted).await?;
    Ok((status, page).into_response())
}
