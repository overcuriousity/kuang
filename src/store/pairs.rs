//! Which pairs of memories a judge was asked about, and which memories nothing has used for long.

use std::collections::HashSet;

use serde_json::json;
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::Store;
use super::acts::{self, Loop, NewAct};
use super::changes::What;
use super::decisions::Judged;
use super::memories::{retired, save_relation};
use crate::error::Error;
use crate::evolution::rules::Act;

/// After so many nights in which a model failed with a pair, it is not asked about any more.
const MOST_TRIES: i64 = 3;
/// The same if nobody has answered and it may not be because of the pair, such as when the only judge is away.
const MOST_UNANSWERED: i64 = 7;
/// A time without use is made of months in which the owner has written so many messages that memories were looked for.
/// In any other they were away, or memory was off, so it says nothing about a memory.
const MONTH: Duration = Duration::days(30);
const FEWEST_MESSAGES: i64 = 20;

impl Store {
    /// The active ones with their texts, the oldest first.
    pub(crate) async fn active_memories(&self) -> Result<Vec<(i64, String)>, Error> {
        let rows = sqlx::query!(r#"SELECT id AS "id!", content FROM memories WHERE state = 'active' ORDER BY id"#);
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.id, row.content)).collect())
    }

    /// Those that need no answer any more, or none in this night, each with the lower number first.
    pub(crate) async fn settled_pairs(&self, night: &str) -> Result<HashSet<(i64, i64)>, Error> {
        let rows = sqlx::query!("SELECT one, other FROM asked_pairs WHERE done OR failed_in = ?", night);
        Ok(rows.fetch_all(&self.pool).await?.into_iter().map(|row| (row.one, row.other)).collect())
    }

    /// Those with which a model has failed, and about which it is to be asked again.
    pub(crate) async fn failed_pairs(&self) -> Result<HashSet<(i64, i64)>, Error> {
        let rows = sqlx::query!("SELECT one, other FROM asked_pairs WHERE failed AND NOT done").fetch_all(&self.pool);
        Ok(rows.await?.into_iter().map(|row| (row.one, row.other)).collect())
    }

    pub(crate) async fn were_asked_about(&self, one: i64, other: i64) -> Result<bool, Error> {
        let (one, other) = (one.min(other), one.max(other));
        let done = sqlx::query_scalar!("SELECT 1 FROM asked_pairs WHERE one = ? AND other = ? AND done", one, other);
        Ok(done.fetch_optional(&self.pool).await?.is_some())
    }

    /// How many pairs are dealt with in this night. One whose question was interrupted is not.
    pub(crate) async fn asked_in_night(&self, night: &str) -> Result<usize, Error> {
        let count = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM asked_pairs WHERE night = ?1 AND (done OR failed_in = ?1 OR unanswered_in = ?1)",
            night
        );
        Ok(usize::try_from(count.fetch_one(&self.pool).await?).unwrap_or_default())
    }

    /// Before the question. Gives whether a model has failed with the two before.
    pub(crate) async fn ask_about(&self, (one, other): (i64, i64), night: &str) -> Result<bool, Error> {
        let failed = sqlx::query_scalar!(
            r#"INSERT INTO asked_pairs (one, other, night) VALUES (?, ?, ?)
               ON CONFLICT (one, other) DO UPDATE SET night = excluded.night RETURNING failed AS "failed!: bool""#,
            one,
            other,
            night
        );
        Ok(failed.fetch_one(&self.pool).await?)
    }

    /// Notes that a model gave nothing that can be used about the two, which may be because it is away. To be called
    /// before anybody finds out, because Kuang can end in that.
    pub(crate) async fn suspect_pair(&self, (one, other): (i64, i64)) -> Result<(), Error> {
        sqlx::query!("UPDATE asked_pairs SET failed = 1 WHERE one = ? AND other = ?", one, other)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Notes that this was because of the two. That counts once a night.
    pub(crate) async fn fail_pair(&self, (one, other): (i64, i64), night: &str) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE asked_pairs SET failed = 1, failed_in = ?1, tries = tries + 1, done = tries + 1 >= ?2
             WHERE one = ?3 AND other = ?4 AND failed_in IS NOT ?1",
            night,
            MOST_TRIES,
            one,
            other
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Notes that nobody has answered about the two, which may be because the judge is away. That counts once a night too.
    pub(crate) async fn leave_unanswered(&self, (one, other): (i64, i64), night: &str) -> Result<(), Error> {
        sqlx::query!(
            "UPDATE asked_pairs SET unanswered_in = ?1, unanswered = unanswered + 1, done = unanswered + 1 >= ?2
             WHERE one = ?3 AND other = ?4 AND unanswered_in IS NOT ?1",
            night,
            MOST_UNANSWERED,
            one,
            other
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Notes what a judge has said about the two, which stay as they are.
    pub(crate) async fn keep_both(&self, pair: (i64, i64), judged: &Judged, now: OffsetDateTime) -> Result<(), Error> {
        let mut tx = self.write().await?;
        save_relation(&mut tx, judged, pair, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Takes the next memory out of use that was neither in a prompt nor found by `recall` for so many months, as one that
    /// harms. None that the owner has stated, or that has taken the place of such a one, and none that they have brought
    /// back after this. False if there is none.
    pub(crate) async fn retire_unused(&self, months: u32, now: OffsetDateTime) -> Result<bool, Error> {
        let oldest = sqlx::query_scalar!(
            r#"SELECT MIN(julianday(created_at)) AS "oldest: f64" FROM memories WHERE state = 'active' AND NOT stated"#
        );
        let Some(oldest) = oldest.fetch_one(&self.pool).await? else { return Ok(false) };
        let (mut since, mut left) = (now, months);
        while left > 0 {
            let to = since;
            since -= MONTH;
            let enough = sqlx::query!(
                r#"SELECT julianday(?1) >= ?2 AS "is_old!: bool",
                          (SELECT COUNT(*) FROM (
                             SELECT 1 FROM runs r INDEXED BY runs_by_end
                             WHERE ended_at IS NOT NULL
                               AND julianday(ended_at) > julianday(?1) AND julianday(ended_at) <= julianday(?3)
                               AND EXISTS (SELECT 1 FROM shown WHERE run_id = r.id AND kind = 'memory')
                               AND (SELECT role = 'user' AND NOT hidden FROM messages
                                    WHERE run_id = r.id ORDER BY id LIMIT 1)
                             LIMIT ?4)) >= ?4 AS "is_enough!: bool""#,
                since,
                oldest,
                to,
                FEWEST_MESSAGES
            );
            let month = enough.fetch_one(&self.pool).await?;
            if !month.is_old {
                return Ok(false);
            }
            left -= u32::from(month.is_enough);
        }
        let mut tx = self.write().await?;
        let next = sqlx::query_scalar!(
            r#"WITH RECURSIVE stands_for_stated(id) AS (
                 SELECT replaced_by FROM memories WHERE stated AND replaced_by IS NOT NULL
                 UNION SELECT n.replaced_by FROM stands_for_stated s JOIN memories n ON n.id = s.id
                   WHERE n.replaced_by IS NOT NULL)
               SELECT id AS "id!" FROM memories m
               WHERE state = 'active' AND NOT stated AND id NOT IN (SELECT id FROM stands_for_stated)
                 AND NOT EXISTS (SELECT 1 FROM changed c JOIN acts a ON a.change_id = c.change_id
                                 WHERE c.kind = 'memory' AND c.item = m.id AND a.measured ->> 'unused_days' IS NOT NULL)
                 AND julianday(created_at) <= julianday(?1)
                 AND (recalled_at IS NULL OR julianday(recalled_at) <= julianday(?1))
                 AND NOT EXISTS (SELECT 1 FROM shown s INDEXED BY shown_item CROSS JOIN runs r ON r.id = s.run_id
                                 WHERE s.kind = 'memory' AND s.item = m.id AND julianday(r.created_at) > julianday(?1))
                 AND NOT EXISTS (SELECT 1 FROM changed c CROSS JOIN changes h ON h.id = c.change_id
                                 WHERE c.kind = 'memory' AND c.item = m.id AND julianday(h.created_at) > julianday(?1))
               ORDER BY id LIMIT 1"#,
            since
        );
        let Some(memory) = next.fetch_optional(&mut *tx).await? else { return Ok(false) };
        let Some(gone) = retired(&mut tx, memory).await? else { return Ok(false) };
        let measured = json!({"unused_days": (now - since).whole_days()});
        let act = NewAct { of: Loop::Memories, item: Some(memory), act: Act::Retire, measured: &measured };
        acts::save(&mut tx, act, Some((What::Deleted, &[gone])), now).await?;
        tx.commit().await?;
        tracing::info!(memory, "a memory that nothing has used for long is retired");
        self.nudge_librarian();
        Ok(true)
    }

    /// Notes that a run has found them by looking for them.
    pub(crate) async fn note_recalled(&self, memories: &[i64], now: OffsetDateTime) -> Result<(), Error> {
        if memories.is_empty() {
            return Ok(());
        }
        let (memories, now) = (Json(memories), now.to_offset(UtcOffset::UTC));
        sqlx::query!("UPDATE memories SET recalled_at = ? WHERE id IN (SELECT value FROM json_each(?))", now, memories)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Those of these that were retired because nothing had used them. That one of them is still out of use for this says
    /// [`Store::retired_among`].
    pub async fn unused_among(&self, memories: &[i64]) -> Result<Vec<i64>, Error> {
        let memories = Json(memories);
        Ok(sqlx::query_scalar!(
            r#"SELECT c.item AS "item!" FROM json_each(?) w CROSS JOIN changed c ON c.kind = 'memory' AND c.item = w.value
               JOIN acts a ON a.change_id = c.change_id
               WHERE a.measured ->> 'unused_days' IS NOT NULL
                 AND c.change_id = (SELECT MAX(change_id) FROM changed WHERE kind = 'memory' AND item = c.item)"#,
            memories
        )
        .fetch_all(&self.pool)
        .await?)
    }
}

/// In the transaction that saves what became of the two.
pub(super) async fn set_asked(db: &mut SqliteConnection, one: i64, other: i64) -> Result<(), Error> {
    let (one, other) = (one.min(other), one.max(other));
    sqlx::query!(
        "INSERT INTO asked_pairs (one, other, done) VALUES (?, ?, 1) ON CONFLICT (one, other) DO UPDATE SET done = 1",
        one,
        other
    )
    .execute(db)
    .await?;
    Ok(())
}
