use serde_json::Value;
use time::OffsetDateTime;

use super::messages::{self, insert};
use super::threads::touch;
use super::{NewMessage, Role, Run, RunStatus, Step, StepEnd, StepKind, StepStatus, Store, Usage, Verdict};
use crate::error::Error;

const NOT_DONE: &str = "Not done: the run was stopped.";

impl Store {
    pub async fn enqueue(&self, thread: i64, first: NewMessage) -> Result<Run, Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let run = sqlx::query_as!(
            Run,
            r#"INSERT INTO runs (thread_id, kind, status, outside, created_at) VALUES (?, 'chat', 'queued', ?, ?)
               RETURNING id AS "id!", thread_id, status AS "status: RunStatus", verdict AS "verdict: Verdict", error,
                         outside AS "outside: bool", rounds AS "rounds: u32", tokens AS "tokens: u64",
                         active_ms AS "active_ms: u64", created_at AS "created_at: OffsetDateTime",
                         ended_at AS "ended_at: OffsetDateTime""#,
            thread,
            first.outside,
            now
        )
        .fetch_one(&mut *tx)
        .await?;
        insert(&mut tx, thread, run.id, &first, run.outside, now).await?;
        touch(&mut tx, thread, now).await?;
        tx.commit().await?;
        Ok(run)
    }

    /// The oldest run of the thread that has not ended.
    pub async fn next_run(&self, thread: i64) -> Result<Option<Run>, Error> {
        Ok(sqlx::query_as!(
            Run,
            r#"SELECT id AS "id!", thread_id, status AS "status: RunStatus", verdict AS "verdict: Verdict", error,
                      outside AS "outside: bool", rounds AS "rounds: u32", tokens AS "tokens: u64",
                      active_ms AS "active_ms: u64", created_at AS "created_at: OffsetDateTime",
                      ended_at AS "ended_at: OffsetDateTime"
               FROM runs WHERE thread_id = ? AND status IN ('queued','running','waiting') ORDER BY id LIMIT 1"#,
            thread
        )
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Moves an open run. A call that does not fit the run's present status changes nothing.
    pub async fn set_status(&self, run: i64, status: RunStatus) -> Result<(), Error> {
        match status {
            RunStatus::Queued => {}
            RunStatus::Running => {
                sqlx::query!("UPDATE runs SET status = 'running' WHERE id = ? AND status IN ('queued','waiting')", run)
                    .execute(&self.pool)
                    .await?;
            }
            RunStatus::Waiting => {
                sqlx::query!("UPDATE runs SET status = 'waiting' WHERE id = ? AND status = 'running'", run)
                    .execute(&self.pool)
                    .await?;
            }
            RunStatus::Done | RunStatus::Failed | RunStatus::Cancelled => self.end_run(run, status, None).await?,
        }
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
        let now = OffsetDateTime::now_utc();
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
            r#"INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, started_at)
               SELECT id, (SELECT COALESCE(MAX(seq), 0) + 1 FROM steps WHERE run_id = runs.id), ?, ?, ?, ?, ?, ?
               FROM runs WHERE id = ? AND status IN ('queued','running','waiting')
               RETURNING id AS "id!", seq"#,
            kind,
            status,
            name,
            call_id,
            text,
            now,
            run
        )
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Step {
            id: row.id,
            run_id: run,
            seq: row.seq,
            kind,
            status,
            name: name.to_owned(),
            call_id: call_id.map(str::to_owned),
            input: input.clone(),
            output: None,
            backend: None,
            usage: Usage::default(),
            outside: false,
            started_at: now,
            ended_at: None,
        })
    }

    /// A step ends once. A repeated or late call changes nothing and saves no message.
    pub async fn end_step(&self, step: i64, end: StepEnd, messages: Vec<NewMessage>) -> Result<(), Error> {
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        // 'failed' without an end time is a call that was rejected before it could start.
        let Some(ended) = sqlx::query!(
            r#"UPDATE steps SET status = ?, output = ?, backend = ?, tokens_in = ?, tokens_out = ?, outside = ?,
                                ended_at = ?
               WHERE id = ? AND ended_at IS NULL AND status IN ('waiting','approved','started','failed')
               RETURNING run_id, kind AS "kind: StepKind""#,
            end.status,
            end.output,
            end.backend,
            end.usage.input,
            end.usage.output,
            end.outside,
            now,
            step
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(());
        };
        let rounds = u32::from(ended.kind == StepKind::Model);
        let tokens = i64::from(end.usage.input) + i64::from(end.usage.output);
        let elapsed = i64::try_from(end.elapsed.as_millis()).unwrap_or(i64::MAX);
        let outside = end.outside || messages.iter().any(|m| m.outside);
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
        .fetch_one(&mut *tx)
        .await?;
        for message in &messages {
            insert(&mut tx, run.thread_id, ended.run_id, message, run.outside, now).await?;
        }
        touch(&mut tx, run.thread_id, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Closes the run, its unfinished steps and its open tool calls. Does nothing if the run has ended.
    pub async fn end_run(&self, run: i64, status: RunStatus, error: Option<&str>) -> Result<(), Error> {
        if matches!(status, RunStatus::Queued | RunStatus::Running | RunStatus::Waiting) {
            return Ok(());
        }
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let Some(ended) = sqlx::query!(
            r#"UPDATE runs SET status = ?, error = ?, ended_at = ?
               WHERE id = ? AND status IN ('queued','running','waiting')
               RETURNING thread_id, outside AS "outside: bool""#,
            status,
            error,
            now,
            run
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(());
        };
        // A step left open would let a late result answer its call a second time.
        sqlx::query!(
            "UPDATE steps SET status = CASE status WHEN 'started' THEN 'unknown' ELSE 'failed' END, ended_at = ?
             WHERE run_id = ? AND ended_at IS NULL",
            now,
            run
        )
        .execute(&mut *tx)
        .await?;
        // Model APIs reject a history in which a tool call has no result.
        for call_id in messages::open_calls(&mut tx, run).await? {
            let answer = NewMessage {
                role: Role::Tool,
                content: NOT_DONE.into(),
                tool_calls: Vec::new(),
                call_id: Some(call_id),
                hidden: false,
                outside: false,
            };
            insert(&mut tx, ended.thread_id, run, &answer, ended.outside, now).await?;
        }
        touch(&mut tx, ended.thread_id, now).await?;
        tx.commit().await?;
        Ok(())
    }
}
