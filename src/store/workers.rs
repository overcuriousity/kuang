//! Workers, which are runs in hidden threads, and what links them.

use oc_kit::OcError;
use sqlx::SqliteConnection;
use time::{OffsetDateTime, UtcOffset};

use super::memories::{Memory, saved_by};
use super::messages::insert;
use super::skills::{self, Versioned};
use super::tasks::added_by;
use super::threads::touch;
use super::{NewMessage, Role, Run, RunKind, RunStatus, StepKind, Store, Verdict, runs};
use crate::error::Error;

/// Workers can start workers, but those cannot.
pub(crate) const DEEPEST: u8 = 2;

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
    /// The one that has started it.
    pub task: Option<i64>,
    pub parent_run: Option<i64>,
    pub depth: u8,
    pub profile: String,
    pub objective: String,
    pub seconds: u32,
    pub extensions: u32,
    pub needs: Vec<i64>,
    pub not_before: Option<OffsetDateTime>,
    /// Why the run has its verdict. Nothing when it is not that of the judge.
    pub reason: Option<String>,
}

/// Workers that are linked by what they need.
#[derive(Debug, Clone)]
pub struct Workflow {
    pub id: i64,
    /// The chat thread it belongs to.
    pub thread: i64,
    /// Nothing when a task has started it.
    pub parent_run: Option<i64>,
    pub task: Option<i64>,
    pub ended: bool,
    /// The run that was given the report.
    pub report_run: Option<i64>,
    /// Its conversation was started over, so nobody is told of it.
    pub dropped: bool,
    pub created_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
    /// The oldest first.
    pub workers: Vec<Worker>,
}

/// What others are told of a worker.
#[derive(Debug, Clone)]
pub struct WorkerState {
    pub worker: i64,
    pub objective: String,
    pub status: RunStatus,
    pub error: Option<String>,
    pub outside: bool,
    pub verdict: Verdict,
    /// As [`Worker::reason`].
    pub reason: Option<String>,
    /// Of one that is done, its answer; of any other that has ended, what it wrote last. Never blank. Nothing also
    /// where it is not used, and so was not read.
    pub text: Option<String>,
    /// The text is not its first result, which was corrected. Not known without a text.
    pub revised: bool,
}

impl WorkerState {
    pub fn result(&self) -> Option<&str> {
        self.text.as_deref().filter(|_| self.status == RunStatus::Done)
    }

    pub(crate) fn finding(&self) -> Finding {
        Finding { worker: self.worker, verdict: self.verdict, reason: self.reason.clone(), outside: self.outside }
    }
}

/// What the check said of the result of a worker that is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub worker: i64,
    pub verdict: Verdict,
    /// As [`Worker::reason`].
    pub reason: Option<String>,
    /// The reason can come from outside.
    pub outside: bool,
}

/// What a chat shows of a worker while it is under way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    /// The chat thread it belongs to.
    pub thread: i64,
    pub worker: i64,
    pub status: RunStatus,
    /// The step that waits for the owner. There is one at most, because calls are made one after the other.
    pub approval: Option<i64>,
}

/// A worker as those who may name it are told of it.
#[derive(Debug, Clone)]
pub struct Known {
    pub worker: i64,
    pub objective: String,
    pub status: RunStatus,
    pub outside: bool,
    pub verdict: Verdict,
    /// As [`Worker::reason`].
    pub reason: Option<String>,
    pub created_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
}

