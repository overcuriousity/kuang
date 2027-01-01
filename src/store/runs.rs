use oc_kit::OcError;
use serde_json::Value;
use sqlx::types::Json;
use sqlx::{Sqlite, SqliteConnection, Transaction};
use time::OffsetDateTime;

use super::checks::keep_verdict_of_result;
use super::messages::{self, insert};
use super::threads::touch;
use super::{
    CallResult, NewMessage, Rating, Role, Run, RunKind, RunStatus, Step, StepEnd, StepKind, StepStatus, Store, Usage,
    Verdict, VerdictSource, origins, verdicts,
};
use crate::error::Error;

const NOT_DONE: &str = "Not done: the run was stopped.";
pub(crate) const STOPPED_WHILE_RUNNING: &str =
    "The call was stopped while it ran. It may or may not have happened. Check before repeating it.";

pub(super) struct Closed {
    run: i64,
    pub(super) thread: i64,
    /// The ids of the messages saved with the step, in order.
    pub(super) messages: Vec<i64>,
}

impl Store {
    pub async fn enqueue(&self, thread: i64, first: NewMessage) -> Result<Run, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let run = queue(&mut tx, thread, &first, 0, now).await?;
        touch(&mut tx, thread, now).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// The oldest run of the thread that has not ended.
    pub async fn next_run(&self, thread: i64) -> Result<Option<Run>, Error> {
        Ok(sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                      verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                      outside AS "outside: bool", hops AS "hops: u32",
                      rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                      created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting') ORDER BY id LIMIT 1"#,
            thread
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Every run that has not ended, as its id and its thread's, the oldest first.
    pub async fn open_runs(&self) -> Result<Vec<(i64, i64)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT id AS "id!", thread_id FROM runs WHERE status IN ('queued','running','waiting') ORDER BY id"#
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| (row.id, row.thread_id)).collect())
    }

    /// The threads with a run that has not ended.
    pub async fn busy_threads(&self) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            "SELECT DISTINCT thread_id FROM runs INDEXED BY runs_open WHERE status IN ('queued','running','waiting')
             ORDER BY thread_id"
        )
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn open_runs_in(&self, thread: i64) -> Result<Vec<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting')
               ORDER BY id"#,
            thread
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The runs of a thread after the run `after`, the oldest first.
    pub async fn runs_after(&self, thread: i64, after: i64, limit: u32) -> Result<Vec<Run>, Error> {
        Ok(sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                      verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                      outside AS "outside: bool", hops AS "hops: u32",
                      rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                      created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM runs WHERE thread_id = ? AND id > ? ORDER BY id LIMIT ?"#,
            thread,
            after,
            limit
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The runs of a thread that have not ended, and the newest one.
    pub async fn latest_runs(&self, thread: i64) -> Result<Vec<Run>, Error> {
        let mut tx = self.pool.begin().await?;
        let ids = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM (SELECT id FROM runs WHERE thread_id = ?1 ORDER BY id DESC LIMIT 1)
               UNION SELECT id FROM runs WHERE thread_id = ?1 AND status IN ('queued','running','waiting') ORDER BY 1"#,
            thread
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut runs = Vec::with_capacity(ids.len());
        for id in ids {
            runs.extend(find(&mut tx, id).await?);
        }
        Ok(runs)
    }

    /// How many runs in all threads of the user have not ended.
    pub async fn open_run_count(&self, user: i64) -> Result<u32, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count: u32" FROM runs JOIN threads ON threads.id = runs.thread_id
               WHERE threads.user_id = ? AND runs.status IN ('queued','running','waiting')"#,
            user
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Also one of a worker, whose thread the user cannot open.
    pub async fn owned_run(&self, user: i64, id: i64) -> Result<Run, Error> {
        sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                      verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                      outside AS "outside: bool", hops AS "hops: u32",
                      rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                      created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM runs WHERE id = ? AND thread_id IN (SELECT id FROM threads WHERE user_id = ?)"#,
            id,
            user
        )
        .fetch_optional(&self.pool)
        .await?
        .ok_or(Error::Kit(OcError::NotFound))
    }

    /// The run of a step, if it is in a thread of the user.
    pub async fn run_of_step(&self, user: i64, step: i64) -> Result<Run, Error> {
        let run = sqlx::query_scalar!("SELECT run_id FROM steps WHERE id = ?", step)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::Kit(OcError::NotFound))?;
        self.owned_run(user, run).await
    }

    /// The username of the one who started the run.
    pub async fn username(&self, run: &Run) -> Result<String, Error> {
        Ok(sqlx::query_scalar!(
            "SELECT username FROM oc_users WHERE id = (SELECT user_id FROM threads WHERE id = ?)",
            run.thread_id
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Whether the run has tried to shorten its context. An attempt that a stop of the server cut off does not count.
    pub async fn has_compacted(&self, run: i64, interrupted: &str) -> Result<bool, Error> {
        let tried = sqlx::query!(
            r#"SELECT id AS "id!" FROM steps WHERE run_id = ? AND kind = 'compaction' AND output IS NOT ? LIMIT 1"#,
            run,
            interrupted
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(tried.is_some())
    }

    /// Sets the verdict of the newest run that has ended, not counting those that were stopped before they began, or of
    /// the one that has answered and is still being checked. False when there is none, and when its answer is being
    /// corrected: the user has that one before them, but it is not the last word. A report of what workers did is the answer of
    /// a run of its own. If a notice came after the answer, the user may mean that, and nothing is rated.
    pub async fn rate_last_run(&self, thread: i64, verdict: Verdict) -> Result<Rating, Error> {
        let mut tx = self.write().await?;
        let rated = sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs WHERE id = (
                 SELECT MAX(id) FROM runs r WHERE thread_id = ?1
                 AND (EXISTS (SELECT 1 FROM steps WHERE run_id = r.id) OR emptied_at IS NOT NULL AND rounds > 0)
                 AND (status IN ('done','failed','cancelled') OR (status IN ('running','waiting') AND (
                   EXISTS (SELECT 1 FROM steps WHERE run_id = r.id AND corrected)
                   OR (SELECT role = 'assistant' AND tool_calls IS NULL FROM messages
                       WHERE thread_id = ?1 AND run_id = r.id ORDER BY id DESC LIMIT 1)))))
               AND (status IN ('done','failed','cancelled')
                    OR (SELECT role = 'assistant' AND tool_calls IS NULL FROM messages
                        WHERE thread_id = ?1 AND run_id = runs.id ORDER BY id DESC LIMIT 1))"#,
            thread
        )
        .fetch_optional(&mut *tx)
        .await?;
        // By the messages and not by the runs, because a notice can come while the answer is written. An answer that has
        // failed has none.
        let is_notice = sqlx::query_scalar!(
            r#"SELECT EXISTS (
                 SELECT 1 FROM runs n LEFT JOIN runs r ON r.id = ?2 WHERE n.thread_id = ?1 AND n.kind = 'notice' AND n.id > ?2
                 AND COALESCE(
                   (SELECT MAX(id) FROM messages WHERE run_id = r.id AND role = 'assistant' AND tool_calls IS NULL)
                     < (SELECT MAX(id) FROM messages WHERE run_id = n.id),
                   julianday(r.ended_at) <= julianday(n.ended_at), 1)) AS "is_notice!: bool""#,
            thread,
            rated.unwrap_or_default()
        );
        if is_notice.fetch_one(&mut *tx).await? {
            return Ok(Rating::Notice);
        }
        let Some(rated) = rated else { return Ok(Rating::Nothing) };
        let now = OffsetDateTime::now_utc();
        verdicts::judge(&mut tx, rated, VerdictSource::Owner, Some(verdict), None, None, now).await?;
        tx.commit().await?;
        // A confirmed run can be one to learn from.
        self.nudge_librarian();
        Ok(Rating::Noted)
    }

    /// How many steps of this kind for this call ended with `output` since a call with this id last had an answer. Some
    /// servers give the same id to another call later.
    pub async fn interrupted_attempts(
        &self,
        run: i64,
        kind: StepKind,
        call_id: &str,
        output: &str,
    ) -> Result<u32, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count: u32" FROM steps
               WHERE run_id = ?1 AND kind = ?4 AND status = 'failed' AND call_id = ?2 AND output = ?3
               AND seq > (SELECT COALESCE(MAX(seq), 0) FROM steps
                          WHERE run_id = ?1 AND kind = ?4 AND call_id = ?2 AND ended_at IS NOT NULL
                          AND (status <> 'failed' OR output <> ?3))"#,
            run,
            call_id,
            output,
            kind
        )
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn run(&self, id: i64) -> Result<Run, Error> {
        find(&mut *self.pool.acquire().await?, id).await?.ok_or(Error::Kit(OcError::NotFound))
    }

    /// Moves an open run between `running` and `waiting`. False when its present status does not allow the move.
    pub async fn set_status(&self, run: i64, status: RunStatus) -> Result<bool, Error> {
        let done = match status {
            RunStatus::Running => {
                sqlx::query!("UPDATE runs SET status = 'running' WHERE id = ? AND status IN ('queued','waiting')", run)
                    .execute(&self.pool)
                    .await?
            }
            RunStatus::Waiting => {
                sqlx::query!("UPDATE runs SET status = 'waiting' WHERE id = ? AND status = 'running'", run)
                    .execute(&self.pool)
                    .await?
            }
            RunStatus::Held
            | RunStatus::Queued
            | RunStatus::Done
            | RunStatus::Failed
            | RunStatus::Cancelled
            | RunStatus::Skipped => return Err(Error::Impossible),
        };
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// Nudges the keeper and the courier if something was changed, which it passes on.
    pub(super) fn changed(&self, changed: bool) -> bool {
        if changed {
            self.nudge();
            self.courier_nudge.nudge();
        }
        changed
    }

    /// Why nothing can be added to a run that is not open.
    async fn not_open(&self, run: i64) -> Result<Error, Error> {
        Ok(if self.run(run).await?.status.has_ended() { Error::RunEnded } else { Error::Impossible })
    }

    /// The number of the last step in which the run has done something to tasks with this tool, 0 if there is none.
    pub async fn last_task_step(&self, run: i64, tool: &str) -> Result<i64, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COALESCE(MAX(seq), 0) AS "seq!: i64" FROM steps
               WHERE run_id = ? AND kind = 'tool' AND name = ? AND status = 'done'
               AND json_extract(input, '$.action') IS NOT 'list'"#,
            run,
            tool
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// How many answers of the run before the last one had a call that was really made, of a tool other than these.
    pub async fn rounds_of_calls(&self, run: i64, except: [&str; 6]) -> Result<u32, Error> {
        let [one, two, three, four, five, six] = except;
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(DISTINCT (SELECT MAX(m.seq) FROM steps m
                                      WHERE m.run_id = t.run_id AND m.kind = 'model' AND m.seq < t.seq)) AS "count: u32"
               FROM steps t
               WHERE t.run_id = ?1 AND t.kind = 'tool' AND t.ended_at IS NOT NULL AND NOT t.refused
                     AND t.name NOT IN (?2, ?3, ?4, ?5, ?6, ?7)
                     AND t.seq < (SELECT MAX(seq) FROM steps WHERE run_id = ?1 AND kind = 'model')"#,
            run,
            one,
            two,
            three,
            four,
            five,
            six
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// For what a run is given besides its messages.
    pub async fn mark_outside(&self, run: i64) -> Result<(), Error> {
        sqlx::query!("UPDATE runs SET outside = 1 WHERE id = ?", run).execute(&self.pool).await?;
        Ok(())
    }

    /// Fails for a run that has ended, so that nothing new happens in it.
    pub async fn begin_step(
        &self,
        run: i64,
        kind: StepKind,
        status: StepStatus,
        name: &str,
        call_id: Option<&str>,
        input: &Value,
    ) -> Result<Step, Error> {
        self.open_step(run, kind, status, name, call_id, input, None, OffsetDateTime::now_utc()).await
    }

    /// As [`Store::begin_step`], for a call that waits for the owner. `why` says who has led to it and what it
    /// does, and `asked_at` is the moment from which the times in it count.
    pub async fn begin_question(
        &self,
        run: i64,
        name: &str,
        call_id: &str,
        input: &Value,
        why: Option<&str>,
        asked_at: OffsetDateTime,
    ) -> Result<Step, Error> {
        self.open_step(run, StepKind::Tool, StepStatus::Waiting, name, Some(call_id), input, why, asked_at).await
    }

    #[expect(clippy::too_many_arguments, reason = "they are the columns of a step")]
    async fn open_step(
        &self,
        run: i64,
        kind: StepKind,
        status: StepStatus,
        name: &str,
        call_id: Option<&str>,
        input: &Value,
        why: Option<&str>,
        now: OffsetDateTime,
    ) -> Result<Step, Error> {
        if !matches!(status, StepStatus::Waiting | StepStatus::Started) {
            return Err(Error::Impossible);
        }
        let text = input.to_string();
        let mut tx = self.write().await?;
        // What the run is about to read may carry outside content from an earlier run of the thread.
        sqlx::query!(
            "UPDATE runs SET outside = 1 WHERE id = ?1 AND (
               EXISTS (SELECT 1 FROM messages m WHERE m.thread_id = runs.thread_id AND m.run_id <= ?1
                       AND m.archived_at IS NULL AND m.outside)
               OR EXISTS (SELECT 1 FROM summaries s WHERE s.thread_id = runs.thread_id AND s.active AND s.outside))",
            run
        )
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query!(
            r#"INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, why, started_at)
               SELECT id, (SELECT COALESCE(MAX(seq), 0) + 1 FROM steps WHERE run_id = runs.id), ?, ?, ?, ?, ?, ?, ?
               FROM runs WHERE id = ? AND status IN ('queued','running','waiting')
               RETURNING id AS "id!", seq"#,
            kind,
            status,
            name,
            call_id,
            text,
            why,
            now,
            run
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            drop(tx);
            return Err(self.not_open(run).await?);
        };
        tx.commit().await?;
        self.changed(status == StepStatus::Waiting);
        Ok(Step {
            id: row.id,
            run_id: run,
            seq: row.seq,
            kind,
            status,
            name: name.to_owned(),
            call_id: call_id.map(str::to_owned),
            input: input.clone(),
            why: why.map(str::to_owned),
            output: None,
            backend: None,
            usage: Usage::default(),
            outside: false,
            corrected: false,
            started_at: now,
            ended_at: None,
        })
    }

    /// Saves a call that is refused before it starts: its failed step and, as its result, the reason.
    pub async fn reject_call(
        &self,
        run: i64,
        name: &str,
        call_id: &str,
        input: &Value,
        reason: &str,
    ) -> Result<(), Error> {
        let now = OffsetDateTime::now_utc();
        let text = input.to_string();
        let mut tx = self.write().await?;
        let Some(open) = sqlx::query!(
            r#"SELECT thread_id, outside AS "outside: bool" FROM runs
               WHERE id = ? AND status IN ('queued','running','waiting')"#,
            run
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            drop(tx);
            return Err(self.not_open(run).await?);
        };
        sqlx::query!(
            "INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, output, started_at, ended_at,
                                refused)
             VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM steps WHERE run_id = ?1), 'tool', 'failed',
                     ?2, ?3, ?4, ?5, ?6, ?6, 1)",
            run,
            name,
            call_id,
            text,
            reason,
            now
        )
        .execute(&mut *tx)
        .await?;
        let answer = NewMessage {
            role: Role::Tool,
            content: reason.to_owned(),
            tool_calls: Vec::new(),
            call_id: Some(call_id.to_owned()),
            hidden: false,
            outside: false,
        };
        insert(&mut tx, open.thread_id, run, &answer, open.outside, now).await?;
        touch(&mut tx, open.thread_id, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The steps of the run that still wait for something: a decision, their start or their result.
    pub async fn open_steps(&self, run: i64) -> Result<Vec<Step>, Error> {
        self.steps_of(run, true).await
    }

    /// What the calls of this tool in the run that have ended well have given, the last first.
    pub async fn results_of(&self, run: i64, tool: &str) -> Result<Vec<CallResult>, Error> {
        let rows = sqlx::query!(
            r#"SELECT seq, input AS "input: Json<Value>", output AS "output!" FROM steps
               WHERE run_id = ? AND kind = 'tool' AND name = ? AND status = 'done' AND output IS NOT NULL
               ORDER BY seq DESC"#,
            run,
            tool
        )
        .fetch_all(&self.pool)
        .await?;
        let result = rows.into_iter().map(|row| CallResult { seq: row.seq, input: row.input.0, output: row.output });
        Ok(result.collect())
    }

    /// The tool and input of each call of the run that has ended well after the step with this number.
    pub async fn calls_done_after(&self, run: i64, seq: i64) -> Result<Vec<(String, Value)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT name, input AS "input: Json<Value>" FROM steps
               WHERE run_id = ? AND kind = 'tool' AND status = 'done' AND seq > ?"#,
            run,
            seq
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| (row.name, row.input.0)).collect())
    }

    /// Every step of the run, in order.
    pub async fn steps(&self, run: i64) -> Result<Vec<Step>, Error> {
        self.steps_of(run, false).await
    }

    async fn steps_of(&self, run: i64, open_only: bool) -> Result<Vec<Step>, Error> {
        let rows = sqlx::query_as!(
            StepRow,
            r#"SELECT id AS "id!", run_id, seq, kind AS "kind: StepKind", status AS "status: StepStatus", name,
                      call_id, input AS "input: Json<Value>", why, output, backend, tokens_in AS "tokens_in: u32",
                      tokens_out AS "tokens_out: u32", outside AS "outside: bool",
                      corrected AS "corrected: bool",
                      started_at AS "started_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
               FROM steps WHERE run_id = ?1 AND (NOT ?2 OR status IN ('waiting','approved','started')) ORDER BY seq"#,
            run,
            open_only
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Step::from).collect())
    }

    /// False when the step no longer waits for a decision.
    pub async fn approve_step(&self, step: i64) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE steps SET status = 'approved' WHERE id = ? AND status = 'waiting' AND ended_at IS NULL",
            step
        )
        .execute(&self.pool)
        .await?;
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// What was decided about a call that a messenger has asked about. Nothing when it cannot be told from what has
    /// become of it.
    pub(crate) async fn decision(&self, step: i64, declined: &str) -> Result<Option<bool>, Error> {
        let step = sqlx::query!(
            r#"SELECT status AS "status: StepStatus", output FROM steps s WHERE id = ? AND kind = 'tool'
               AND EXISTS (SELECT 1 FROM chats c CROSS JOIN outbox o ON o.chat_id = c.id
                           WHERE o.kind = 'approval' AND o.item = s.id)"#,
            step
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(step.and_then(|step| match step.status {
            StepStatus::Approved | StepStatus::Started | StepStatus::Done | StepStatus::Unknown => Some(true),
            StepStatus::Failed if step.output.as_deref() == Some(declined) => Some(false),
            StepStatus::Failed | StepStatus::Waiting => None,
        }))
    }

    /// False when the step is not approved or its run has ended, so that the call must not be run.
    pub async fn start_step(&self, step: i64) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE steps SET status = 'started' WHERE id = ? AND status = 'approved' AND ended_at IS NULL
             AND EXISTS (SELECT 1 FROM runs WHERE id = steps.run_id AND status IN ('queued','running','waiting'))",
            step
        )
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    /// As [`Store::start_step`], for a call that waits for a yes which the settings no longer want.
    pub(crate) async fn start_waiting_step(&self, step: i64) -> Result<bool, Error> {
        let done = sqlx::query!(
            "UPDATE steps SET status = 'started' WHERE id = ? AND status = 'waiting' AND ended_at IS NULL
             AND EXISTS (SELECT 1 FROM runs WHERE id = steps.run_id AND status IN ('queued','running','waiting'))",
            step
        )
        .execute(&self.pool)
        .await?;
        Ok(self.changed(done.rows_affected() == 1))
    }

    /// Saves the result of a step and its messages. False, with nothing saved, when the step has already ended or
    /// cannot end this way from where it is: only a started call can be done or unknown.
    pub async fn end_step(&self, step: i64, end: StepEnd, messages: Vec<NewMessage>) -> Result<bool, Error> {
        Ok(self.end_step_with_ids(step, end, messages).await?.is_some())
    }

    /// As [`Store::end_step`], but gives the ids of the messages, or nothing where that gives false.
    pub async fn end_step_with_ids(
        &self,
        step: i64,
        end: StepEnd,
        messages: Vec<NewMessage>,
    ) -> Result<Option<Vec<i64>>, Error> {
        if !matches!(end.status, StepStatus::Done | StepStatus::Failed | StepStatus::Unknown) {
            return Err(Error::Impossible);
        }
        Ok(self.close(step, end, messages, None).await?.map(|closed| closed.messages))
    }

    /// Ends a step that waits for a decision as failed, with `reason` as the result of its call. Gives the ids of its
    /// run and thread, or nothing when it no longer waits.
    pub async fn decline_step(&self, step: i64, reason: &str) -> Result<Option<(i64, i64)>, Error> {
        let end = StepEnd {
            status: StepStatus::Failed,
            output: reason.to_owned(),
            backend: None,
            usage: Usage::default(),
            outside: false,
            elapsed: std::time::Duration::ZERO,
        };
        Ok(self.close(step, end, Vec::new(), Some(reason)).await?.map(|closed| (closed.run, closed.thread)))
    }

    async fn close(
        &self,
        step: i64,
        end: StepEnd,
        messages: Vec<NewMessage>,
        decline: Option<&str>,
    ) -> Result<Option<Closed>, Error> {
        let mut tx = self.write().await?;
        let closed = close_step(&mut tx, step, end, messages, decline).await?;
        tx.commit().await?;
        self.changed(decline.is_some() && closed.is_some());
        // An answer can be among the messages.
        self.courier_nudge.nudge();
        Ok(closed)
    }

    /// Closes the run, its unfinished steps and its open tool calls. False when the run had already ended. Only a held
    /// run can be skipped, and it cannot be done; false for these too. Only a run that is done keeps its verdict, and
    /// a worker only one on its result.
    pub async fn end_run(&self, run: i64, status: RunStatus, error: Option<&str>) -> Result<bool, Error> {
        self.end_open_run(self.write().await?, run, status, error).await
    }

    /// Ends a run that somebody stops, and gives how, or nothing when it had already ended. While only the check of its
    /// answer is under way, nothing is missing from it, so it is done.
    pub async fn stop_run(&self, run: i64) -> Result<Option<RunStatus>, Error> {
        let mut tx = self.write().await?;
        let checking = sqlx::query!(
            r#"SELECT s.id AS "id!" FROM steps s JOIN runs r ON r.id = s.run_id
               WHERE s.run_id = ? AND r.kind <> 'worker' AND s.kind = 'check' AND s.ended_at IS NULL LIMIT 1"#,
            run
        )
        .fetch_optional(&mut *tx)
        .await?;
        let status = if checking.is_some() { RunStatus::Done } else { RunStatus::Cancelled };
        Ok(self.end_open_run(tx, run, status, None).await?.then_some(status))
    }

    async fn end_open_run(
        &self,
        mut tx: Transaction<'static, Sqlite>,
        run: i64,
        status: RunStatus,
        error: Option<&str>,
    ) -> Result<bool, Error> {
        if !status.has_ended() {
            return Err(Error::Impossible);
        }
        let Some(open) = find(&mut tx, run).await? else {
            return Ok(false);
        };
        // Before the status, so that no run counts as confirmed for a moment by a verdict that it does not keep. If it
        // has ended already, none of this is committed.
        if status != RunStatus::Done {
            sqlx::query!("UPDATE workers SET reason = NULL WHERE run_id = ?", run).execute(&mut *tx).await?;
            verdicts::forget(&mut tx, run).await?;
        } else if open.kind == RunKind::Worker {
            keep_verdict_of_result(&mut tx, &open).await?;
        }
        let now = OffsetDateTime::now_utc();
        let Some(ended) = sqlx::query!(
            r#"UPDATE runs SET status = ?1, error = ?2, ended_at = ?3
               WHERE id = ?4 AND ((status = 'held' AND ?1 <> 'done')
                                  OR (status IN ('queued','running','waiting') AND ?1 <> 'skipped'))
               RETURNING thread_id, outside AS "outside: bool""#,
            status,
            error,
            now,
            run
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        origins::note_ended(&mut tx, run).await?;
        let mut running = sqlx::query_scalar!(
            r#"SELECT call_id AS "call_id!" FROM steps
               WHERE run_id = ? AND kind = 'tool' AND status = 'started' AND ended_at IS NULL AND call_id IS NOT NULL"#,
            run
        )
        .fetch_all(&mut *tx)
        .await?;
        // A step left open would let a late result answer its call a second time.
        sqlx::query!(
            "UPDATE steps SET status = CASE status WHEN 'started' THEN 'unknown' ELSE 'failed' END, ended_at = ?,
                              refused = (status <> 'started')
             WHERE run_id = ? AND ended_at IS NULL",
            now,
            run
        )
        .execute(&mut *tx)
        .await?;
        // Model APIs reject a history in which a tool call has no result.
        for call_id in messages::open_calls(&mut tx, ended.thread_id, run).await? {
            let content = match running.iter().position(|id| *id == call_id) {
                Some(at) => {
                    running.remove(at);
                    STOPPED_WHILE_RUNNING
                }
                None => NOT_DONE,
            };
            let answer = NewMessage {
                role: Role::Tool,
                content: content.into(),
                tool_calls: Vec::new(),
                call_id: Some(call_id),
                hidden: false,
                outside: false,
            };
            insert(&mut tx, ended.thread_id, run, &answer, ended.outside, now).await?;
        }
        touch(&mut tx, ended.thread_id, now).await?;
        tx.commit().await?;
        self.nudge_librarian();
        Ok(self.changed(true))
    }
}

