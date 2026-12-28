//! What `kuang eval tasks` asks of a database that holds one task only.

use time::OffsetDateTime;

use super::{StepStatus, Store};
use crate::error::Error;

/// What a task has cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cost {
    pub tokens: u64,
    /// How many answers and results of workers were corrected.
    pub corrections: u32,
    /// How many of them a check still says something against once nothing more is corrected.
    pub flagged: u32,
    /// How many of them no judge has given a usable verdict on.
    pub unknown: u32,
}

impl Store {
    /// Whether anything goes on by itself or is about to. What waits for a later time does not count: neither a task
    /// nor a worker with a start time, nor one that needs such a worker.
    pub async fn is_busy(&self, now: OffsetDateTime) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM runs WHERE status IN ('queued','running','waiting'))
               OR EXISTS (
                 SELECT 1 FROM runs r JOIN workers w ON w.run_id = r.id
                 WHERE r.status = 'held' AND (w.not_before IS NULL OR julianday(w.not_before) <= julianday(?1))
                 AND NOT EXISTS (SELECT 1 FROM worker_needs n JOIN runs o ON o.id = n.needs
                                 WHERE n.run_id = r.id AND o.status IN ('held','queued','running','waiting')))
               -- Its report is still to come.
               OR EXISTS (
                 SELECT 1 FROM workflows f WHERE f.status = 'open' AND NOT EXISTS (
                   SELECT 1 FROM workers w JOIN runs r ON r.id = w.run_id
                   WHERE w.workflow_id = f.id AND r.status IN ('held','queued','running','waiting')))
               OR EXISTS (SELECT 1 FROM tasks WHERE status = 'active' AND julianday(next_at) <= julianday(?1))
               AS "busy!: bool""#,
            now
        )
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn cost(&self) -> Result<Cost, Error> {
        let row = sqlx::query!(
            r#"SELECT (SELECT COALESCE(SUM(tokens), 0) FROM runs) AS "tokens!: i64",
                      (SELECT COUNT(*) FROM steps WHERE corrected) AS "corrections!: u32",
                      (SELECT COUNT(DISTINCT c.message_id) FROM checks c JOIN steps s ON s.id = c.step_id
                       WHERE c.answer IN ('yes','not_met') AND NOT s.corrected) AS "flagged!: u32",
                      (SELECT COUNT(DISTINCT message_id) FROM checks WHERE answer = 'unknown') AS "unknown!: u32""#
        )
        .fetch_one(&self.pool)
        .await?;
        Ok(Cost {
            tokens: row.tokens.unsigned_abs(),
            corrections: row.corrections,
            flagged: row.flagged,
            unknown: row.unknown,
        })
    }

    /// The calls of tools by the chat and by all workers, the oldest first.
    pub async fn all_calls(&self) -> Result<Vec<(String, StepStatus)>, Error> {
        let calls =
            sqlx::query!(r#"SELECT name, status AS "status: StepStatus" FROM steps WHERE kind = 'tool' ORDER BY id"#)
                .fetch_all(&self.pool)
                .await?;
        Ok(calls.into_iter().map(|call| (call.name, call.status)).collect())
    }

    /// Why runs have failed, those of workers among them.
    pub async fn run_errors(&self) -> Result<Vec<String>, Error> {
        Ok(sqlx::query_scalar!(r#"SELECT error AS "error!" FROM runs WHERE error IS NOT NULL ORDER BY id"#)
            .fetch_all(&self.pool)
            .await?)
    }
}
