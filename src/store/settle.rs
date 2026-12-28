//! Moves workers and workflows on, and passes on what came of them.

use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::checks;
use super::messages::{self, final_answer, insert};
use super::threads::touch;
use super::workers::needs;
use super::{NewMessage, Notice, Role, Run, RunKind, RunStatus, Store, TaskMode, Verdict, WorkerState, firing, runs};
use crate::engine::prompt::{Opening, WorkerTexts};
use crate::error::Error;

/// How a worker says that there was nothing to do.
const NO_ACTION: &str = "[NO_ACTION]";

/// What is left to do outside the store.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    /// The threads that have something to do, among them those of `queued`.
    pub wake: Vec<i64>,
    pub queued: Vec<Run>,
    /// Runs to stop. They are given each time until they have ended.
    pub stop: Vec<i64>,
    pub skipped: Vec<i64>,
    pub notices: Vec<Notice>,
    /// The chat threads whose workers or tasks changed.
    pub touched: Vec<i64>,
    /// An error, which is in the log, came in between, so that the call has to be made again.
    pub unfinished: bool,
}

impl Changes {
    pub(crate) fn add(&mut self, other: Self) {
        self.unfinished |= other.unfinished;
        self.notices.extend(other.notices);
        self.queued.extend(other.queued);
        self.stop.extend(other.stop);
        self.skipped.extend(other.skipped);
        for (all, more) in [(&mut self.wake, other.wake), (&mut self.touched, other.touched)] {
            for thread in more {
                if !all.contains(&thread) {
                    all.push(thread);
                }
            }
        }
    }

    /// With the first error, if there was one. It is given back only when nothing else is, because the next call would
    /// not find again what is saved already, and the caller has to hear of it now.
    pub(crate) fn despite(self, failed: Option<Error>) -> Result<Self, Error> {
        match failed {
            None => Ok(self),
            Some(error) if self.touched.is_empty() && self.stop.is_empty() => Err(error),
            Some(error) => {
                tracing::error!(%error, "not everything that is due is done");
                Ok(Self { unfinished: true, ..self })
            }
        }
    }

