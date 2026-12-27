//! Workers, which are runs in hidden threads, and what links them.

use oc_kit::OcError;
use sqlx::SqliteConnection;
use time::{OffsetDateTime, UtcOffset};

use super::messages::{self, answer, insert};
use super::threads::touch;
use super::{NewMessage, Role, Run, RunKind, RunStatus, Store, runs};
use crate::engine::prompt::{Opening, WorkerTexts};
use crate::error::Error;

/// Workers can start workers, but those cannot.
const DEEPEST: i64 = 2;

#[derive(Debug, Clone)]
pub struct NewWorker {
    pub parent: Parent,
    pub objective: String,
    pub context: Option<String>,
    pub profile: String,
    pub seconds: u32,
    /// The workers whose results it waits for.
    pub needs: Vec<i64>,
    pub not_before: Option<OffsetDateTime>,
    pub run_if_failed: bool,
    pub outside: bool,
}

#[derive(Debug, Clone)]
pub enum Parent {
    /// The three together tell a repeated call from a new one.
    Call {
        run: i64,
        message: i64,
        call: String,
    },
    Task {
        task: i64,
    },
}

#[derive(Debug, Clone)]
pub struct Worker {
    pub run: Run,
    pub workflow: i64,
    /// The chat thread it belongs to, not its own.
    pub thread: i64,
    pub parent_run: Option<i64>,
    pub depth: u8,
    pub profile: String,
    pub objective: String,
    pub seconds: u32,
    pub extensions: u32,
    pub needs: Vec<i64>,
    pub not_before: Option<OffsetDateTime>,
}

/// What others are told of a worker.
#[derive(Debug, Clone)]
pub struct WorkerState {
    pub worker: i64,
    pub objective: String,
    pub status: RunStatus,
    pub error: Option<String>,
    pub outside: bool,
    /// Of one that is done, its answer; of any other that has ended, what it wrote last. Never blank. Nothing also
    /// where it is not used, and so was not read.
    pub text: Option<String>,
}