pub(super) struct StepRow {
    pub(super) id: i64,
    pub(super) run_id: i64,
    pub(super) seq: i64,
    pub(super) kind: StepKind,
    pub(super) status: StepStatus,
    pub(super) name: String,
    pub(super) call_id: Option<String>,
    pub(super) input: Json<Value>,
    pub(super) why: Option<String>,
    pub(super) output: Option<String>,
    pub(super) backend: Option<String>,
    pub(super) tokens_in: u32,
    pub(super) tokens_out: u32,
    pub(super) outside: bool,
    pub(super) corrected: bool,
    pub(super) started_at: OffsetDateTime,
    pub(super) ended_at: Option<OffsetDateTime>,
}

impl From<StepRow> for Step {
    fn from(r: StepRow) -> Self {
        Self {
            id: r.id,
            run_id: r.run_id,
            seq: r.seq,
            kind: r.kind,
            status: r.status,
            name: r.name,
            call_id: r.call_id,
            input: r.input.0,
            why: r.why,
            output: r.output,
            backend: r.backend,
            usage: Usage { input: r.tokens_in, output: r.tokens_out },
            outside: r.outside,
            corrected: r.corrected,
            started_at: r.started_at,
            ended_at: r.ended_at,
        }
    }
}

pub(super) async fn find(db: &mut SqliteConnection, id: i64) -> Result<Option<Run>, Error> {
    Ok(sqlx::query_as!(
        Run,
        r#"SELECT id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                  verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                  outside AS "outside: bool", hops AS "hops: u32",
                  rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                  created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime"
           FROM runs WHERE id = ?"#,
        id
    )
    .fetch_optional(db)
    .await?)
}

