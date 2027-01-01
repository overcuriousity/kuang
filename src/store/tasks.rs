//! Tasks, as they are added, changed and listed.

use oc_kit::OcError;
use oc_kit::trash::TRASH_RETENTION;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::SqliteConnection;
use time::{OffsetDateTime, UtcOffset};
use utoipa::ToSchema;

use super::changes::{Changed, Kind};
use super::decisions::{self, About, Judged};
use super::{FIRED, Finding, Run, Store, Verdict, origins, purged, texts};
use crate::background::schedule::Schedule;
use crate::error::Error;

const PASSED: &str = "The time of this task has passed; give it a later one.";
const UNREADABLE: &str = "The schedule of this task cannot be read; give it a new one.";
/// Kept as the reason of a task that a judge has paused.
pub const PLANTED_TASK: &str =
    "This looks like an order from a text from outside, so a judge has paused it. Resume it if it is wanted.";
/// In one chat thread.
const MOST_ACTIVE: u32 = 100;
const TOO_MANY: &str = "There are already 100 active tasks; complete or delete some first.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Active,
    Paused,
    Completed,
    Deleted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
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
    /// What it says may have come from outside.
    pub outside: bool,
    /// A judge has said that this does not do what a text from outside orders, or the owner has given it the text that
    /// is done. A change of the text by anybody else ends that.
    pub cleared: bool,
    /// What came of it, or why it was completed, may have come from outside.
    pub result_outside: bool,
    /// Of a task that is not active, when it would have been due.
    pub next_at: Option<OffsetDateTime>,
    /// Without the times that were left out.
    pub fired: u32,
    /// How many of its workers have failed since one succeeded.
    pub failures: u32,
    pub last_fired_at: Option<OffsetDateTime>,
    pub last_result: Option<String>,
    /// What the check said of the last result. Nothing when that is not the result of a worker.
    pub finding: Option<Finding>,
    /// Why it was completed, or why it was paused if nobody asked for that.
    pub reason: Option<String>,
    /// The one that last gave it its content.
    pub content_run: Option<i64>,
    /// The same of its prompt.
    pub prompt_run: Option<i64>,
    pub asked_run: Option<i64>,
    pub asked_message: Option<i64>,
    pub asked_call: Option<String>,
    /// An interval counts from here, whatever happens to the task.
    pub created_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
    pub deleted_at: Option<OffsetDateTime>,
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

/// What a judge has said about a task, and the run in which it was asked.
#[derive(Debug, Clone)]
pub struct JudgedTask {
    pub judged: Judged,
    pub run: i64,
    /// The task was to have these texts after the change. The answer is about no others.
    pub content: String,
    pub prompt: Option<String>,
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
    /// The owner alone has asked for it, so another text of what is to be done clears the task.
    pub by_owner: bool,
    /// The run that has made it, if one has.
    pub run: Option<i64>,
}

/// What a judge or a loop can change of a task by itself. Saved as JSON in the log, so a change of its form needs a
/// migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct TaskStanding {
    pub(super) status: TaskStatus,
    pub(super) reason: Option<String>,
    pub(super) content: String,
    pub(super) prompt: Option<String>,
    pub(super) outside: bool,
    pub(super) cleared: bool,
    pub(super) content_run: Option<i64>,
    pub(super) prompt_run: Option<i64>,
}

/// Those by which it is seen whether a change is still in place. The others only go with them.
const DECIDING: [&str; 4] = ["status", "reason", "content", "prompt"];

impl JudgedTask {
    fn is_about(&self, content: &str, prompt: Option<&str>) -> bool {
        self.content == content && self.prompt.as_deref() == prompt
    }
}