    fn queued(run: Run, chat: i64) -> Self {
        Self { wake: vec![run.thread_id], queued: vec![run], touched: vec![chat], ..Self::default() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Worker(i64),
    Workflow(i64),
}

/// One call of `settle`. It leaves out what it could not move on, which would otherwise be in the way of all the rest.
#[derive(Default)]
struct Pass {
    left_out: Vec<Item>,
    /// To blame when something goes wrong.
    at: Option<Item>,
}

impl Pass {
    /// False for one that is left out.
    fn take_up(&mut self, item: Item) -> bool {
        let taken = !self.left_out.contains(&item);
        if taken {
            self.at = Some(item);
        }
        taken
    }
}

// The queries name their index, because in every round the keeper asks for the few that are open, and SQLite would look
// through all that have ever been. What is `CROSS JOIN` is read in this order.
impl Store {
    /// Moves all workers and workflows on as far as they can go at the time `now`. Fails only when there is nothing to
    /// do for the caller.
    pub async fn settle(&self, now: OffsetDateTime, texts: &WorkerTexts) -> Result<Changes, Error> {
        let mut changes = Changes::default();
        let mut failed = self.settle_all(now, texts, &mut changes).await.err();
        // Whatever went wrong, a cancelled worker must not go on because of it.
        match self.to_stop().await {
            Ok(stop) => changes.stop = stop,
            Err(error) => failed = failed.or(Some(error)),
        }
        changes.despite(failed)
    }

    /// Gives the first error once everything that can be changed is.
    async fn settle_all(&self, now: OffsetDateTime, texts: &WorkerTexts, changes: &mut Changes) -> Result<(), Error> {
        let mut pass = Pass::default();
        let mut failed = None;
        loop {
            match self.settle_one(now, texts, &mut pass).await {
                Ok(Some(change)) => changes.add(change),
                Ok(None) => return failed.map_or(Ok(()), Err),
                Err(error) => {
                    let Some(item) = pass.at else { return Err(failed.unwrap_or(error)) };
                    tracing::warn!(?item, %error, "this one cannot be moved on");
                    pass.left_out.push(item);
                    failed = failed.or(Some(error));
                }
            }
        }
    }

    /// The runs of workers that somebody has cancelled, or whose parent has ended, and that go on nevertheless.
    pub(crate) async fn to_stop(&self) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT w.run_id AS "run_id!" FROM runs r INDEXED BY runs_open CROSS JOIN workers w ON w.run_id = r.id
               LEFT JOIN runs p ON p.id = w.parent_run
               WHERE r.status IN ('queued','running','waiting')
               AND (w.cancel OR (p.kind = 'worker' AND p.status IN ('done','failed','cancelled','skipped')))
               ORDER BY w.run_id"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Reads and writes in one transaction that no other writer can get into, so what it decides by still holds when
    /// it is saved.
    async fn settle_one(
        &self,
        now: OffsetDateTime,
        texts: &WorkerTexts,
        pass: &mut Pass,
    ) -> Result<Option<Changes>, Error> {
        pass.at = None;
        let mut tx = self.write().await?;
        let mut change = cancel_held(&mut tx, now, pass).await?;
        if change.is_none() {
            count_as_ready(&mut tx).await?;
            change = release_or_skip(&mut tx, now, texts, pass).await?;
        }
        if change.is_none() {
            pass.at = None;
            change = end_workflow(&mut tx, now, texts, pass).await?;
        }
        tx.commit().await?;
        Ok(change)
    }

    /// Adds the reports that are due to the run of a worker that has started others. False when there are none.
    pub async fn take_reports(&self, run: i64, texts: &WorkerTexts) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let Some(parent) = runs::find(&mut tx, run).await?.filter(|run| !run.status.has_ended()) else {
            return Ok(false);
        };
        let mut outside = parent.outside;
        let due = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM workflows f WHERE parent_run = ? AND status = 'ended' AND report_run IS NULL
               AND EXISTS (SELECT 1 FROM workers w JOIN runs r ON r.id = w.run_id
                           WHERE w.workflow_id = f.id AND r.status <> 'cancelled')
               ORDER BY id"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        for workflow in &due {
            let mut members = members(&mut tx, *workflow).await?;
            for member in &mut members {
                read_text(&mut tx, member).await?;
            }
            let report = report(*workflow, &members, texts);
            outside |= report.outside;
            sqlx::query!("UPDATE runs SET outside = outside OR ? WHERE id = ?", outside, run).execute(&mut *tx).await?;
            insert(&mut tx, parent.thread_id, run, &report, outside, now).await?;
            sqlx::query!("UPDATE workflows SET report_run = ? WHERE id = ?", run, workflow).execute(&mut *tx).await?;
        }
        if !due.is_empty() {
            touch(&mut tx, parent.thread_id, now).await?;
        }
        tx.commit().await?;
        Ok(!due.is_empty())
    }
}

impl Store {
    /// As [`WorkerState::text`].
    pub async fn worker_text(&self, run: i64) -> Result<Option<String>, Error> {
        let mut tx = self.pool.begin().await?;
        let mut worker = state(&mut tx, run).await?;
        if worker.status.has_ended() {
            read_text(&mut tx, &mut worker).await?;
        }
        Ok(worker.text)
    }
}

/// Without its text.
async fn state(db: &mut SqliteConnection, worker: i64) -> Result<WorkerState, Error> {
    let run = runs::find(db, worker).await?.ok_or(Error::Impossible)?;
    let row = sqlx::query!(
        r#"SELECT objective, (SELECT reason FROM worker_reasons WHERE run_id = ?1) AS "reason?: String"
           FROM workers WHERE run_id = ?1"#,
        worker
    )
    .fetch_one(db)
    .await?;
    Ok(WorkerState {
        worker,
        objective: row.objective,
        status: run.status,
        error: run.error,
        outside: run.outside,
        verdict: run.verdict,
        reason: row.reason,
        text: None,
        revised: false,
    })
}