pub(super) async fn queue(
    db: &mut SqliteConnection,
    thread: i64,
    first: &NewMessage,
    hops: u32,
    now: OffsetDateTime,
) -> Result<Run, Error> {
    let run = sqlx::query_as!(
        Run,
        r#"INSERT INTO runs (thread_id, kind, status, outside, hops, created_at) VALUES (?, 'chat', 'queued', ?, ?, ?)
           RETURNING id AS "id!", thread_id, kind AS "kind: RunKind", status AS "status: RunStatus",
                     verdict AS "verdict: Verdict", verdict_source AS "verdict_source: VerdictSource", error,
                     outside AS "outside: bool", hops AS "hops: u32",
                     rounds AS "rounds: u32", tokens AS "tokens: u64", active_ms AS "active_ms: u64",
                     created_at AS "created_at: OffsetDateTime", ended_at AS "ended_at: OffsetDateTime""#,
        thread,
        first.outside,
        hops,
        now
    )
    .fetch_one(&mut *db)
    .await?;
    insert(db, thread, run.id, first, run.outside, now).await?;
    Ok(run)
}

/// `decline`, the reason for declining, ends only a waiting step and answers its call in the same transaction, so
/// that no other decision and no start can come in between.
pub(super) async fn close_step(
    db: &mut SqliteConnection,
    step: i64,
    end: StepEnd,
    mut messages: Vec<NewMessage>,
    decline: Option<&str>,
) -> Result<Option<Closed>, Error> {
    let outside = end.outside || messages.iter().any(|m| m.outside);
    let now = OffsetDateTime::now_utc();
    let waiting_only = decline.is_some();
    let Some(ended) = sqlx::query!(
        r#"UPDATE steps SET status = ?1, output = ?2, backend = ?3, tokens_in = ?4, tokens_out = ?5,
                            outside = ?6, ended_at = ?7, refused = (status <> 'started')
           WHERE id = ?8 AND ended_at IS NULL
                 AND (status = 'started' OR (?1 = 'failed' AND status IN ('waiting','approved')))
                 AND (?9 = 0 OR status = 'waiting')
           RETURNING run_id, kind AS "kind: StepKind", call_id"#,
        end.status,
        end.output,
        end.backend,
        end.usage.input,
        end.usage.output,
        outside,
        now,
        step,
        waiting_only
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(None);
    };
    if let Some(reason) = decline {
        messages.push(NewMessage {
            role: Role::Tool,
            content: reason.to_owned(),
            tool_calls: Vec::new(),
            call_id: ended.call_id,
            hidden: false,
            outside: false,
        });
    }
    let rounds = u32::from(matches!(ended.kind, StepKind::Model | StepKind::Compaction | StepKind::Translation));
    let tokens = i64::from(end.usage.input) + i64::from(end.usage.output);
    let elapsed = i64::try_from(end.elapsed.as_millis()).unwrap_or(i64::MAX);
    let run = sqlx::query!(
        r#"UPDATE runs SET rounds = rounds + ?, tokens = tokens + ?, active_ms = active_ms + ?,
                           outside = outside OR ?
           WHERE id = ? RETURNING thread_id, outside AS "outside: bool""#,
        rounds,
        tokens,
        elapsed,
        outside,
        ended.run_id
    )
    .fetch_one(&mut *db)
    .await?;
    let mut ids = Vec::with_capacity(messages.len());
    for message in &messages {
        ids.push(insert(db, run.thread_id, ended.run_id, message, run.outside, now).await?);
    }
    touch(db, run.thread_id, now).await?;
    Ok(Some(Closed { run: ended.run_id, thread: run.thread_id, messages: ids }))
}
