//! Fires tasks when they are due, and keeps what came of it.

use sqlx::SqliteConnection;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::changes::{NewChange, What, record};
use super::messages::insert;
use super::tasks::{PLANTED_TASK, TaskRow, find, read};
use super::threads::touch;
use super::workers::spawn_in;
use super::{
    Changes, NewMessage, NewWorker, Parent, Role, Run, RunKind, RunStatus, Store, TaskMode, TaskStatus, Verdict,
    VerdictSource,
};
use crate::background::schedule::Schedule;
use crate::config::Settings;
use crate::engine::prompt::{WorkerTexts, quoted, shown};
use crate::error::Error;
use crate::evolution::rules::TASK_FAILED_IN_A_ROW;
use crate::tools::path::{marked, without_headings};
use crate::tools::shorten;

pub(crate) const FIRED: &str = "fired";
/// More than this, and a reminder says when it was due.
const LATE: Duration = Duration::minutes(5);
/// More than this, and the work of a task is no longer done.
const TOO_LATE: Duration = Duration::hours(24);
const RESULT_CHARS: usize = 1_500;
const DEFAULT_PROFILE: &str = "full_worker";
pub(crate) const NOT_RUN: &str = "not run";

/// A message to the user that no model has written. It is a run of its own, which has ended already, so that it stays
/// out of every other one.
#[derive(Debug, Clone)]
pub struct Notice {
    pub run: Run,
    pub message: i64,
    pub text: String,
}

impl Store {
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