/// Of a worker that has ended.
async fn read_text(db: &mut SqliteConnection, worker: &mut WorkerState) -> Result<(), Error> {
    let run = runs::find(db, worker.worker).await?.ok_or(Error::Impossible)?;
    let messages = messages::of_run(db, &run).await?;
    let written = |content: &String| !content.trim().is_empty();
    let last = messages.iter().rev().filter(|m| m.role == Role::Assistant).map(|m| &m.content);
    let last = last.filter(|_| run.status != RunStatus::Done).find(|content| written(content)).cloned();
    let stands = checks::first_answer_stands(db, run.id).await?;
    let correction = messages.iter().find(|message| message.correction).map(|message| message.id);
    let result = final_answer(messages, stands);
    worker.revised = correction.zip(result.as_ref()).is_some_and(|(correction, result)| result.message > correction);
    worker.text = result.map(|answer| answer.text).filter(written).or(last);
    Ok(())
}

/// Without their texts.
async fn members(db: &mut SqliteConnection, workflow: i64) -> Result<Vec<WorkerState>, Error> {
    let ids =
        sqlx::query_scalar!(r#"SELECT run_id AS "id!" FROM workers WHERE workflow_id = ? ORDER BY run_id"#, workflow)
            .fetch_all(&mut *db)
            .await?;
    let mut members = Vec::with_capacity(ids.len());
    for id in ids {
        members.push(state(db, id).await?);
    }
    Ok(members)
}

/// Ends a held worker that somebody cancelled, or whose parent can no longer make use of it.
async fn cancel_held(
    db: &mut SqliteConnection,
    now: OffsetDateTime,
    pass: &mut Pass,
) -> Result<Option<Changes>, Error> {
    let held = sqlx::query!(
        r#"SELECT w.run_id AS "run_id!", f.thread_id
           FROM runs r INDEXED BY runs_held CROSS JOIN workers w ON w.run_id = r.id
           JOIN workflows f ON f.id = w.workflow_id LEFT JOIN runs p ON p.id = w.parent_run
           WHERE r.status = 'held' AND (w.cancel OR (p.status = 'cancelled' AND NOT w.ready)
                 OR (p.kind = 'worker' AND p.status IN ('done','failed','cancelled','skipped')))
           ORDER BY r.id"#
    )
    .fetch_all(&mut *db)
    .await?;
    let Some(row) = held.into_iter().find(|row| pass.take_up(Item::Worker(row.run_id))) else { return Ok(None) };
    end_held(db, row.run_id, RunStatus::Cancelled, None, now).await?;
    Ok(Some(Changes { touched: vec![row.thread_id], ..Changes::default() }))
}

/// A run that has ended hands nothing over any more. One that was cancelled is left to `cancel_held`.
async fn count_as_ready(db: &mut SqliteConnection) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE workers SET ready = 1 WHERE NOT ready
         AND run_id IN (SELECT id FROM runs INDEXED BY runs_held WHERE status = 'held')
         AND EXISTS (SELECT 1 FROM runs WHERE id = workers.parent_run AND status IN ('done','failed'))"
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn release_or_skip(
    db: &mut SqliteConnection,
    now: OffsetDateTime,
    texts: &WorkerTexts,
    pass: &mut Pass,
) -> Result<Option<Changes>, Error> {
    let held = sqlx::query!(
        r#"SELECT w.run_id AS "run_id!", w.workflow_id, w.objective, w.context,
                  w.not_before AS "not_before: OffsetDateTime", w.run_if_failed AS "run_if_failed: bool",
                  f.thread_id
           FROM runs r INDEXED BY runs_held CROSS JOIN workers w ON w.run_id = r.id
           JOIN workflows f ON f.id = w.workflow_id
           WHERE r.status = 'held' AND w.ready ORDER BY r.id"#
    )
    .fetch_all(&mut *db)
    .await?;
    for worker in held {
        if !pass.take_up(Item::Worker(worker.run_id)) {
            continue;
        }
        let mut needed = Vec::new();
        for need in needs(db, worker.run_id).await? {
            needed.push(state(db, need).await?);
        }
        let blocks = |need: &&WorkerState| !worker.run_if_failed && need.result().is_none();
        // One that is done may still have written nothing, but that is looked up only once nothing else is in the way.
        let mut failed =
            needed.iter().filter(|need| need.status.has_ended() && need.status != RunStatus::Done).find(blocks);
        if failed.is_none() {
            if needed.iter().any(|need| !need.status.has_ended()) || worker.not_before.is_some_and(|time| time > now) {
                continue;
            }
            for need in &mut needed {
                if need.status == RunStatus::Done {
                    read_text(db, need).await?;
                }
            }
            failed = needed.iter().find(blocks);
        }
        if let Some(failed) = failed {
            let error = texts.skipped(failed.worker);
            end_held(db, worker.run_id, RunStatus::Skipped, Some(&error), now).await?;
            let (skipped, touched) = (vec![worker.run_id], vec![worker.thread_id]);
            return Ok(Some(Changes { skipped, touched, ..Changes::default() }));
        }
        let mut others = members(db, worker.workflow_id).await?;
        others.retain(|other| other.worker != worker.run_id);
        let opening = texts.opening(&Opening {
            worker: worker.run_id,
            objective: &worker.objective,
            context: worker.context.as_deref(),
            needs: &needed,
            others: &others,
        });
        // The objectives of the others are in it too.
        let outside = needed.iter().chain(&others).any(|other| other.outside);
        let run = release(db, worker.run_id, opening, outside, now).await?;
        return Ok(Some(Changes::queued(run, worker.thread_id)));
    }
    Ok(None)
}

async fn release(
    db: &mut SqliteConnection,
    run: i64,
    opening: String,
    outside: bool,
    now: OffsetDateTime,
) -> Result<Run, Error> {
    let done = sqlx::query!(
        "UPDATE runs SET status = 'queued', outside = outside OR ? WHERE id = ? AND status = 'held'",
        outside,
        run
    )
    .execute(&mut *db)
    .await?;
    let run = runs::find(db, run).await?.filter(|_| done.rows_affected() == 1).ok_or(Error::Impossible)?;
    // Not hidden, so that it is kept whole for as long as possible when the context runs out.
    insert(db, run.thread_id, run.id, &told(opening, false, outside), run.outside, now).await?;
    touch(db, run.thread_id, now).await?;
    Ok(run)
}

async fn end_held(
    db: &mut SqliteConnection,
    run: i64,
    status: RunStatus,
    error: Option<&str>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let done = sqlx::query!(
        "UPDATE runs SET status = ?, error = ?, ended_at = ? WHERE id = ? AND status = 'held'",
        status,
        error,
        now,
        run
    )
    .execute(db)
    .await?;
    if done.rows_affected() == 1 { Ok(()) } else { Err(Error::Impossible) }
}

/// Ends a workflow whose workers have all ended and passes on what came of it.
async fn end_workflow(
    db: &mut SqliteConnection,
    now: OffsetDateTime,
    texts: &WorkerTexts,
    pass: &mut Pass,
) -> Result<Option<Changes>, Error> {
    let through = sqlx::query!(
        r#"SELECT f.id AS "id!", f.thread_id, f.parent_run, f.task_id, f.dropped AS "dropped: bool"
           FROM workflows f INDEXED BY workflows_open
           WHERE f.status = 'open' AND NOT EXISTS (
             SELECT 1 FROM workers w JOIN runs r ON r.id = w.run_id
             WHERE w.workflow_id = f.id AND r.status IN ('held','queued','running','waiting'))
           ORDER BY f.id"#
    )
    .fetch_all(&mut *db)
    .await?;
    let Some(workflow) = through.into_iter().find(|workflow| pass.take_up(Item::Workflow(workflow.id))) else {
        return Ok(None);
    };
    sqlx::query!("UPDATE workflows SET status = 'ended', ended_at = ? WHERE id = ?", now, workflow.id)
        .execute(&mut *db)
        .await?;
    let mut change = Changes { touched: vec![workflow.thread_id], ..Changes::default() };
    let Some(parent) = workflow.parent_run else {
        let task = workflow.task_id.ok_or(Error::Impossible)?;
        return end_of_task(db, workflow.id, task, now, texts).await.map(Some);
    };
    let parent = runs::find(db, parent).await?.ok_or(Error::Impossible)?;
    if parent.kind == RunKind::Worker {
        // It takes the report itself, at a point where one fits in.
        if !parent.status.has_ended() {
            change.wake.push(parent.thread_id);
        }
        return Ok(Some(change));
    }
    let mut members = members(db, workflow.id).await?;
    if workflow.dropped || members.iter().all(|member| member.status == RunStatus::Cancelled) {
        return Ok(Some(change));
    }
    for member in &mut members {
        read_text(db, member).await?;
    }
    let report = report(workflow.id, &members, texts);
    let run = runs::queue(db, workflow.thread_id, &report, parent.hops + 1, now).await?;
    touch(db, workflow.thread_id, now).await?;
    sqlx::query!("UPDATE workflows SET report_run = ? WHERE id = ?", run.id, workflow.id).execute(db).await?;
    Ok(Some(Changes::queued(run, workflow.thread_id)))
}

/// What becomes of the work of a task. One worker does it, because nothing is ever joined to its workflow.
async fn end_of_task(
    db: &mut SqliteConnection,
    workflow: i64,
    task: i64,
    now: OffsetDateTime,
    texts: &WorkerTexts,
) -> Result<Changes, Error> {
    let mut members = members(db, workflow).await?;
    let worker = members.first_mut().ok_or(Error::Impossible)?;
    read_text(db, worker).await?;
    let (id, status, verdict, outside) = (worker.worker, worker.status, worker.verdict, worker.outside);
    let result = match status {
        RunStatus::Done => worker.text.as_deref().unwrap_or("The worker wrote nothing."),
        RunStatus::Cancelled => "Cancelled.",
        _ => worker.error.as_deref().unwrap_or("The reason is not known."),
    };
    let task = firing::take_result(db, task, id, status, result, outside, now).await?;

    let untold = match status {
        RunStatus::Cancelled => true,
        // That there was nothing to do is no news, unless the check found that the worker cannot know.
        RunStatus::Done => {
            let is_doubted = matches!(verdict, Verdict::NotMet | Verdict::Blocked);
            task.mode == TaskMode::AutonomousSilent || !is_doubted && result.trim_start().starts_with(NO_ACTION)
        }
        _ => false,
    };
    if untold {
        return Ok(Changes { touched: vec![task.thread_id], ..Changes::default() });
    }
    let paused = match status {
        RunStatus::Done => None,
        _ => firing::pause_failing(db, &task, result, now).await?,
    };
    if task.mode == TaskMode::AutonomousSilent {
        if let Some(paused) = paused {
            return Ok(paused);
        }
        let text = format!("{} failed: {result}", task.name());
        return firing::tell(db, &task, text, now).await;
    }
    let mut report = report(workflow, &members, texts);
    report.content.push_str(&format!("\n\n{} has started this worker.", task.name()));
    // The content of the task is in it too.
    report.outside |= task.outside;
    // No run of the chat has asked for it, so it begins a chain, but it is not a message of the user.
    let run = runs::queue(db, task.thread_id, &report, 1, now).await?;
    touch(db, task.thread_id, now).await?;
    sqlx::query!("UPDATE workflows SET report_run = ? WHERE id = ?", run.id, workflow).execute(db).await?;
    let mut change = paused.unwrap_or_default();
    change.add(Changes::queued(run, task.thread_id));
    Ok(change)
}

fn report(workflow: i64, members: &[WorkerState], texts: &WorkerTexts) -> NewMessage {
    told(texts.report(workflow, members), true, members.iter().any(|member| member.outside))
}

fn told(content: String, hidden: bool, outside: bool) -> NewMessage {
    NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden, outside }
}