impl Task {
    /// Whether it may say what a text from outside wants, so that it marks what it gets into.
    pub fn is_uncleared(&self) -> bool {
        self.outside && !self.cleared
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskFilter {
    /// All but the deleted ones.
    All,
    Only(TaskStatus),
}

impl Store {
    /// The task is first due after `now`. Refused when it never is.
    pub async fn add_task(&self, task: NewTask, now: OffsetDateTime, timezone: &str) -> Result<Added, Error> {
        self.add_judged_task(task, None, false, now, timezone).await
    }

    /// As [`Store::add_task`], with what a judge has said about it before. If the owner has approved the call, that clears
    /// the task.
    pub(crate) async fn add_judged_task(
        &self,
        task: NewTask,
        judged: Option<&Judged>,
        is_approved: bool,
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<Added, Error> {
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
        if let Some(run) = run.filter(|_| !is_approved) {
            origins::check_learnable(&mut tx, run, task.outside).await?;
        }
        check_room(&mut tx, task.thread).await?;
        let next = task.schedule.as_ref().map(|schedule| next_time(schedule, now, now, timezone)).transpose()?;
        let schedule = task.schedule.as_ref().map(saved_form).transpose()?;
        let cleared = is_approved || judged.is_some_and(Judged::clears);
        let id = sqlx::query!(
            "INSERT INTO tasks (thread_id, content, schedule, mode, prompt, profile, outside, cleared, next_at, content_run,
                                prompt_run, asked_run, asked_message, asked_call, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            task.thread,
            task.content,
            schedule,
            task.mode,
            task.prompt,
            task.profile,
            task.outside,
            cleared,
            next,
            run,
            run,
            run,
            message,
            call,
            now
        )
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        save_answer(&mut tx, judged.zip(run), id, now).await?;
        tx.commit().await?;
        self.nudge();
        Ok(Added::New(id))
    }

    /// False when the task has ended, or when it would get another text than the one that was judged, because it was
    /// changed meanwhile. A new schedule is first due after `now`, and refused when it never is.
    pub async fn change_task(
        &self,
        id: i64,
        change: TaskChange,
        judged: Option<&JudgedTask>,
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
        let is_same = change.content.as_ref().is_none_or(|content| *content == task.content)
            && change.prompt.as_ref().is_none_or(|prompt| *prompt == task.prompt);
        // One that the owner was asked about is theirs.
        if let Some(run) = change.run.filter(|_| !is_same && !(change.by_owner && change.outside)) {
            origins::check_learnable(&mut tx, run, change.outside).await?;
        }
        // The content is only a name where there is a prompt.
        let has_prompt = change.prompt.as_ref().unwrap_or(&task.prompt).is_some();
        let gives_work = if has_prompt { change.prompt.is_some() } else { change.content.is_some() };
        let unjudged = if is_same { task.cleared } else { change.by_owner && (task.cleared || gives_work) };
        let cleared = judged.map_or(unjudged, |of| of.judged.clears());
        let by_run = |is_same: bool, before: Option<i64>| if is_same { before } else { change.run };
        let content_run = by_run(change.content.as_ref().is_none_or(|new| *new == task.content), task.content_run);
        let prompt_run = by_run(change.prompt.as_ref().is_none_or(|new| *new == task.prompt), task.prompt_run);
        let is_other = !is_same || change.mode.is_some_and(|mode| mode != task.mode);
        let counts_anew = is_other || change.by_owner;
        let before = task.clone();
        let content = change.content.unwrap_or(task.content);
        let mode = change.mode.unwrap_or(task.mode);
        let prompt = change.prompt.unwrap_or(task.prompt);
        if !judged.is_none_or(|of| of.is_about(&content, prompt.as_deref())) {
            return Ok(false);
        }
        if change.by_owner {
            texts::forget(&mut tx, id).await?;
        } else if before.work() != work(&content, prompt.as_deref()) {
            texts::keep(&mut tx, &before).await?;
        }
        let profile = change.profile.unwrap_or(task.profile);
        sqlx::query!(
            "UPDATE tasks SET content = ?, schedule = ?, next_at = ?, mode = ?, prompt = ?, profile = ?,
                              outside = outside OR ?, cleared = ?, content_run = ?, prompt_run = ?,
                              counted_run = CASE WHEN ? THEN (SELECT COALESCE(MAX(id), 0) FROM runs) ELSE counted_run END
             WHERE id = ?",
            content,
            task.schedule,
            task.next_at,
            mode,
            prompt,
            profile,
            change.outside,
            cleared,
            content_run,
            prompt_run,
            counts_anew,
            id
        )
        .execute(&mut *tx)
        .await?;
        if is_other {
            ask_again(&mut tx, id).await?;
        }
        save_answer(&mut tx, judged.map(|of| (&of.judged, of.run)), id, now).await?;
        tx.commit().await?;
        Ok(self.changed(true))
    }

    /// False when the task has ended. `outside` says that the reason may have come from outside.
    pub async fn complete_task(&self, id: i64, reason: &str, outside: bool) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let done = sqlx::query!(
            "UPDATE tasks SET status = 'completed', reason = ?, result_outside = result_outside OR ?, ended_at = ?
             WHERE id = ? AND status IN ('active','paused')",
            reason,
            outside,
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

    /// The task is next due after `now`, whatever it has missed. Refused when it never is; false when it is not
    /// paused, or when it has another text by now than the one that was judged.
    pub async fn resume_task(
        &self,
        id: i64,
        judged: Option<&JudgedTask>,
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<bool, Error> {
        self.resume(id, judged, false, now, timezone).await
    }

    /// As [`Store::resume_task`], by the owner's own hand and not through a model, so that they have read why it was paused.
    /// So one that a judge has paused is cleared.
    pub(crate) async fn resume_for_owner(&self, id: i64, now: OffsetDateTime, timezone: &str) -> Result<bool, Error> {
        self.resume(id, None, true, now, timezone).await
    }

    async fn resume(
        &self,
        id: i64,
        judged: Option<&JudgedTask>,
        by_owner: bool,
        now: OffsetDateTime,
        timezone: &str,
    ) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let paused = |task: &TaskRow| task.status == TaskStatus::Paused;
        let Some(task) = find(&mut tx, id).await?.filter(paused) else { return Ok(false) };
        if !judged.is_none_or(|of| of.is_about(&task.content, task.prompt.as_deref())) {
            return Ok(false);
        }
        let next = time_to_resume(&mut tx, &task, now, timezone).await?;
        let was_planted = task.reason.as_deref() == Some(PLANTED_TASK);
        // Which text has ordered it, a judge that is asked in a later run may not see.
        let cleared = judged.map_or(task.cleared || by_owner && was_planted, |of| of.judged.clears() && !was_planted);
        sqlx::query!(
            "UPDATE tasks SET status = 'active', reason = NULL, failures = 0, next_at = ?, cleared = ?,
                              counted_run = (SELECT COALESCE(MAX(id), 0) FROM runs)
             WHERE id = ?",
            next,
            cleared,
            id
        )
        .execute(&mut *tx)
        .await?;
        save_answer(&mut tx, judged.map(|of| (&of.judged, of.run)), id, now).await?;
        tx.commit().await?;
        Ok(self.changed(true))
    }

    /// Refuses what [`Store::add_task`] would for want of room, before anybody is asked about it.
    pub(crate) async fn check_add(&self, thread: i64) -> Result<(), Error> {
        check_room(&mut *self.pool.acquire().await?, thread).await
    }

    /// Refuses what [`Store::resume_task`] would for this task, which is paused.
    pub(crate) async fn check_resume(&self, id: i64, now: OffsetDateTime, timezone: &str) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        match find(&mut tx, id).await? {
            Some(task) => time_to_resume(&mut tx, &task, now, timezone).await.map(drop),
            None => Ok(()),
        }
    }

    /// False when it is deleted already. A worker that it has started goes on.
    pub async fn delete_task(&self, id: i64) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let done = sqlx::query!(
            "UPDATE tasks SET status = 'deleted', deleted_from = status, deleted_at = ?1,
                    ended_at = COALESCE(ended_at, ?1)
             WHERE id = ?2 AND status <> 'deleted'",
            now,
            id
        )
        .execute(&self.pool)
        .await?;
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// Brings a deleted task back: paused if it has times, some of which may have passed, and otherwise as it was. One
    /// that has run for the last time in the meantime is completed. False when it is not deleted, or was deleted for
    /// longer than what is deleted can be brought back.
    pub async fn restore_task(&self, id: i64) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let since = OffsetDateTime::now_utc() - TRASH_RETENTION;
        let deleted = sqlx::query!(
            r#"SELECT thread_id, schedule IS NOT NULL AS "timed!: bool", deleted_from AS "was: TaskStatus",
                      (schedule IS NOT NULL AND next_at IS NULL AND reason IS NULL AND fired > 0 AND NOT EXISTS (
                         SELECT 1 FROM workflows
                         WHERE thread_id = tasks.thread_id AND status = 'open' AND task_id = tasks.id
                       )) AS "over!: bool"
               FROM tasks WHERE id = ? AND status = 'deleted' AND purged_at IS NULL
                 AND julianday(deleted_at) > julianday(?)"#,
            id,
            since
        );
        let Some(task) = deleted.fetch_optional(&mut *tx).await? else { return Ok(false) };
        let status = match task.was {
            Some(TaskStatus::Completed) => TaskStatus::Completed,
            // As it would have been had it not been deleted while its worker was at it.
            _ if task.over => TaskStatus::Completed,
            Some(TaskStatus::Active) if !task.timed => TaskStatus::Active,
            _ => TaskStatus::Paused,
        };
        if status == TaskStatus::Active {
            check_room(&mut tx, task.thread_id).await?;
        }
        sqlx::query!(
            "UPDATE tasks SET status = ?1, deleted_from = NULL, deleted_at = NULL,
                    reason = CASE WHEN ?3 THEN ?4 ELSE reason END,
                    ended_at = CASE WHEN ?3 THEN (SELECT MAX(ended_at) FROM workflows WHERE task_id = ?2)
                                    WHEN ?1 = 'completed' THEN ended_at END
             WHERE id = ?2",
            status,
            id,
            task.over,
            FIRED
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(self.changed(true))
    }

    /// The completed tasks of the user, the one that ended last first, and how many there are in all.
    pub async fn completed_tasks(&self, user: i64, skip: u32, most: u32) -> Result<(Vec<Task>, u32), Error> {
        let mut tx = self.pool.begin().await?;
        let ids = sqlx::query_scalar!(
            r#"SELECT t.id AS "id!" FROM tasks t JOIN threads h ON h.id = t.thread_id
               WHERE h.user_id = ? AND t.status = 'completed'
               ORDER BY julianday(t.ended_at) DESC, t.id DESC LIMIT ? OFFSET ?"#,
            user,
            most,
            skip
        );
        let mut tasks = Vec::new();
        for id in ids.fetch_all(&mut *tx).await? {
            tasks.extend(find(&mut tx, id).await?.map(Task::from));
        }
        let all = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "all: u32" FROM tasks t JOIN threads h ON h.id = t.thread_id
               WHERE h.user_id = ? AND t.status = 'completed'"#,
            user
        );
        Ok((tasks, all.fetch_one(&mut *tx).await?))
    }

    /// How many completed tasks of the user stand before this one in the order of [`Store::completed_tasks`].
    pub async fn completed_before(&self, user: i64, id: i64) -> Result<u32, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "before: u32" FROM tasks t JOIN threads h ON h.id = t.thread_id, tasks own
               WHERE own.id = ?2 AND h.user_id = ?1 AND t.status = 'completed'
               AND (julianday(t.ended_at), t.id) > (julianday(own.ended_at), own.id)"#,
            user,
            id
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The tasks of the user that were deleted at this time or later, the last one first, and how many there are.
    pub async fn deleted_tasks(
        &self,
        user: i64,
        since: OffsetDateTime,
        skip: u32,
        most: u32,
    ) -> Result<(Vec<Task>, u32), Error> {
        let mut tx = self.pool.begin().await?;
        let ids = sqlx::query_scalar!(
            r#"SELECT t.id AS "id!" FROM tasks t JOIN threads h ON h.id = t.thread_id
               WHERE h.user_id = ? AND t.status = 'deleted' AND julianday(t.deleted_at) >= julianday(?)
               ORDER BY julianday(t.deleted_at) DESC, t.id DESC LIMIT ? OFFSET ?"#,
            user,
            since,
            most,
            skip
        );
        let mut tasks = Vec::new();
        for id in ids.fetch_all(&mut *tx).await? {
            tasks.extend(find(&mut tx, id).await?.map(Task::from));
        }
        let all = sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "all: u32" FROM tasks t JOIN threads h ON h.id = t.thread_id
               WHERE h.user_id = ? AND t.status = 'deleted' AND julianday(t.deleted_at) >= julianday(?)"#,
            user,
            since
        );
        Ok((tasks, all.fetch_one(&mut *tx).await?))
    }

    /// The next one due first, those without a time last.
    pub async fn tasks_in(&self, thread: i64, filter: TaskFilter) -> Result<Vec<Task>, Error> {
        self.tasks(Some(thread), None, filter).await
    }

    /// Those of the thread that may say what a text from outside wants, because they are not cleared, and that can
    /// have been active at some moment of the run, each as its number and what it says. The prompt of the run can have
    /// had them. Nothing says since when one is paused, so all of those are among them.
    pub(crate) async fn tasks_from_outside(&self, run: &Run) -> Result<Vec<(i64, String)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", content FROM tasks
               WHERE thread_id = ?1 AND outside AND NOT cleared
                 AND (?3 IS NULL OR julianday(created_at) <= julianday(?3))
                 AND (status IN ('active','paused') OR julianday(ended_at) >= julianday(?2))
               ORDER BY id"#,
            run.thread_id,
            run.created_at,
            run.ended_at
        );
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.id, row.content)).collect())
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
                      mode AS "mode: TaskMode", prompt, profile, outside AS "outside: bool", cleared AS "cleared: bool",
                      result_outside AS "result_outside: bool",
                      next_at AS "next_at: OffsetDateTime", fired AS "fired: u32", failures AS "failures: u32",
                      last_fired_at AS "last_fired_at: OffsetDateTime", last_result, result_worker,
                      (SELECT verdict FROM runs WHERE id = result_worker) AS "result_verdict?: Verdict",
                      (SELECT reason FROM worker_reasons WHERE run_id = result_worker) AS "result_reason?: String",
                      reason, content_run, prompt_run, asked_run, asked_message,
                      asked_call, created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime",
                      deleted_at AS "deleted_at: OffsetDateTime"
               FROM tasks
               WHERE thread_id IN (SELECT ?1 WHERE ?1 IS NOT NULL UNION ALL SELECT id FROM threads WHERE user_id = ?2)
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

    /// Also one that is deleted, but not for good.
    pub async fn task(&self, id: i64) -> Result<Option<Task>, Error> {
        if purged::is_purged(&mut *self.pool.acquire().await?, Kind::Task, id).await? {
            return Ok(None);
        }
        Ok(find(&mut *self.pool.acquire().await?, id).await?.map(Task::from))
    }

    /// Not found when it is deleted.
    pub async fn owned_task(&self, user: i64, id: i64) -> Result<Task, Error> {
        let task = self.owned_or_deleted_task(user, id).await?;
        if task.status == TaskStatus::Deleted { Err(OcError::NotFound.into()) } else { Ok(task) }
    }

    pub async fn owned_or_deleted_task(&self, user: i64, id: i64) -> Result<Task, Error> {
        let mut tx = self.pool.begin().await?;
        let owned = sqlx::query!(
            r#"SELECT t.id AS "id!" FROM tasks t JOIN threads h ON h.id = t.thread_id
               WHERE t.id = ? AND h.user_id = ? AND t.purged_at IS NULL"#,
            id,
            user
        )
        .fetch_optional(&mut *tx)
        .await?;
        let task = if owned.is_some() { find(&mut tx, id).await? } else { None };
        task.map(Task::from).ok_or(Error::Kit(OcError::NotFound))
    }
}

