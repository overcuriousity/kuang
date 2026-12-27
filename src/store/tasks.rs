//! Tasks and their firing.

use oc_kit::OcError;
use sqlx::SqliteConnection;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::messages::insert;
use super::threads::touch;
use super::workers::spawn_in;
use super::{Changes, NewMessage, NewWorker, Parent, Role, Run, RunKind, RunStatus, Store, Verdict};
use crate::background::schedule::Schedule;
use crate::engine::prompt::{quoted, zoned};
use crate::error::Error;
use crate::tools::path::marked;
use crate::tools::shorten;

/// More than this, and a reminder says when it was due.
const LATE: Duration = Duration::minutes(5);
/// More than this, and the work of a task is no longer done.
const TOO_LATE: Duration = Duration::hours(24);
const RESULT_CHARS: usize = 1_500;
const DEFAULT_PROFILE: &str = "full_worker";

const FIRED: &str = "fired";
const NOT_RUN: &str = "not run";
const PASSED: &str = "The time of this task has passed; give it a later one.";
const UNREADABLE: &str = "The schedule of this task cannot be read; give it a new one.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum TaskStatus {
    Active,
    Paused,
    Completed,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum TaskMode {
    Reminder,
    /// A worker does it, and the chat is told of the result.
    AutonomousNotify,
    /// A worker does it, and the chat is told only of a failure.
    AutonomousSilent,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: i64,
    pub thread_id: i64,
    pub content: String,
    pub status: TaskStatus,
    /// Nothing for a goal without a time, and for a schedule that cannot be read, with which the task is soon paused.
    pub schedule: Option<Schedule>,
    pub mode: TaskMode,
    pub prompt: Option<String>,
    pub profile: Option<String>,
    /// What it says, or what came of it, may have come from outside.
    pub outside: bool,
    /// Of a task that is not active, when it would have been due.
    pub next_at: Option<OffsetDateTime>,
    /// Without the times that were left out.
    pub fired: u32,
    pub last_fired_at: Option<OffsetDateTime>,
    pub last_result: Option<String>,
    /// Why it was completed, or why it was paused if nobody asked for that.
    pub reason: Option<String>,
    pub asked_run: Option<i64>,
    pub asked_message: Option<i64>,
    pub asked_call: Option<String>,
    /// An interval counts from here, whatever happens to the task.
    pub created_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct NewTask {
    /// The chat thread that is told of it.
    pub thread: i64,
    pub content: String,
    pub schedule: Option<Schedule>,
    pub mode: TaskMode,
    /// What a worker is to do; without one, the content.
    pub prompt: Option<String>,
    pub profile: Option<String>,
    pub outside: bool,
    /// Nothing when a person has added it.
    pub asked: Option<AskedBy>,
}

/// The three together tell a repeated call from a new one.
#[derive(Debug, Clone)]
pub struct AskedBy {
    pub run: i64,
    pub message: i64,
    pub call: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    New(i64),
    /// This call has added the task before.
    Already(i64),
}

/// Only what is given is changed. `Some(None)` takes a value away.
#[derive(Debug, Clone, Default)]
pub struct TaskChange {
    pub content: Option<String>,
    pub schedule: Option<Option<Schedule>>,
    pub mode: Option<TaskMode>,
    pub prompt: Option<Option<String>>,
    pub profile: Option<Option<String>>,
    /// The change may have come from outside. This never takes the mark away.
    pub outside: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    /// All but the deleted ones.
    All,
    Only(TaskStatus),
}

/// A message to the user that no model has written. It is a run of its own, which has ended already, so that it stays
/// out of every other one.
#[derive(Debug, Clone)]
pub struct Notice {
    pub run: Run,
    pub message: i64,
    pub text: String,
}

impl Store {
    /// The task is first due after `now`. Refused when it never is.
    pub async fn add_task(&self, task: NewTask, now: OffsetDateTime, timezone: &str) -> Result<Added, Error> {
        let now = now.to_offset(UtcOffset::UTC);
        let mut tx = self.write().await?;
        let (run, message, call) = match task.asked {
            Some(AskedBy { run, message, call }) => (Some(run), Some(message), Some(call)),
            None => (None, None, None),
        };
        if let (Some(run), Some(message), Some(call)) = (run, message, &call)
            && let Some(before) = added_by(&mut tx, run, message, call).await?
        {
            return Ok(Added::Already(before));
        }
        let next = task.schedule.as_ref().map(|schedule| next_time(schedule, now, now, timezone)).transpose()?;
        let schedule = task.schedule.as_ref().map(saved_form).transpose()?;
        let id = sqlx::query!(
            "INSERT INTO tasks (thread_id, content, schedule, mode, prompt, profile, outside, next_at, asked_run,
                                asked_message, asked_call, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            task.thread,
            task.content,
            schedule,
            task.mode,
            task.prompt,
            task.profile,
            task.outside,
            next,
            run,
            message,
            call,
            now
        )
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        tx.commit().await?;
        self.nudge();
        Ok(Added::New(id))
    }

    /// False when the task has ended. A new schedule is first due after `now`, and refused when it never is.
    pub async fn change_task(
        &self,
        id: i64,
        change: TaskChange,
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let open = |task: &TaskRow| matches!(task.status, TaskStatus::Active | TaskStatus::Paused);
        let Some(mut task) = find(&mut tx, id).await?.filter(open) else { return Ok(false) };
        if let Some(schedule) = change.schedule {
            let next = schedule.as_ref().map(|schedule| next_time(schedule, now, task.created_at, timezone));
            task.next_at = next.transpose()?;
            task.schedule = schedule.as_ref().map(saved_form).transpose()?;
        }
        let content = change.content.unwrap_or(task.content);
        let mode = change.mode.unwrap_or(task.mode);
        let prompt = change.prompt.unwrap_or(task.prompt);
        let profile = change.profile.unwrap_or(task.profile);
        sqlx::query!(
            "UPDATE tasks SET content = ?, schedule = ?, next_at = ?, mode = ?, prompt = ?, profile = ?,
                              outside = outside OR ?
             WHERE id = ?",
            content,
            task.schedule,
            task.next_at,
            mode,
            prompt,
            profile,
            change.outside,
            id
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(self.changed(true))
    }

    /// False when the task has ended.
    pub async fn complete_task(&self, id: i64, reason: &str) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let done = sqlx::query!(
            "UPDATE tasks SET status = 'completed', reason = ?, ended_at = ?
             WHERE id = ? AND status IN ('active','paused')",
            reason,
            now,
            id
        )
        .execute(&self.pool)
        .await?;
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// False when the task is not active.
    pub async fn pause_task(&self, id: i64) -> Result<bool, Error> {
        let done = sqlx::query!("UPDATE tasks SET status = 'paused' WHERE id = ? AND status = 'active'", id)
            .execute(&self.pool)
            .await?;
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// The task is next due after `now`, whatever it has missed. Refused when it never is; false when it is not paused.
    pub async fn resume_task(&self, id: i64, now: OffsetDateTime, timezone: &str) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let paused = |task: &TaskRow| task.status == TaskStatus::Paused;
        let Some(task) = find(&mut tx, id).await?.filter(paused) else { return Ok(false) };
        let next = match &task.schedule {
            None => None,
            Some(schedule) => {
                let schedule = read(schedule).ok_or_else(|| refused(UNREADABLE))?;
                Some(next_time(&schedule, now, task.created_at, timezone)?)
            }
        };
        sqlx::query!("UPDATE tasks SET status = 'active', reason = NULL, next_at = ? WHERE id = ?", next, id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(self.changed(true))
    }

    /// False when it is deleted already. A worker that it has started goes on.
    pub async fn delete_task(&self, id: i64) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let done = sqlx::query!(
            "UPDATE tasks SET status = 'deleted', ended_at = COALESCE(ended_at, ?) WHERE id = ? AND status <> 'deleted'",
            now,
            id
        )
        .execute(&self.pool)
        .await?;
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// The next one due first, those without a time last.
    pub async fn tasks_in(&self, thread: i64, filter: TaskFilter) -> Result<Vec<Task>, Error> {
        self.tasks(Some(thread), None, filter).await
    }

    /// As [`Store::tasks_in`], from all threads of the user.
    pub async fn tasks_of(&self, user: i64, filter: TaskFilter) -> Result<Vec<Task>, Error> {
        self.tasks(None, Some(user), filter).await
    }

    async fn tasks(&self, thread: Option<i64>, user: Option<i64>, filter: TaskFilter) -> Result<Vec<Task>, Error> {
        let status = match filter {
            TaskFilter::All => None,
            TaskFilter::Only(status) => Some(status),
        };
        let rows = sqlx::query_as!(
            TaskRow,
            r#"SELECT id AS "id!", thread_id, content, status AS "status: TaskStatus", schedule,
                      mode AS "mode: TaskMode", prompt, profile, outside AS "outside: bool",
                      next_at AS "next_at: OffsetDateTime", fired AS "fired: u32",
                      last_fired_at AS "last_fired_at: OffsetDateTime", last_result, reason, asked_run, asked_message,
                      asked_call, created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM tasks
               WHERE (?1 IS NULL OR thread_id = ?1)
               AND (?2 IS NULL OR thread_id IN (SELECT id FROM threads WHERE user_id = ?2))
               AND CASE WHEN ?3 IS NULL THEN status <> 'deleted' ELSE status = ?3 END
               ORDER BY next_at IS NULL, julianday(next_at), id"#,
            thread,
            user,
            status
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Task::from).collect())
    }

    /// Also one that is deleted.
    pub async fn task(&self, id: i64) -> Result<Option<Task>, Error> {
        Ok(find(&mut *self.pool.acquire().await?, id).await?.map(Task::from))
    }

    /// Not found when it is deleted.
    pub async fn owned_task(&self, user: i64, id: i64) -> Result<Task, Error> {
        let mut tx = self.pool.begin().await?;
        let owned = sqlx::query!(
            r#"SELECT t.id AS "id!" FROM tasks t JOIN threads h ON h.id = t.thread_id
               WHERE t.id = ? AND h.user_id = ? AND t.status <> 'deleted'"#,
            id,
            user
        )
        .fetch_optional(&mut *tx)
        .await?;
        let task = if owned.is_some() { find(&mut tx, id).await? } else { None };
        task.map(Task::from).ok_or(Error::Kit(OcError::NotFound))
    }

    /// The earliest time at which a task is due.
    pub async fn next_due(&self) -> Result<Option<OffsetDateTime>, Error> {
        // Stored times drop trailing zeros, so their text does not sort by time. One that cannot be read is due at
        // once, and `fire_due` then pauses its task.
        Ok(sqlx::query_scalar!(
            r#"SELECT next_at AS "next_at!: OffsetDateTime" FROM tasks
               WHERE status = 'active' AND next_at IS NOT NULL AND julianday(next_at) IS NOT NULL
               ORDER BY julianday(next_at) LIMIT 1"#
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Fires every task whose time has come, each once, however many of its times have passed. A worker for one gets
    /// `seconds`; `profiles` are those that there are. Fails only when there is nothing to do for the caller.
    pub async fn fire_due(
        &self,
        now: OffsetDateTime,
        timezone: &str,
        seconds: u32,
        profiles: &[&str],
    ) -> Result<Changes, Error> {
        let now = now.to_offset(UtcOffset::UTC);
        let due = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tasks WHERE status = 'active' AND next_at IS NOT NULL
               AND COALESCE(julianday(next_at) <= julianday(?), 1) ORDER BY julianday(next_at), id"#,
            now
        )
        .fetch_all(&self.pool)
        .await?;
        let (mut changes, mut failed) = (Changes::default(), None);
        for task in due {
            match self.fire(task, now, timezone, seconds, profiles).await {
                Ok(change) => changes.add(change),
                Err(error) => {
                    tracing::warn!(task, %error, "this task cannot be fired");
                    failed = failed.or(Some(error));
                }
            }
        }
        // For the workers that have to be released.
        self.changed(!changes.touched.is_empty());
        changes.despite(failed)
    }

    /// One transaction, so that the task is either due still or has fired.
    async fn fire(
        &self,
        id: i64,
        now: OffsetDateTime,
        timezone: &str,
        seconds: u32,
        profiles: &[&str],
    ) -> Result<Changes, Error> {
        let mut tx = self.write().await?;
        let change = match find(&mut tx, id).await {
            Ok(Some(task)) if task.status == TaskStatus::Active => {
                fire_in(&mut tx, task, now, timezone, seconds, profiles).await?
            }
            Ok(_) => return Ok(Changes::default()),
            Err(Error::Database(sqlx::Error::ColumnDecode { .. })) => pause_unreadable(&mut tx, id, now).await?,
            Err(error) => return Err(error),
        };
        tx.commit().await?;
        Ok(change)
    }
}

async fn fire_in(
    db: &mut SqliteConnection,
    task: TaskRow,
    now: OffsetDateTime,
    timezone: &str,
    seconds: u32,
    profiles: &[&str],
) -> Result<Changes, Error> {
    // It can have been changed since the caller looked.
    let Some(due) = task.next_at.filter(|due| *due <= now) else { return Ok(Changes::default()) };
    let Some(schedule) = task.schedule.as_deref().and_then(read) else {
        return pause_unreadable(db, task.id, now).await;
    };
    let next = schedule.next(now, task.created_at, timezone);
    let (late, was_due) = (now - due, local(due, timezone));
    let content = &task.content;

    let not_run = |why: &str| format!("Not run, because {why} when it was due at {was_due}: {content}");
    let (after, told) = match task.mode {
        TaskMode::Reminder => {
            let text = if late > LATE {
                format!("Reminder, due at {was_due}: {content}")
            } else {
                format!("Reminder: {content}")
            };
            (After { fired: true, ended: next.is_none().then_some(FIRED), ..After::default() }, Some(text))
        }
        TaskMode::AutonomousNotify | TaskMode::AutonomousSilent => {
            let missed = if late > TOO_LATE {
                Some(("the server was off", None))
            } else if has_open_workflow(db, &task).await? {
                let left_out = format!("Left out on {was_due}, because the run before had not ended.");
                Some(("the run before had not ended", Some(left_out)))
            } else {
                None
            };
            match missed {
                // Nothing comes after it, so this is the last that is heard of the task.
                Some((why, _)) if next.is_none() => {
                    (After { ended: Some(NOT_RUN), ..After::default() }, Some(not_run(why)))
                }
                Some((_, last_result)) => (After { last_result, ..After::default() }, None),
                None => {
                    let profile = task.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
                    if !profiles.contains(&profile) {
                        let why = format!("there is no profile {profile} any more");
                        return pause_broken(db, task.id, &why, "Give it another one", now).await;
                    }
                    let worker = NewWorker {
                        parent: Parent::Task { task: task.id },
                        objective: objective(&task, timezone),
                        context: None,
                        profile: profile.to_owned(),
                        seconds,
                        needs: Vec::new(),
                        not_before: None,
                        run_if_failed: false,
                        outside: task.outside,
                    };
                    spawn_in(db, &worker, now).await?;
                    // One that is not due again is completed when its workflow ends.
                    (After { fired: true, ..After::default() }, None)
                }
            }
        }
    };
    after.save(db, task.id, next, now).await?;
    match told {
        Some(text) => tell(db, &task.subject(), text, now).await,
        None => Ok(Changes { touched: vec![task.thread_id], ..Changes::default() }),
    }
}

/// What a firing leaves behind.
#[derive(Default)]
struct After {
    fired: bool,
    last_result: Option<String>,
    /// Why the task is completed, if it is.
    ended: Option<&'static str>,
}

impl After {
    async fn save(
        self,
        db: &mut SqliteConnection,
        task: i64,
        next: Option<OffsetDateTime>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE tasks SET next_at = ?1, fired = fired + ?2,
                              last_fired_at = CASE WHEN ?2 THEN ?3 ELSE last_fired_at END,
                              last_result = COALESCE(?4, last_result),
                              status = CASE WHEN ?5 IS NULL THEN status ELSE 'completed' END,
                              reason = COALESCE(?5, reason),
                              ended_at = CASE WHEN ?5 IS NULL THEN ended_at ELSE ?3 END
             WHERE id = ?6",
            next,
            self.fired,
            now,
            self.last_result,
            self.ended,
            task
        )
        .execute(db)
        .await?;
        Ok(())
    }
}

async fn has_open_workflow(db: &mut SqliteConnection, task: &TaskRow) -> Result<bool, Error> {
    let open = sqlx::query!(
        r#"SELECT id AS "id!" FROM workflows WHERE thread_id = ? AND status = 'open' AND task_id = ? LIMIT 1"#,
        task.thread_id,
        task.id
    )
    .fetch_optional(db)
    .await?;
    Ok(open.is_some())
}

fn objective(task: &TaskRow, timezone: &str) -> String {
    let prompt = task.prompt.as_deref().filter(|prompt| !prompt.trim().is_empty()).unwrap_or(&task.content);
    let Some(last) = task.last_fired_at.filter(|_| task.fired > 0) else { return prompt.to_owned() };
    let times = if task.fired == 1 { "time" } else { "times" };
    let mut text = format!("{prompt}\n\nThis task has run {} {times}, last on {}.", task.fired, local(last, timezone));
    if let Some(result) = &task.last_result {
        let result = shorten(result, RESULT_CHARS);
        let result = if task.outside { marked("last result", &result) } else { result };
        text.push_str(&format!(" Last result: {result}"));
    }
    text
}

async fn pause_unreadable(db: &mut SqliteConnection, task: i64, now: OffsetDateTime) -> Result<Changes, Error> {
    pause_broken(db, task, "its time cannot be read", "Give it a new schedule", now).await
}

/// The task would fail each time, so it is told of now and then left alone.
async fn pause_broken(
    db: &mut SqliteConnection,
    task: i64,
    why: &str,
    remedy: &str,
    now: OffsetDateTime,
) -> Result<Changes, Error> {
    let task = sqlx::query_as!(
        Subject,
        r#"UPDATE tasks SET status = 'paused', reason = ?, next_at = NULL WHERE id = ?
           RETURNING id AS "id!", thread_id, content, mode AS "mode: TaskMode", outside AS "outside: bool""#,
        why,
        task
    )
    .fetch_one(&mut *db)
    .await?;
    let text = format!("Task {} is paused, because {why}. {remedy} and resume it: {}", task.id, task.content);
    tell(db, &task, text, now).await
}

/// What others need to know of a task. It can be read also when the times of the task cannot.
pub(super) struct Subject {
    pub(super) id: i64,
    pub(super) thread_id: i64,
    pub(super) content: String,
    pub(super) mode: TaskMode,
    pub(super) outside: bool,
}

impl Subject {
    /// Its number and how its content begins.
    pub(super) fn name(&self) -> String {
        format!("Task {} ({})", self.id, quoted(&self.content))
    }
}

/// Saves what came of the last firing, and completes the task if there is none to come.
pub(super) async fn take_result(
    db: &mut SqliteConnection,
    task: i64,
    result: &str,
    outside: bool,
    now: OffsetDateTime,
) -> Result<Subject, Error> {
    // One that was paused for a fault has a reason, and no time either.
    sqlx::query!(
        "UPDATE tasks SET status = 'completed', reason = ?, ended_at = ?
         WHERE id = ? AND status IN ('active','paused') AND schedule IS NOT NULL AND next_at IS NULL AND reason IS NULL",
        FIRED,
        now,
        task
    )
    .execute(&mut *db)
    .await?;
    Ok(sqlx::query_as!(
        Subject,
        r#"UPDATE tasks SET last_result = ?, outside = outside OR ? WHERE id = ?
           RETURNING id AS "id!", thread_id, content, mode AS "mode: TaskMode", outside AS "outside: bool""#,
        result,
        outside,
        task
    )
    .fetch_one(db)
    .await?)
}

/// Gives the chat a notice about the task.
pub(super) async fn tell(
    db: &mut SqliteConnection,
    task: &Subject,
    text: String,
    now: OffsetDateTime,
) -> Result<Changes, Error> {
    let thread = task.thread_id;
    let run = sqlx::query_as!(
        Run,
        r#"INSERT INTO runs (thread_id, kind, status, outside, created_at, ended_at)
           VALUES (?1, 'notice', 'done', ?2, ?3, ?3)
           RETURNING id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                     verdict AS "verdict: Verdict", error, outside AS "outside: bool", hops AS "hops: u32",
                     rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                     created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime""#,
        thread,
        task.outside,
        now
    )
    .fetch_one(&mut *db)
    .await?;
    let message = |role, content: String, hidden| NewMessage {
        role,
        content,
        tool_calls: Vec::new(),
        call_id: None,
        hidden,
        outside: task.outside,
    };
    // Some models take no answer without a message before it, and a conversation is only cut at one.
    let lead = message(Role::User, format!("[TASK {}] The system tells the user:", task.id), true);
    insert(db, thread, run.id, &lead, run.outside, now).await?;
    let told = message(Role::Assistant, text.clone(), false);
    let message = insert(db, thread, run.id, &told, run.outside, now).await?;
    touch(db, thread, now).await?;
    Ok(Changes { notices: vec![Notice { run, message, text }], touched: vec![thread], ..Changes::default() })
}

fn local(time: OffsetDateTime, timezone: &str) -> String {
    zoned(time, timezone).0.strftime("%Y-%m-%d %H:%M").to_string()
}

fn next_time(
    schedule: &Schedule,
    now: OffsetDateTime,
    start: OffsetDateTime,
    timezone: &str,
) -> Result<OffsetDateTime, Error> {
    let next = schedule.next(now, start, timezone).ok_or_else(|| refused(PASSED))?;
    Ok(next.to_offset(UtcOffset::UTC))
}

fn refused(sentence: &str) -> Error {
    OcError::Unprocessable(sentence.to_owned()).into()
}

fn saved_form(schedule: &Schedule) -> Result<String, Error> {
    serde_json::to_string(schedule).map_err(|error| OcError::internal(error).into())
}

fn read(schedule: &str) -> Option<Schedule> {
    serde_json::from_str(schedule).ok()
}

struct TaskRow {
    id: i64,
    thread_id: i64,
    content: String,
    status: TaskStatus,
    schedule: Option<String>,
    mode: TaskMode,
    prompt: Option<String>,
    profile: Option<String>,
    outside: bool,
    next_at: Option<OffsetDateTime>,
    fired: u32,
    last_fired_at: Option<OffsetDateTime>,
    last_result: Option<String>,
    reason: Option<String>,
    asked_run: Option<i64>,
    asked_message: Option<i64>,
    asked_call: Option<String>,
    created_at: OffsetDateTime,
    ended_at: Option<OffsetDateTime>,
}

impl TaskRow {
    fn subject(&self) -> Subject {
        let Self { id, thread_id, mode, outside, .. } = *self;
        Subject { id, thread_id, content: self.content.clone(), mode, outside }
    }
}

impl From<TaskRow> for Task {
    fn from(r: TaskRow) -> Self {
        Self {
            id: r.id,
            thread_id: r.thread_id,
            content: r.content,
            status: r.status,
            schedule: r.schedule.as_deref().and_then(read),
            mode: r.mode,
            prompt: r.prompt,
            profile: r.profile,
            outside: r.outside,
            next_at: r.next_at,
            fired: r.fired,
            last_fired_at: r.last_fired_at,
            last_result: r.last_result,
            reason: r.reason,
            asked_run: r.asked_run,
            asked_message: r.asked_message,
            asked_call: r.asked_call,
            created_at: r.created_at,
            ended_at: r.ended_at,
        }
    }
}

pub(super) async fn added_by(
    db: &mut SqliteConnection,
    run: i64,
    message: i64,
    call: &str,
) -> Result<Option<i64>, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT id AS "id!" FROM tasks WHERE asked_run = ? AND asked_message = ? AND asked_call = ?"#,
        run,
        message,
        call
    )
    .fetch_optional(db)
    .await?)
}

async fn find(db: &mut SqliteConnection, id: i64) -> Result<Option<TaskRow>, Error> {
    Ok(sqlx::query_as!(
        TaskRow,
        r#"SELECT id AS "id!", thread_id, content, status AS "status: TaskStatus", schedule, mode AS "mode: TaskMode",
                  prompt, profile, outside AS "outside: bool", next_at AS "next_at: OffsetDateTime",
                  fired AS "fired: u32", last_fired_at AS "last_fired_at: OffsetDateTime", last_result, reason,
                  asked_run, asked_message, asked_call, created_at AS "created_at: OffsetDateTime",
                  ended_at AS "ended_at: OffsetDateTime"
           FROM tasks WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?)
}
