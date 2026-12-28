//! What the prompt of each run was given of memories and skills, so that it is the same after a restart.

use time::OffsetDateTime;

use super::Store;
use super::changes::Source;
use super::memories::{Memory, MemoryState};
use crate::error::Error;

impl Store {
    /// Whether it was decided what the prompt of the run is given, which may be nothing.
    pub async fn has_looked_up(&self, run: i64) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(r#"SELECT looked_up AS "looked_up: bool" FROM runs WHERE id = ?"#, run)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Saves what the prompt of the run is given, in this order. What was decided before stays.
    pub async fn look_up(&self, run: i64, memories: &[i64], skills: &[i64]) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let first =
            sqlx::query!("UPDATE runs SET looked_up = 1 WHERE id = ? AND NOT looked_up", run).execute(&mut *tx).await?;
        if first.rows_affected() == 0 {
            return Ok(());
        }
        for (kind, items) in [("memory", memories), ("skill", skills)] {
            for (item, place) in items.iter().zip(0_i64..) {
                sqlx::query!(
                    "INSERT INTO shown (run_id, kind, item, place) VALUES (?, ?, ?, ?)",
                    run,
                    kind,
                    item,
                    place
                )
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// The memories that the run was given, in their order, without those that are no longer active.
    pub async fn shown_memories(&self, run: i64) -> Result<Vec<Memory>, Error> {
        Ok(sqlx::query_as!(
            Memory,
            r#"SELECT m.id AS "id!", content, state AS "state: MemoryState", source AS "source: Source",
                      stated AS "stated: bool", outside AS "outside: bool", replaced_by, m.run_id, quote,
                      created_at AS "created_at: OffsetDateTime"
               FROM shown s JOIN memories m ON m.id = s.item
               WHERE s.run_id = ? AND s.kind = 'memory' AND m.state = 'active' ORDER BY s.place"#,
            run
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The last run of the thread for which [`Store::look_up`] was called.
    pub async fn last_looked_up(&self, thread: i64) -> Result<Option<i64>, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT id AS "id!" FROM runs WHERE thread_id = ? AND looked_up ORDER BY id DESC LIMIT 1"#,
            thread
        )
        .fetch_optional(&self.pool)
        .await?)
    }
}