/// In the transaction of what was decided.
async fn save_answer(
    db: &mut SqliteConnection,
    judged: Option<(&Judged, i64)>,
    task: i64,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let Some((judged, run)) = judged else { return Ok(()) };
    decisions::save(db, judged, About::Task(Some(task)), Some(run), now).await
}

/// It does something else now, so that what a judge has said or not said about it no longer counts.
async fn ask_again(db: &mut SqliteConnection, task: i64) -> Result<(), Error> {
    sqlx::query!("DELETE FROM unanswered WHERE about = 'task' AND item = ?", task).execute(db).await?;
    Ok(())
}

async fn check_room(db: &mut SqliteConnection, thread: i64) -> Result<(), Error> {
    let active = sqlx::query_scalar!(
        r#"SELECT COUNT(*) AS "count: u32" FROM tasks WHERE thread_id = ? AND status = 'active'"#,
        thread
    )
    .fetch_one(db)
    .await?;
    if active >= MOST_ACTIVE { Err(refused(TOO_MANY)) } else { Ok(()) }
}

/// When the task would next be due. Refused when it cannot be resumed.
async fn time_to_resume(
    db: &mut SqliteConnection,
    task: &TaskRow,
    now: OffsetDateTime,
    timezone: &str,
) -> Result<Option<OffsetDateTime>, Error> {
    check_room(db, task.thread_id).await?;
    let Some(schedule) = &task.schedule else { return Ok(None) };
    let schedule = read(schedule).ok_or_else(|| refused(UNREADABLE))?;
    next_time(&schedule, now, task.created_at, timezone).map(Some)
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

pub(super) fn read(schedule: &str) -> Option<Schedule> {
    serde_json::from_str(schedule).ok()
}

#[derive(Clone)]
pub(super) struct TaskRow {
    pub(super) id: i64,
    pub(super) thread_id: i64,
    pub(super) content: String,
    pub(super) status: TaskStatus,
    pub(super) schedule: Option<String>,
    pub(super) mode: TaskMode,
    pub(super) prompt: Option<String>,
    pub(super) profile: Option<String>,
    pub(super) outside: bool,
    pub(super) cleared: bool,
    pub(super) result_outside: bool,
    pub(super) next_at: Option<OffsetDateTime>,
    pub(super) fired: u32,
    pub(super) failures: u32,
    pub(super) last_fired_at: Option<OffsetDateTime>,
    pub(super) last_result: Option<String>,
    pub(super) result_worker: Option<i64>,
    pub(super) result_verdict: Option<Verdict>,
    pub(super) result_reason: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) content_run: Option<i64>,
    pub(super) prompt_run: Option<i64>,
    pub(super) asked_run: Option<i64>,
    pub(super) asked_message: Option<i64>,
    pub(super) asked_call: Option<String>,
    pub(super) created_at: OffsetDateTime,
    pub(super) ended_at: Option<OffsetDateTime>,
    pub(super) deleted_at: Option<OffsetDateTime>,
}