/// Who asks for workers, which decides on the ones that they know.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker {
    /// Any run of this chat thread. It knows the workers of the first level.
    Chat(i64),
    /// This run of a worker. It knows those that it has started.
    Worker(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spawned {
    New(i64),
    /// This call has spawned the worker before.
    Already(i64),
}

/// What a call has made that outlives it. Making the call again would not make it a second time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Made {
    Worker(i64),
    Task(i64),
    /// As it is now.
    Memory(Box<Memory>),
    /// As it is now.
    Skill(Box<Versioned>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    All,
    One(i64),
}

impl Store {
    /// The worker is held until it is handed over. Fails when the parent has ended, or when a worker it is to need is
    /// not one that the parent can know.
    pub async fn spawn(&self, worker: NewWorker) -> Result<Spawned, Error> {
        let mut tx = self.write().await?;
        let spawned = spawn_in(&mut tx, &worker, OffsetDateTime::now_utc()).await?;
        tx.commit().await?;
        self.nudge();
        Ok(spawned)
    }

    /// What this call has made before. Without a `message`, a call in the last answer of the run is meant, which is
    /// where every open one is.
    pub async fn made_by(&self, run: i64, message: Option<i64>, call: &str) -> Result<Option<Made>, Error> {
        let mut db = self.pool.acquire().await?;
        let message = match message {
            Some(message) => message,
            None => sqlx::query_scalar!(
                r#"SELECT id AS "id!" FROM messages WHERE run_id = ? AND role = 'assistant' ORDER BY id DESC LIMIT 1"#,
                run
            )
            .fetch_optional(&mut *db)
            .await?
            .unwrap_or_default(),
        };
        if let Some(worker) = spawned_by(&mut db, run, message, call).await? {
            return Ok(Some(Made::Worker(worker)));
        }
        if let Some(task) = added_by(&mut db, run, message, call).await? {
            return Ok(Some(Made::Task(task)));
        }
        if let Some(memory) = saved_by(&mut db, run, message, call).await? {
            return Ok(Some(Made::Memory(Box::new(memory))));
        }
        Ok(skills::saved_by(&mut db, run, message, call).await?.map(|version| Made::Skill(Box::new(version))))
    }

    /// The ids of all the calls that were made of the same description as this one of the last answer, in a list as
    /// JSON. Nothing when the model made the call itself.
    pub async fn described_with(&self, run: i64, call: &str) -> Result<Option<String>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT (SELECT json_group_array(json_extract(value, '$.id')) FROM json_each(steps.output)) AS "ids!: String"
               FROM steps WHERE run_id = ?1 AND kind = 'translation' AND status = 'done'
               AND seq > (SELECT COALESCE(MAX(seq), 0) FROM steps WHERE run_id = ?1 AND kind = 'model')
               -- The output of any other step need not be JSON, and the conditions are checked in any order.
               AND EXISTS (SELECT 1 FROM json_each(CASE WHEN kind = 'translation' AND status = 'done' THEN output END)
                           WHERE json_extract(value, '$.id') = ?2) LIMIT 1"#,
            run,
            call
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The step of a call for a worker in the last answer of the run that came to nothing: `Tool` if it was refused,
    /// and `Translation` if it could not be translated, so that it may have asked for something else than a worker.
    /// `among` are the ids that count, as [`Store::described_with`] gives them. `interrupted` is the output of a step
    /// whose call was made again.
    pub async fn refused_spawn(
        &self,
        run: i64,
        tool: &str,
        interrupted: &str,
        among: Option<&str>,
    ) -> Result<Option<StepKind>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT kind AS "kind: StepKind" FROM steps
               WHERE run_id = ?1 AND status = 'failed' AND output IS NOT ?3
               AND CASE kind WHEN 'tool' THEN name WHEN 'translation' THEN json_extract(input, '$.tool') END = ?2
               AND (?4 IS NULL OR call_id IN (SELECT value FROM json_each(?4)))
               AND COALESCE(json_extract(input, '$.action'), 'spawn') NOT IN ('status','cancel')
               AND seq > (SELECT COALESCE(MAX(seq), 0) FROM steps WHERE run_id = ?1 AND kind = 'model')
               ORDER BY kind = 'tool' DESC LIMIT 1"#,
            run,
            tool,
            interrupted,
            among
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// How many workers of a chat thread have not ended, those of the second level among them.
    pub async fn open_worker_count(&self, thread: i64) -> Result<u32, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count: u32" FROM workers w JOIN workflows f ON f.id = w.workflow_id
               JOIN runs r ON r.id = w.run_id
               WHERE f.thread_id = ? AND r.status IN ('held','queued','running','waiting')"#,
            thread
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The worker that this task of the chat thread has started and whose result is still to come.
    pub async fn open_worker_of(&self, thread: i64, task: i64) -> Result<Option<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT w.run_id AS "run_id!" FROM workflows f JOIN workers w ON w.workflow_id = f.id
               WHERE f.thread_id = ? AND f.task_id = ? AND f.status = 'open' LIMIT 1"#,
            thread,
            task
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// The open workers that tasks of the user have started, each after its task.
    pub async fn open_workers_of_tasks(&self, user: i64) -> Result<Vec<(i64, i64)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT f.task_id AS "task!", w.run_id AS "worker!" FROM workflows f INDEXED BY workflows_open
               JOIN threads h ON h.id = f.thread_id JOIN workers w ON w.workflow_id = f.id
               WHERE f.status = 'open' AND f.task_id IS NOT NULL AND h.user_id = ?"#,
            user
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| (row.task, row.worker)).collect())
    }

    /// The workers that the calls in this message of the run have started so far. `among` are the ids of those that
    /// count, as [`Store::described_with`] gives them.
    pub async fn spawned_in(&self, run: i64, message: i64, among: Option<&str>) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT run_id AS "run_id!" FROM workers WHERE parent_run = ?1 AND asked_message = ?2
               AND (?3 IS NULL OR asked_call IN (SELECT value FROM json_each(?3))) ORDER BY run_id"#,
            run,
            message,
            among
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The oldest first, without those of a conversation that has been started over.
    pub async fn known_workers(&self, asker: Asker) -> Result<Vec<Known>, Error> {
        let (chat, parent) = match asker {
            Asker::Chat(thread) => (Some(thread), None),
            Asker::Worker(run) => (None, Some(run)),
        };
        Ok(sqlx::query_as!(
            Known,
            r#"WITH known(run) AS (
                 SELECT w.run_id FROM workflows f CROSS JOIN workers w ON w.workflow_id = f.id
                 WHERE f.thread_id = ?1 AND w.depth = 1
                 UNION ALL SELECT run_id FROM workers WHERE parent_run = ?2)
               SELECT w.run_id AS "worker!", w.objective, r.status AS "status: RunStatus", r.outside AS "outside: bool",
                      r.verdict AS "verdict: Verdict",
                      (SELECT reason FROM worker_reasons WHERE run_id = w.run_id) AS "reason?: String",
                      r.created_at AS "created_at: OffsetDateTime", r.ended_at AS "ended_at: OffsetDateTime"
               FROM known k CROSS JOIN workers w ON w.run_id = k.run
               CROSS JOIN runs r ON r.id = w.run_id CROSS JOIN workflows f ON f.id = w.workflow_id
               WHERE NOT f.dropped ORDER BY w.run_id"#,
            chat,
            parent
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Asks for the end of workers of the chat thread and gives those that have not ended yet.
    pub async fn cancel_workers(&self, thread: i64, which: Which) -> Result<Vec<i64>, Error> {
        let workers = cancel_in(&mut *self.pool.acquire().await?, thread, which, false).await?;
        self.nudge();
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
        Ok(self.changed(done.rows_affected() > 0))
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

    /// Raises the extensions of an open worker to `extensions` and tells it so in a hidden message. False when it has
    /// as many already or has ended.
    pub async fn extend(&self, run: i64, extensions: u32, text: String) -> Result<bool, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let Some(open) = runs::find(&mut tx, run).await?.filter(|run| !run.status.has_ended()) else {
            return Ok(false);
        };
        let done =
            sqlx::query!("UPDATE workers SET extensions = ?1 WHERE run_id = ?2 AND extensions < ?1", extensions, run)
                .execute(&mut *tx)
                .await?;
        if done.rows_affected() == 0 {
            return Ok(false);
        }
        let message = NewMessage {
            role: Role::User,
            content: text,
            tool_calls: Vec::new(),
            call_id: None,
            hidden: true,
            outside: false,
        };
        insert(&mut tx, open.thread_id, run, &message, open.outside, now).await?;
        touch(&mut tx, open.thread_id, now).await?;
        tx.commit().await?;
        Ok(true)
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
        found(&mut tx, ids).await
    }

    /// The workers of every level in a chat thread that have not ended, and the `ended` ones that ended last, the
    /// oldest first. Without those of a conversation that has been started over.
    pub async fn recent_workers(&self, thread: i64, ended: u32) -> Result<Vec<Worker>, Error> {
        let mut tx = self.pool.begin().await?;
        // Stored times drop trailing zeros, so their text does not sort by time.
        let ids = sqlx::query_scalar!(
            r#"SELECT w.run_id AS "run_id!" FROM workflows f JOIN workers w ON w.workflow_id = f.id
               JOIN runs r ON r.id = w.run_id
               WHERE f.thread_id = ?1 AND NOT f.dropped AND (r.ended_at IS NULL OR w.run_id IN (
                 SELECT v.run_id FROM workflows g JOIN workers v ON v.workflow_id = g.id JOIN runs o ON o.id = v.run_id
                 WHERE g.thread_id = ?1 AND NOT g.dropped AND o.ended_at IS NOT NULL
                 ORDER BY julianday(o.ended_at) DESC, o.id DESC LIMIT ?2))
               ORDER BY w.run_id"#,
            thread,
            ended
        )
        .fetch_all(&mut *tx)
        .await?;
        found(&mut tx, ids).await
    }

    pub async fn owned_workflow(&self, user: i64, id: i64) -> Result<Workflow, Error> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query!(
            r#"SELECT f.id AS "id!", f.thread_id, f.parent_run, f.task_id, f.status = 'ended' AS "ended!: bool",
                      f.report_run, f.dropped AS "dropped: bool", f.created_at AS "created_at: OffsetDateTime",
                      f.ended_at AS "ended_at: OffsetDateTime"
               FROM workflows f JOIN threads h ON h.id = f.thread_id WHERE f.id = ? AND h.user_id = ?"#,
            id,
            user
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Kit(OcError::NotFound))?;
        let ids =
            sqlx::query_scalar!(r#"SELECT run_id AS "run_id!" FROM workers WHERE workflow_id = ? ORDER BY run_id"#, id)
                .fetch_all(&mut *tx)
                .await?;
        Ok(Workflow {
            id: row.id,
            thread: row.thread_id,
            parent_run: row.parent_run,
            task: row.task_id,
            ended: row.ended,
            report_run: row.report_run,
            dropped: row.dropped,
            created_at: row.created_at,
            ended_at: row.ended_at,
            workers: found(&mut tx, ids).await?,
        })
    }

    /// The workers of all workflows that have not ended.
    pub async fn standings(&self) -> Result<Vec<Standing>, Error> {
        Ok(sqlx::query_as!(
            Standing,
            r#"SELECT f.thread_id AS "thread!", w.run_id AS "worker!", r.status AS "status: RunStatus",
                      (SELECT MIN(id) FROM steps WHERE run_id = w.run_id AND status = 'waiting') AS "approval: i64"
               FROM workflows f JOIN workers w ON w.workflow_id = f.id JOIN runs r ON r.id = w.run_id
               WHERE f.status = 'open'"#
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The earliest start time that a worker waits for. One that also waits for something else is left out, because
    /// that has to happen first and leads to another `settle`.
    pub async fn next_start(&self) -> Result<Option<OffsetDateTime>, Error> {
        // Stored times drop trailing zeros, so their text does not sort by time.
        let times = sqlx::query_scalar!(
            r#"SELECT w.not_before AS "not_before!: OffsetDateTime"
               FROM runs r INDEXED BY runs_held CROSS JOIN workers w ON w.run_id = r.id
               WHERE r.status = 'held' AND w.ready AND w.not_before IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM worker_needs n JOIN runs o ON o.id = n.needs
                               WHERE n.run_id = w.run_id AND o.status IN ('held','queued','running','waiting'))"#
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(times.into_iter().min())
    }
}

/// Ends the workers that the conversation of the chat thread has started, without a report and for good, also when some
/// of them are done already. Those of tasks go on, because the tasks do too.
pub(super) async fn drop_in(db: &mut SqliteConnection, thread: i64) -> Result<(), Error> {
    sqlx::query!(
        "UPDATE workflows SET dropped = 1 WHERE thread_id = ? AND NOT dropped AND task_id IS NULL
         AND NOT EXISTS (SELECT 1 FROM workers w JOIN workflows f ON f.id = w.workflow_id
                         WHERE w.run_id = workflows.parent_run AND f.task_id IS NOT NULL)",
        thread
    )
    .execute(&mut *db)
    .await?;
    cancel_in(db, thread, Which::All, true).await?;
    Ok(())
}

/// As [`Store::cancel_workers`], or only for workers that are dropped.
async fn cancel_in(
    db: &mut SqliteConnection,
    thread: i64,
    which: Which,
    dropped_only: bool,
) -> Result<Vec<i64>, Error> {
    let one = match which {
        Which::All => None,
        Which::One(run) => Some(run),
    };
    let mut workers = sqlx::query_scalar!(
        r#"UPDATE workers SET cancel = 1
           WHERE workflow_id IN (SELECT id FROM workflows WHERE thread_id = ?1 AND (NOT ?3 OR dropped))
           AND (?2 IS NULL OR run_id = ?2)
           AND EXISTS (SELECT 1 FROM runs WHERE id = workers.run_id
                       AND status IN ('held','queued','running','waiting'))
           RETURNING run_id AS "run_id!""#,
        thread,
        one,
        dropped_only
    )
    .fetch_all(db)
    .await?;
    workers.sort_unstable();
    Ok(workers)
}

/// Where a new worker belongs.
struct Origins {
    run: Option<i64>,
    message: Option<i64>,
    call: Option<String>,
    task: Option<i64>,
    chat: i64,
    depth: u8,
    hops: u32,
}

async fn spawned_by(db: &mut SqliteConnection, run: i64, message: i64, call: &str) -> Result<Option<i64>, Error> {
    Ok(sqlx::query_scalar!(
        r#"SELECT run_id AS "run_id!" FROM workers WHERE parent_run = ? AND asked_message = ? AND asked_call = ?"#,
        run,
        message,
        call
    )
    .fetch_optional(db)
    .await?)
}

pub(super) async fn spawn_in(
    db: &mut SqliteConnection,
    worker: &NewWorker,
    now: OffsetDateTime,
) -> Result<Spawned, Error> {
    let from = match &worker.parent {
        Parent::Call { run, message, call } => {
            if let Some(before) = spawned_by(db, *run, *message, call).await? {
                return Ok(Spawned::Already(before));
            }
            let parent = runs::find(db, *run).await?.ok_or(Error::Kit(OcError::NotFound))?;
            if parent.status.has_ended() {
                return Err(Error::RunEnded);
            }
            let (chat, depth) = match parent.kind {
                RunKind::Worker => {
                    let above = find(db, *run).await?.ok_or(Error::Impossible)?;
                    (above.thread, above.depth.saturating_add(1))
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
        let known = need.depth == i64::from(from.depth) && (from.depth == 1 || need.parent_run == from.run);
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

async fn found(db: &mut SqliteConnection, runs: Vec<i64>) -> Result<Vec<Worker>, Error> {
    let mut workers = Vec::with_capacity(runs.len());
    for run in runs {
        workers.extend(find(db, run).await?);
    }
    Ok(workers)
}

async fn find(db: &mut SqliteConnection, run: i64) -> Result<Option<Worker>, Error> {
    let Some(row) = sqlx::query!(
        r#"SELECT w.workflow_id, f.thread_id, f.task_id, w.parent_run, w.depth AS "depth: u8", w.profile, w.objective,
                  w.seconds AS "seconds: u32", w.extensions AS "extensions: u32",
                  w.not_before AS "not_before: OffsetDateTime",
                  (SELECT reason FROM worker_reasons WHERE run_id = w.run_id) AS "reason?: String"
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
        task: row.task_id,
        parent_run: row.parent_run,
        depth: row.depth,
        profile: row.profile,
        objective: row.objective,
        seconds: row.seconds,
        extensions: row.extensions,
        needs: needs(db, run).await?,
        not_before: row.not_before,
        reason: row.reason,
    }))
}

pub(super) async fn needs(db: &mut SqliteConnection, run: i64) -> Result<Vec<i64>, Error> {
    Ok(sqlx::query_scalar!("SELECT needs FROM worker_needs WHERE run_id = ? ORDER BY needs", run).fetch_all(db).await?)
}