impl WorkerState {
    pub fn result(&self) -> Option<&str> {
        self.text.as_deref().filter(|_| self.status == RunStatus::Done)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spawned {
    New(i64),
    /// This call has spawned the worker before.
    Already(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    All,
    One(i64),
}

/// What is left to do outside the store.
#[derive(Debug, Clone, Default)]
pub struct Changes {
    /// The threads that have something to do, among them those of `queued`.
    pub wake: Vec<i64>,
    pub queued: Vec<Run>,
    /// Runs to stop. They are given each time until they have ended.
    pub stop: Vec<i64>,
    pub skipped: Vec<i64>,
    /// The chat threads whose workers changed.
    pub touched: Vec<i64>,
    /// An error, which is in the log, came in between, so that `settle` has to be called again.
    pub unfinished: bool,
}

impl Changes {
    fn add(&mut self, other: Self) {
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

    fn queued(run: Run, chat: i64) -> Self {
        Self { wake: vec![run.thread_id], queued: vec![run], touched: vec![chat], ..Self::default() }
    }
}

impl Store {
    /// The worker is held until it is handed over. Fails when the parent has ended, or when a worker it is to need is
    /// not one that the parent can know.
    pub async fn spawn(&self, worker: NewWorker) -> Result<Spawned, Error> {
        let mut tx = self.write().await?;
        let spawned = spawn_in(&mut tx, &worker, OffsetDateTime::now_utc()).await?;
        tx.commit().await?;
        Ok(spawned)
    }

    /// Asks for the end of workers of the chat thread and gives those that have not ended yet.
    pub async fn cancel_workers(&self, thread: i64, which: Which) -> Result<Vec<i64>, Error> {
        let one = match which {
            Which::All => None,
            Which::One(run) => Some(run),
        };
        let mut workers = sqlx::query_scalar!(
            r#"UPDATE workers SET cancel = 1
               WHERE workflow_id IN (SELECT id FROM workflows WHERE thread_id = ?1) AND (?2 IS NULL OR run_id = ?2)
               AND EXISTS (SELECT 1 FROM runs WHERE id = workers.run_id
                           AND status IN ('held','queued','running','waiting'))
               RETURNING run_id AS "run_id!""#,
            thread,
            one
        )
        .fetch_all(&self.pool)
        .await?;
        workers.sort_unstable();
        Ok(workers)
    }

    /// Lets the workers start that this run has asked for. False when there are no new ones, or when the run has ended:
    /// somebody may have cancelled it, and them with it, since the caller looked.
    pub async fn hand_over(&self, run: i64) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE workers SET ready = 1 WHERE parent_run = ?1 AND NOT ready
             AND EXISTS (SELECT 1 FROM runs WHERE id = ?1 AND status IN ('queued','running','waiting'))",
            run
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// Moves all workers and workflows on as far as they can go at the time `now`. Fails only when nothing was changed.
    pub async fn settle(&self, now: OffsetDateTime, texts: &WorkerTexts) -> Result<Changes, Error> {
        let mut changes = Changes::default();
        match self.settle_all(now, texts, &mut changes).await {
            // The next call would not find again what is saved already, so the caller has to hear of it now.
            Err(error) if !changes.touched.is_empty() => {
                tracing::error!(%error, "the workers are not settled in full");
                Ok(Changes { unfinished: true, ..changes })
            }
            done => done.map(|()| changes),
        }
    }

    async fn settle_all(&self, now: OffsetDateTime, texts: &WorkerTexts, changes: &mut Changes) -> Result<(), Error> {
        while let Some(change) = self.settle_one(now, texts).await? {
            changes.add(change);
        }
        changes.stop = sqlx::query_scalar!(
            r#"SELECT w.run_id AS "run_id!" FROM workers w JOIN runs r ON r.id = w.run_id
               LEFT JOIN runs p ON p.id = w.parent_run
               WHERE r.status IN ('queued','running','waiting')
               AND (w.cancel OR (p.kind = 'worker' AND p.status IN ('done','failed','cancelled','skipped')))
               ORDER BY w.run_id"#
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(())
    }

    /// Reads and writes in one transaction that no other writer can get into, so what it decides by still holds when
    /// it is saved.
    async fn settle_one(&self, now: OffsetDateTime, texts: &WorkerTexts) -> Result<Option<Changes>, Error> {
        let mut tx = self.write().await?;
        let mut change = cancel_held(&mut tx, now).await?;
        if change.is_none() {
            count_as_ready(&mut tx).await?;
            change = release_or_skip(&mut tx, now, texts).await?;
        }
        if change.is_none() {
            change = end_workflow(&mut tx, now, texts).await?;
        }
        tx.commit().await?;
        Ok(change)
    }

    /// Adds the reports that are due to the run of a worker that has started others. False when there are none.
    pub async fn take_reports(&self, run: i64) -> Result<bool, Error> {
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
            let report = report(*workflow, &members, &WorkerTexts);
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

    /// Whether the run has started workers whose report it still has to wait for or to take.
    pub async fn open_children(&self, run: i64) -> Result<bool, Error> {
        let open = sqlx::query!(
            r#"SELECT id AS "id!" FROM workflows f WHERE parent_run = ? AND (status = 'open' OR (report_run IS NULL
               AND EXISTS (SELECT 1 FROM workers w JOIN runs r ON r.id = w.run_id
                           WHERE w.workflow_id = f.id AND r.status <> 'cancelled')))
               LIMIT 1"#,
            run
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(open.is_some())
    }

    pub async fn worker(&self, run: i64) -> Result<Option<Worker>, Error> {
        find(&mut *self.pool.begin().await?, run).await
    }

    /// The workers of a chat thread, the oldest first.
    pub async fn workers_in(&self, thread: i64, open_only: bool) -> Result<Vec<Worker>, Error> {
        let mut tx = self.pool.begin().await?;
        let ids = sqlx::query_scalar!(
            r#"SELECT w.run_id AS "run_id!" FROM workers w JOIN workflows f ON f.id = w.workflow_id
               JOIN runs r ON r.id = w.run_id
               WHERE f.thread_id = ?1 AND (NOT ?2 OR r.status IN ('held','queued','running','waiting'))
               ORDER BY w.run_id"#,
            thread,
            open_only
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut workers = Vec::with_capacity(ids.len());
        for id in ids {
            workers.extend(find(&mut tx, id).await?);
        }
        Ok(workers)
    }

    /// The earliest start time that a worker waits for. One that also waits for something else is left out, because
    /// that has to happen first and leads to another `settle`.
    pub async fn next_start(&self) -> Result<Option<OffsetDateTime>, Error> {
        // Stored times drop trailing zeros, so their text does not sort by time.
        let times = sqlx::query_scalar!(
            r#"SELECT w.not_before AS "not_before!: OffsetDateTime" FROM workers w JOIN runs r ON r.id = w.run_id
               WHERE r.status = 'held' AND w.ready AND w.not_before IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM worker_needs n JOIN runs o ON o.id = n.needs
                               WHERE n.run_id = w.run_id AND o.status IN ('held','queued','running','waiting'))"#
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(times.into_iter().min())
    }
}

/// Where a new worker belongs.
struct Origins {
    run: Option<i64>,
    message: Option<i64>,
    call: Option<String>,
    task: Option<i64>,
    chat: i64,
    depth: i64,
    hops: u32,
}

async fn spawn_in(db: &mut SqliteConnection, worker: &NewWorker, now: OffsetDateTime) -> Result<Spawned, Error> {
    let from = match &worker.parent {
        Parent::Call { run, message, call } => {
            let before = sqlx::query_scalar!(
                r#"SELECT run_id AS "run_id!" FROM workers
                   WHERE parent_run = ? AND asked_message = ? AND asked_call = ?"#,
                run,
                message,
                call
            )
            .fetch_optional(&mut *db)
            .await?;
            if let Some(before) = before {
                return Ok(Spawned::Already(before));
            }
            let parent = runs::find(db, *run).await?.ok_or(Error::Kit(OcError::NotFound))?;
            if parent.status.has_ended() {
                return Err(Error::RunEnded);
            }
            let (chat, depth) = match parent.kind {
                RunKind::Worker => {
                    let above = find(db, *run).await?.ok_or(Error::Impossible)?;
                    (above.thread, i64::from(above.depth) + 1)
                }
                RunKind::Chat | RunKind::Notice | RunKind::Nightly => (parent.thread_id, 1),
            };
            if depth > DEEPEST {
                return Err(Error::Impossible);
            }
            let (run, message, call) = (Some(*run), Some(*message), Some(call.clone()));
            Origins { run, message, call, task: None, chat, depth, hops: parent.hops }
        }
        Parent::Task { task } => {
            let chat = sqlx::query_scalar!("SELECT thread_id FROM tasks WHERE id = ?", task)
                .fetch_optional(&mut *db)
                .await?
                .ok_or(Error::Kit(OcError::NotFound))?;
            Origins { run: None, message: None, call: None, task: Some(*task), chat, depth: 1, hops: 0 }
        }
    };
    let workflow = workflow_for(db, &from, &worker.needs, now).await?;

    let thread = sqlx::query!(
        "INSERT INTO threads (user_id, name, origin, created_at, updated_at)
         SELECT user_id, 'Worker', 'worker', ?1, ?1 FROM threads WHERE id = ?2",
        now,
        from.chat
    )
    .execute(&mut *db)
    .await?
    .last_insert_rowid();
    let run = sqlx::query!(
        "INSERT INTO runs (thread_id, kind, status, outside, hops, created_at) VALUES (?, 'worker', 'held', ?, ?, ?)",
        thread,
        worker.outside,
        from.hops,
        now
    )
    .execute(&mut *db)
    .await?
    .last_insert_rowid();
    let not_before = worker.not_before.map(|time| time.to_offset(UtcOffset::UTC));
    // Nobody has to hand over the worker of a task.
    let ready = from.run.is_none();
    sqlx::query!(
        "INSERT INTO workers (run_id, workflow_id, parent_run, asked_message, asked_call, depth, profile, objective,
                              context, seconds, not_before, run_if_failed, ready)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        run,
        workflow,
        from.run,
        from.message,
        from.call,
        from.depth,
        worker.profile,
        worker.objective,
        worker.context,
        worker.seconds,
        not_before,
        worker.run_if_failed,
        ready
    )
    .execute(&mut *db)
    .await?;
    for need in &worker.needs {
        sqlx::query!("INSERT OR IGNORE INTO worker_needs (run_id, needs) VALUES (?, ?)", run, need)
            .execute(&mut *db)
            .await?;
    }
    Ok(Spawned::New(run))
}

/// Joins the open workflows of the needed workers into one, or begins one if there are none.
async fn workflow_for(
    db: &mut SqliteConnection,
    from: &Origins,
    needs: &[i64],
    now: OffsetDateTime,
) -> Result<i64, Error> {
    let mut open = Vec::new();
    for need in needs {
        let need = sqlx::query!(
            r#"SELECT w.workflow_id, w.parent_run, w.depth, f.thread_id, f.task_id, f.status = 'open' AS "open!: bool"
               FROM workers w JOIN workflows f ON f.id = w.workflow_id WHERE w.run_id = ?"#,
            need
        )
        .fetch_optional(&mut *db)
        .await?
        .ok_or(Error::Impossible)?;
        // A worker reports to the one that started it, so a workflow over two levels would wait for itself.
        let known = need.depth == from.depth && (from.depth == 1 || need.parent_run == from.run);
        if need.thread_id != from.chat || !known {
            return Err(Error::Impossible);
        }
        // What a task has started is reported in its own way, so it stays apart.
        if need.open && need.task_id.is_none() && from.task.is_none() {
            open.push(need.workflow_id);
        }
    }
    let Some(kept) = open.iter().min().copied() else {
        return Ok(sqlx::query!(
            "INSERT INTO workflows (thread_id, parent_run, task_id, created_at) VALUES (?, ?, ?, ?)",
            from.chat,
            from.run,
            from.task,
            now
        )
        .execute(db)
        .await?
        .last_insert_rowid());
    };
    // The report counts on from its parent, and joining must not make a chain of reports look shorter than it is.
    for other in open.iter().filter(|other| **other != kept) {
        take_longer_chain(db, kept, Some(*other), None).await?;
        sqlx::query!("UPDATE workers SET workflow_id = ? WHERE workflow_id = ?", kept, other).execute(&mut *db).await?;
        sqlx::query!("DELETE FROM workflows WHERE id = ?", other).execute(&mut *db).await?;
    }
    take_longer_chain(db, kept, None, from.run).await?;
    Ok(kept)
}

/// Makes the run, or the parent of the other workflow, the parent of this one if it has more hops.
async fn take_longer_chain(
    db: &mut SqliteConnection,
    workflow: i64,
    other: Option<i64>,
    run: Option<i64>,
) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE workflows SET parent_run = new.id FROM runs new
         WHERE workflows.id = ?1 AND new.id = COALESCE(?2, (SELECT parent_run FROM workflows WHERE id = ?3))
         AND new.hops > (SELECT hops FROM runs WHERE id = workflows.parent_run)",
        workflow,
        run,
        other
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn find(db: &mut SqliteConnection, run: i64) -> Result<Option<Worker>, Error> {
    let Some(row) = sqlx::query!(
        r#"SELECT w.workflow_id, f.thread_id, w.parent_run, w.depth AS "depth: u8", w.profile, w.objective,
                  w.seconds AS "seconds: u32", w.extensions AS "extensions: u32",
                  w.not_before AS "not_before: OffsetDateTime"
           FROM workers w JOIN workflows f ON f.id = w.workflow_id WHERE w.run_id = ?"#,
        run
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    Ok(Some(Worker {
        run: runs::find(db, run).await?.ok_or(Error::Impossible)?,
        workflow: row.workflow_id,
        thread: row.thread_id,
        parent_run: row.parent_run,
        depth: row.depth,
        profile: row.profile,
        objective: row.objective,
        seconds: row.seconds,
        extensions: row.extensions,
        needs: needs(db, run).await?,
        not_before: row.not_before,
    }))
}

async fn needs(db: &mut SqliteConnection, run: i64) -> Result<Vec<i64>, Error> {
    Ok(sqlx::query_scalar!("SELECT needs FROM worker_needs WHERE run_id = ? ORDER BY needs", run).fetch_all(db).await?)
}

/// Without its text.
async fn state(db: &mut SqliteConnection, worker: i64) -> Result<WorkerState, Error> {
    let run = runs::find(db, worker).await?.ok_or(Error::Impossible)?;
    let objective = sqlx::query_scalar!("SELECT objective FROM workers WHERE run_id = ?", worker).fetch_one(db).await?;
    Ok(WorkerState { worker, objective, status: run.status, error: run.error, outside: run.outside, text: None })
}

/// Of a worker that has ended.
async fn read_text(db: &mut SqliteConnection, worker: &mut WorkerState) -> Result<(), Error> {
    let run = runs::find(db, worker.worker).await?.ok_or(Error::Impossible)?;
    let messages = messages::of_run(db, &run).await?;
    let written = |content: &String| !content.trim().is_empty();
    let last = messages.iter().rev().filter(|m| m.role == Role::Assistant).map(|m| &m.content);
    let last = last.filter(|_| run.status != RunStatus::Done).find(|content| written(content)).cloned();
    worker.text = answer(messages).map(|answer| answer.text).filter(written).or(last);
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
async fn cancel_held(db: &mut SqliteConnection, now: OffsetDateTime) -> Result<Option<Changes>, Error> {
    let Some(row) = sqlx::query!(
        r#"SELECT w.run_id AS "run_id!", f.thread_id FROM workers w JOIN runs r ON r.id = w.run_id
           JOIN workflows f ON f.id = w.workflow_id LEFT JOIN runs p ON p.id = w.parent_run
           WHERE r.status = 'held' AND (w.cancel OR (p.status = 'cancelled' AND NOT w.ready)
                 OR (p.kind = 'worker' AND p.status IN ('done','failed','cancelled','skipped')))
           ORDER BY w.run_id LIMIT 1"#
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    end_held(db, row.run_id, RunStatus::Cancelled, None, now).await?;
    Ok(Some(Changes { touched: vec![row.thread_id], ..Changes::default() }))
}

/// A run that has ended hands nothing over any more. One that was cancelled is left to `cancel_held`.
async fn count_as_ready(db: &mut SqliteConnection) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE workers SET ready = 1 WHERE NOT ready
         AND EXISTS (SELECT 1 FROM runs WHERE id = workers.run_id AND status = 'held')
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
) -> Result<Option<Changes>, Error> {
    let held = sqlx::query!(
        r#"SELECT w.run_id AS "run_id!", w.workflow_id, w.objective, w.context,
                  w.not_before AS "not_before: OffsetDateTime", w.run_if_failed AS "run_if_failed: bool",
                  f.thread_id
           FROM workers w JOIN runs r ON r.id = w.run_id JOIN workflows f ON f.id = w.workflow_id
           WHERE r.status = 'held' AND w.ready ORDER BY w.run_id"#
    )
    .fetch_all(&mut *db)
    .await?;
    for worker in held {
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
) -> Result<Option<Changes>, Error> {
    let Some(workflow) = sqlx::query!(
        r#"UPDATE workflows SET status = 'ended', ended_at = ?
           WHERE status = 'open' AND id = (
             SELECT MIN(f.id) FROM workflows f WHERE f.status = 'open' AND NOT EXISTS (
               SELECT 1 FROM workers w JOIN runs r ON r.id = w.run_id
               WHERE w.workflow_id = f.id AND r.status IN ('held','queued','running','waiting')))
           RETURNING id AS "id!", thread_id AS "thread_id!", parent_run"#,
        now
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    let mut change = Changes { touched: vec![workflow.thread_id], ..Changes::default() };
    let Some(parent) = workflow.parent_run else {
        // Of a task. What becomes of its result belongs here.
        return Ok(Some(change));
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
    if members.iter().all(|member| member.status == RunStatus::Cancelled) {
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

fn report(workflow: i64, members: &[WorkerState], texts: &WorkerTexts) -> NewMessage {
    told(texts.report(workflow, members), true, members.iter().any(|member| member.outside))
}

fn told(content: String, hidden: bool, outside: bool) -> NewMessage {
    NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden, outside }
}