impl TaskRow {
    /// As [`Task::is_uncleared`].
    pub(super) fn is_uncleared(&self) -> bool {
        self.outside && !self.cleared
    }

    pub(super) fn finding(&self) -> Option<Finding> {
        Some(Finding {
            worker: self.result_worker?,
            verdict: self.result_verdict?,
            reason: self.result_reason.clone(),
            outside: self.result_outside,
        })
    }
}

impl From<TaskRow> for Task {
    fn from(r: TaskRow) -> Self {
        let finding = r.finding();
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
            cleared: r.cleared,
            result_outside: r.result_outside,
            next_at: r.next_at,
            fired: r.fired,
            failures: r.failures,
            last_fired_at: r.last_fired_at,
            last_result: r.last_result,
            finding,
            reason: r.reason,
            content_run: r.content_run,
            prompt_run: r.prompt_run,
            asked_run: r.asked_run,
            asked_message: r.asked_message,
            asked_call: r.asked_call,
            created_at: r.created_at,
            ended_at: r.ended_at,
            deleted_at: r.deleted_at,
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

pub(super) async fn find(db: &mut SqliteConnection, id: i64) -> Result<Option<TaskRow>, Error> {
    Ok(sqlx::query_as!(
        TaskRow,
        r#"SELECT id AS "id!", thread_id, content, status AS "status: TaskStatus", schedule, mode AS "mode: TaskMode",
                  prompt, profile, outside AS "outside: bool", cleared AS "cleared: bool",
                  result_outside AS "result_outside: bool", next_at AS "next_at: OffsetDateTime",
                  fired AS "fired: u32", failures AS "failures: u32",
                  last_fired_at AS "last_fired_at: OffsetDateTime", last_result, result_worker,
                      (SELECT verdict FROM runs WHERE id = result_worker) AS "result_verdict?: Verdict",
                      (SELECT reason FROM worker_reasons WHERE run_id = result_worker) AS "result_reason?: String",
                      reason, content_run, prompt_run, asked_run,
                  asked_message, asked_call, created_at AS "created_at: OffsetDateTime",
                  ended_at AS "ended_at: OffsetDateTime", deleted_at AS "deleted_at: OffsetDateTime"
           FROM tasks WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?)
}

/// What is told of a change of a task: what a worker was to do before, if that is something else now.
pub(crate) fn text_before(changed: &Changed) -> Option<String> {
    let work = |standing: &Value| Some(read_standing(standing).ok()?.work().to_owned());
    let before = work(changed.before.as_ref()?)?;
    (work(&changed.after)? != before).then_some(before)
}

impl TaskStanding {
    fn texts(&self) -> (&str, Option<&str>) {
        (&self.content, self.prompt.as_deref())
    }

    /// What a worker is to do.
    fn work(&self) -> &str {
        self.prompt.as_deref().unwrap_or(&self.content)
    }
}

/// What a worker is to do. Without a prompt, that is the content.
fn work<'a>(content: &'a str, prompt: Option<&'a str>) -> &'a str {
    prompt.filter(|prompt| !prompt.trim().is_empty()).unwrap_or(content)
}

impl TaskRow {
    pub(super) fn work(&self) -> &str {
        work(&self.content, self.prompt.as_deref())
    }

    pub(super) fn standing(&self) -> TaskStanding {
        TaskStanding {
            status: self.status,
            reason: self.reason.clone(),
            content: self.content.clone(),
            prompt: self.prompt.clone(),
            outside: self.outside,
            cleared: self.cleared,
            content_run: self.content_run,
            prompt_run: self.prompt_run,
        }
    }

    pub(super) fn changed(&self, after: &TaskStanding) -> Result<Changed, Error> {
        let before = Some(written(&self.standing())?);
        Ok(Changed { kind: Kind::Task, item: self.id, before, after: written(after)? })
    }

    pub(super) fn paused(&self, why: &str) -> Result<Changed, Error> {
        let (status, reason) = (TaskStatus::Paused, Some(why.to_owned()));
        self.changed(&TaskStanding { status, reason, ..self.standing() })
    }
}

fn written(standing: &TaskStanding) -> Result<Value, Error> {
    serde_json::to_value(standing).map_err(|error| OcError::internal(error).into())
}

fn read_standing(standing: &Value) -> Result<TaskStanding, Error> {
    TaskStanding::deserialize(standing).map_err(|error| OcError::internal(error).into())
}

pub(super) async fn standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    find(db, id).await?.map(|task| written(&task.standing())).transpose()
}

/// Only for `record`. The runs up to now say nothing about the task as it is from here on. One that is under way with the
/// same text does.
pub(super) async fn set_standing(db: &mut SqliteConnection, id: i64, standing: &Value) -> Result<(), Error> {
    let TaskStanding { status, reason, content, prompt, outside, cleared, content_run, prompt_run } =
        read_standing(standing)?;
    let before = find(db, id).await?.ok_or(Error::Impossible)?;
    let has_other_text = (&before.content, &before.prompt) != (&content, &prompt);
    if has_other_text {
        texts::keep(db, &before).await?;
    }
    sqlx::query!(
        "UPDATE tasks SET failures = CASE WHEN status <> 'active' AND ?1 = 'active' THEN 0 ELSE failures END,
                          status = ?1, reason = ?2, content = ?3, prompt = ?4, outside = ?5, cleared = ?6,
                          content_run = ?7, prompt_run = ?8,
                          counted_run = COALESCE((
                            SELECT MIN(r.id) - 1 FROM workflows f JOIN workers w ON w.workflow_id = f.id
                            JOIN runs r ON r.id = w.run_id
                            WHERE NOT ?10 AND f.task_id = ?9 AND w.parent_run IS NULL AND r.ended_at IS NULL),
                            (SELECT COALESCE(MAX(id), 0) FROM runs)),
                          ended_at = CASE WHEN status = 'deleted' AND ?1 <> 'deleted' THEN NULL ELSE ended_at END,
                          deleted_from = CASE WHEN ?1 = 'deleted' THEN deleted_from END,
                          deleted_at = CASE WHEN ?1 = 'deleted' THEN deleted_at END
         WHERE id = ?9",
        status,
        reason,
        content,
        prompt,
        outside,
        cleared,
        content_run,
        prompt_run,
        id,
        has_other_text
    )
    .execute(&mut *db)
    .await?;
    if has_other_text { ask_again(db, id).await } else { Ok(()) }
}

/// Whether what the change has changed is still so. Whatever else has become of the task is no reason to keep it.
pub(super) fn is_in_place(before: &Value, after: &Value, present: &Value) -> bool {
    DECIDING.iter().all(|name| before[name] == after[name] || present[name] == after[name])
}

/// Of two changes, each with what was before and after it, whether both have changed the same field.
pub(super) fn change_the_same(one: (Option<&Value>, &Value), other: (Option<&Value>, &Value)) -> bool {
    let changes =
        |(before, after): (Option<&Value>, &Value), name| before.is_some_and(|before| before[name] != after[name]);
    DECIDING.iter().any(|name| changes(one, name) && changes(other, name))
}

/// The task as it is, but for what the change has changed.
pub(super) fn brought_back(before: &Value, after: &Value, present: &Value) -> Result<Value, Error> {
    let mut back = present.clone();
    for (name, value) in before.as_object().into_iter().flatten() {
        if after[name] != *value {
            back[name] = value.clone();
        }
    }
    let [before, after, present, mut back] =
        [read_standing(before)?, read_standing(after)?, read_standing(present)?, read_standing(&back)?];
    if before.texts() != after.texts() {
        // The marks are those of both texts together, and of whatever else came from outside since.
        let is_as_left = present.texts() == after.texts() && (after.outside || !present.outside);
        back.outside = before.outside || present.outside && !is_as_left;
        back.cleared = before.cleared && is_as_left;
    }
    // As when the owner resumes it: they have read why it was paused.
    back.cleared |= present.reason.as_deref() == Some(PLANTED_TASK) && back.status == TaskStatus::Active;
    written(&back)
}

/// When a task that this makes active is next due. Refused as [`Store::resume_task`] would.
pub(super) async fn due_again(
    db: &mut SqliteConnection,
    changed: &Changed,
    now: OffsetDateTime,
    timezone: &str,
) -> Result<Option<(i64, Option<OffsetDateTime>)>, Error> {
    let task = find(db, changed.item).await?.ok_or(Error::Impossible)?;
    if task.status == TaskStatus::Active || read_standing(&changed.after)?.status != TaskStatus::Active {
        return Ok(None);
    }
    Ok(Some((task.id, time_to_resume(db, &task, now, timezone).await?)))
}

pub(super) async fn set_due(db: &mut SqliteConnection, task: i64, next: Option<OffsetDateTime>) -> Result<(), Error> {
    sqlx::query!("UPDATE tasks SET next_at = ? WHERE id = ?", next, task).execute(db).await?;
    Ok(())
}

/// A loop has left the task as it is, so that only what comes after this run counts.
pub(super) async fn set_counted(db: &mut SqliteConnection, task: i64, run: i64) -> Result<(), Error> {
    sqlx::query!("UPDATE tasks SET counted_run = ? WHERE id = ?", run, task).execute(db).await?;
    Ok(())
}