    /// To be called after a start and before anything is fired, because the time zone can be another one now, and the
    /// clock may have been ahead. A time that has passed stays as it is, or what was missed would be lost. Gives the
    /// first error once every task that can be changed is.
    pub async fn realign_tasks(&self, now: OffsetDateTime, timezone: &str) -> Result<(), Error> {
        let ahead = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM tasks WHERE status = 'active' AND next_at IS NOT NULL
               AND julianday(next_at) > julianday(?)"#,
            now
        )
        .fetch_all(&self.pool)
        .await?;
        let mut failed = None;
        for task in ahead {
            if let Err(error) = self.realign(task, now, timezone).await {
                tracing::warn!(task, %error, "the next time of this task cannot be set");
                failed = failed.or(Some(error));
            }
        }
        failed.map_or(Ok(()), Err)
    }

    async fn realign(&self, id: i64, now: OffsetDateTime, timezone: &str) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let task = match find(&mut tx, id).await {
            Ok(Some(task)) if task.status == TaskStatus::Active => task,
            Ok(_) => return Ok(()),
            // `fire_due` pauses it.
            Err(Error::Database(sqlx::Error::ColumnDecode { .. })) => return Ok(()),
            Err(error) => return Err(error),
        };
        let schedule = task.schedule.as_deref().and_then(read);
        // A single time comes out as it was.
        let next = schedule.and_then(|schedule| schedule.next(now, task.created_at, timezone));
        if let Some(next) = next.filter(|_| task.next_at.is_some_and(|time| time > now)) {
            sqlx::query!("UPDATE tasks SET next_at = ? WHERE id = ?", next, id).execute(&mut *tx).await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Fires every task whose time has come, each once, however many of its times have passed. Fails only when there is
    /// nothing to do for the caller.
    pub async fn fire_due(&self, now: OffsetDateTime, settings: &Settings) -> Result<Changes, Error> {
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
            match self.fire(task, now, settings).await {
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
    async fn fire(&self, id: i64, now: OffsetDateTime, settings: &Settings) -> Result<Changes, Error> {
        let mut tx = self.write().await?;
        let user = sqlx::query_scalar!(
            "SELECT username FROM oc_users
             WHERE id = (SELECT user_id FROM threads WHERE id = (SELECT thread_id FROM tasks WHERE id = ?))",
            id
        )
        .fetch_one(&mut *tx)
        .await?;
        if !settings.is_owner(&user) {
            // In silence, because a notice would be there for a model to read that works for somebody else now.
            let paused = pause(&mut tx, id, "its user is no longer the owner").await?;
            tx.commit().await?;
            let touched = paused.map(|task| task.thread_id).into_iter().collect();
            return Ok(Changes { touched, ..Changes::default() });
        }
        let change = match find(&mut tx, id).await {
            Ok(Some(task)) if task.status == TaskStatus::Active => fire_in(&mut tx, task, now, settings).await?,
            Ok(_) => return Ok(Changes::default()),
            Err(Error::Database(sqlx::Error::ColumnDecode { .. })) => pause_unreadable(&mut tx, id, now).await?,
            Err(error) => return Err(error),
        };
        tx.commit().await?;
        Ok(change)
    }
}

impl TaskRow {
    pub(super) fn subject(&self) -> Subject {
        let Self { id, thread_id, mode, status, .. } = *self;
        Subject { id, thread_id, content: self.content.clone(), mode, outside: self.is_uncleared(), status }
    }
}

async fn fire_in(
    db: &mut SqliteConnection,
    task: TaskRow,
    now: OffsetDateTime,
    settings: &Settings,
) -> Result<Changes, Error> {
    let timezone = settings.timezone.as_str();
    // It can have been changed since the caller looked.
    let Some(due) = task.next_at.filter(|due| *due <= now) else { return Ok(Changes::default()) };
    let Some(schedule) = task.schedule.as_deref().and_then(read) else {
        return pause_unreadable(db, task.id, now).await;
    };
    let next = schedule.next(now, task.created_at, timezone);
    let due = last_missed(&schedule, due, now, task.created_at, timezone);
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
                    if settings.profile(profile).is_none() {
                        let why = format!("there is no profile {profile} any more");
                        return pause_broken(db, task.id, &why, "Give it another one", now).await;
                    }
                    let worker = NewWorker {
                        parent: Parent::Task { task: task.id },
                        objective: objective(&task, timezone, &WorkerTexts::new(&settings.checks)),
                        context: None,
                        profile: profile.to_owned(),
                        seconds: settings.workers.seconds,
                        needs: Vec::new(),
                        not_before: None,
                        run_if_failed: false,
                        outside: task.is_uncleared() || task.result_outside,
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

/// The last time that has passed, if it is within the last day, and `due` otherwise, which is the first one.
fn last_missed(
    schedule: &Schedule,
    due: OffsetDateTime,
    now: OffsetDateTime,
    start: OffsetDateTime,
    timezone: &str,
) -> OffsetDateTime {
    let earliest = now - TOO_LATE;
    // A second before it, because `next` leaves out the time that it is given.
    let mut after = due.max(earliest - Duration::SECOND);
    let mut last = due;
    while let Some(time) = schedule.next(after, start, timezone).filter(|time| *time <= now) {
        after = time;
        if time >= earliest {
            last = time;
        }
    }
    last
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
                              result_worker = CASE WHEN ?4 IS NULL THEN result_worker END,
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

fn objective(task: &TaskRow, timezone: &str, texts: &WorkerTexts) -> String {
    let prompt = task.prompt.as_deref().filter(|prompt| !prompt.trim().is_empty()).unwrap_or(&task.content);
    let Some(last) = task.last_fired_at.filter(|_| task.fired > 0) else { return prompt.to_owned() };
    // The view `confirmed_runs` knows by this sentence where the text of the task ends.
    let times = if task.fired == 1 { "time" } else { "times" };
    let mut text = format!("{prompt}\n\nThis task has run {} {times}, last on {}.", task.fired, local(last, timezone));
    if let Some(result) = &task.last_result {
        let result = without_headings(&shorten(result, RESULT_CHARS));
        let result = if task.result_outside { marked("last result", &result) } else { result };
        let heading = task.finding().and_then(|finding| texts.heading_with_reason(&finding));
        text.push_str(&match heading {
            // Not at the start of a line, because the whole text is escaped there once more when the worker is given it.
            Some(heading) => format!(" Last result: {heading}\n{result}"),
            None => format!(" Last result: {result}"),
        });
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
    let Some(task) = pause(db, task, why).await? else { return Ok(Changes::default()) };
    let text = format!("Task {} is paused, because {why}. {remedy} and resume it: {}", task.id, task.content);
    tell(db, &task, text, now).await
}

/// For a fault of the task and not because somebody asked for it. Nothing when it is no longer active.
async fn pause(db: &mut SqliteConnection, task: i64, why: &str) -> Result<Option<Subject>, Error> {
    Ok(sqlx::query_as!(
        Subject,
        r#"UPDATE tasks SET status = 'paused', reason = ?, next_at = NULL WHERE id = ? AND status = 'active'
           RETURNING id AS "id!", thread_id, content, mode AS "mode: TaskMode", outside AND NOT cleared AS "outside!: bool",
                     status AS "status: TaskStatus""#,
        why,
        task
    )
    .fetch_optional(db)
    .await?)
}

/// Pauses a task whose worker has just failed with `error`, if it has failed too often. It would go on using up tokens
/// with nobody there to notice.
pub(super) async fn pause_failing(
    db: &mut SqliteConnection,
    task: &Subject,
    error: &str,
    now: OffsetDateTime,
) -> Result<Option<Changes>, Error> {
    let why = format!("it failed {TASK_FAILED_IN_A_ROW} times in a row");
    let paused = sqlx::query!(
        "UPDATE tasks SET status = 'paused', reason = ? WHERE id = ? AND status = 'active' AND failures >= ?",
        why,
        task.id,
        TASK_FAILED_IN_A_ROW
    )
    .execute(&mut *db)
    .await?;
    if paused.rows_affected() == 0 {
        return Ok(None);
    }
    let text = format!(
        "Task {} is paused, because {why}, the last time with: {}. Resume it once the cause is gone: {}",
        task.id,
        error.trim_end_matches('.'),
        task.content
    );
    tell(db, task, text, now).await.map(Some)
}

/// Pauses a task that a judge says a text from outside has ordered, and tells the owner, who would not know otherwise why
/// it is no longer done.
pub(super) async fn pause_planted(
    db: &mut SqliteConnection,
    task: TaskRow,
    now: OffsetDateTime,
) -> Result<Changes, Error> {
    let id = task.id;
    record(db, NewChange::by_judge(What::Rejected, now), &[task.paused(PLANTED_TASK)?]).await?;
    let text = format!(
        "Task {id} is paused, because a judge says that a text from outside has ordered it. Resume it on the page Tasks or \
         with /tasks resume {id} if you want it: {}",
        task.content
    );
    tell(db, &task.subject(), text, now).await
}

/// What others need to know of a task. It can be read also when the times of the task cannot.
pub(super) struct Subject {
    pub(super) id: i64,
    pub(super) thread_id: i64,
    pub(super) content: String,
    pub(super) mode: TaskMode,
    /// Of what is told of it here. Not that of a task that is cleared.
    pub(super) outside: bool,
    pub(super) status: TaskStatus,
}

impl Subject {
    /// Its number, how its content begins, and whether it is still there.
    pub(super) fn name(&self) -> String {
        let since = if self.status == TaskStatus::Deleted { ", deleted since" } else { "" };
        format!("Task {} ({}{since})", self.id, quoted(&self.content))
    }
}

/// Saves what came of the last firing, whose worker ended with this status, and completes the task if there is none to
/// come.
pub(super) async fn take_result(
    db: &mut SqliteConnection,
    task: i64,
    worker: i64,
    status: RunStatus,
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
    // The mark is also that of the reason, which somebody can have given while the worker was at it.
    let mut subject = sqlx::query_as!(
        Subject,
        r#"UPDATE tasks SET last_result = ?, result_worker = CASE ? WHEN 'done' THEN ? END,
                            result_outside = ? OR (reason IS NOT NULL AND result_outside),
                            failures = CASE ? WHEN 'done' THEN 0 WHEN 'cancelled' THEN failures ELSE failures + 1 END
           WHERE id = ?
           RETURNING id AS "id!", thread_id, content, mode AS "mode: TaskMode",
                     outside AND NOT cleared AS "outside!: bool", status AS "status: TaskStatus""#,
        result,
        status,
        worker,
        outside,
        status,
        task
    )
    .fetch_one(db)
    .await?;
    subject.outside |= outside;
    Ok(subject)
}

/// Gives the chat a notice about the task.
pub(super) async fn tell(
    db: &mut SqliteConnection,
    task: &Subject,
    text: String,
    now: OffsetDateTime,
) -> Result<Changes, Error> {
    let lead = format!("[TASK {}] The system tells the user:", task.id);
    write_notice(db, task.thread_id, task.outside, lead, text, now).await
}

/// Gives the chat a notice that has nothing from outside in it. `lead` says to the model what it is.
pub(super) async fn notice(
    db: &mut SqliteConnection,
    thread: i64,
    lead: &str,
    text: String,
    now: OffsetDateTime,
) -> Result<Changes, Error> {
    write_notice(db, thread, false, lead.to_owned(), text, now).await
}

async fn write_notice(
    db: &mut SqliteConnection,
    thread: i64,
    outside: bool,
    lead: String,
    text: String,
    now: OffsetDateTime,
) -> Result<Changes, Error> {
    // The model reads it too, in the conversation.
    let text = without_headings(&text);
    let run = sqlx::query_as!(
        Run,
        r#"INSERT INTO runs (thread_id, kind, status, outside, created_at, ended_at)
           VALUES (?1, 'notice', 'done', ?2, ?3, ?3)
           RETURNING id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                     verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                     outside AS "outside: bool", hops AS "hops: u32",
                     rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                     created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime""#,
        thread,
        outside,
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
        outside,
    };
    // Some models take no answer without a message before it, and a conversation is only cut at one.
    let lead = message(Role::User, lead, true);
    insert(db, thread, run.id, &lead, run.outside, now).await?;
    let told = message(Role::Assistant, text.clone(), false);
    let message = insert(db, thread, run.id, &told, run.outside, now).await?;
    touch(db, thread, now).await?;
    Ok(Changes { notices: vec![Notice { run, message, text }], touched: vec![thread], ..Changes::default() })
}

fn local(time: OffsetDateTime, timezone: &str) -> String {
    shown(time, timezone, "%Y-%m-%d %H:%M")
}
