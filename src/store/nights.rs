//! Which nights the housekeeping has done.

use time::{Duration, OffsetDateTime, UtcOffset};

use super::Store;
use crate::error::Error;

/// How far the housekeeping of a night has come.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Night {
    NotBegun,
    /// The name of the part that comes next.
    At(String),
    Done,
}

impl Store {
    /// `day` is the date on which the night begins, such as `2026-12-31`.
    pub(crate) async fn night(&self, day: &str) -> Result<Night, Error> {
        let row = sqlx::query!("SELECT job, ended_at FROM nights WHERE day = ?", day);
        Ok(match row.fetch_optional(&self.pool).await? {
            None => Night::NotBegun,
            Some(row) if row.ended_at.is_some() => Night::Done,
            Some(row) => Night::At(row.job),
        })
    }

    pub(crate) async fn night_at(&self, day: &str, job: &str) -> Result<(), Error> {
        sqlx::query!(
            "INSERT INTO nights (day, job, done) VALUES (?, ?, '{}') ON CONFLICT (day) DO UPDATE SET job = excluded.job",
            day,
            job
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Adds to what the night has done of this part, which the owner is shown.
    pub(crate) async fn note_night(&self, day: &str, part: &str, count: u64) -> Result<(), Error> {
        let (path, count) = (format!("$.{part}"), i64::try_from(count).unwrap_or(i64::MAX));
        sqlx::query!(
            "UPDATE nights SET done = json_set(COALESCE(done, '{}'), ?1, COALESCE(json_extract(done, ?1), 0) + ?2) WHERE day = ?3",
            path,
            count,
            day
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Has the night done again from this part on, if it has begun.
    pub(crate) async fn reopen_night(&self, day: &str, job: &str) -> Result<(), Error> {
        sqlx::query!("UPDATE nights SET job = ?, ended_at = NULL WHERE day = ?", job, day).execute(&self.pool).await?;
        Ok(())
    }

    pub(crate) async fn end_night(&self, day: &str, now: OffsetDateTime) -> Result<(), Error> {
        let now = now.to_offset(UtcOffset::UTC);
        sqlx::query!("UPDATE nights SET ended_at = ? WHERE day = ?", now, day).execute(&self.pool).await?;
        Ok(())
    }

    /// Whether the housekeeping has never begun with a night, and Kuang deletes what is too old only since then.
    pub(crate) async fn is_new_to_nights(&self, since: OffsetDateTime) -> Result<bool, Error> {
        let is_new = sqlx::query_scalar!(
            r#"SELECT NOT EXISTS (SELECT 1 FROM nights)
                  AND EXISTS (SELECT 1 FROM cleaning WHERE julianday(since) > julianday(?)) AS "is_new!: bool""#,
            since
        );
        Ok(is_new.fetch_one(&self.pool).await?)
    }

    /// Whether nothing is known of the time from `since` until now although there is something from before: no run that has
    /// ended, and no other night than this one. Then the clock may be wrong. What ended in the last day does not count,
    /// because it went by the same clock.
    pub(crate) async fn has_gap(&self, day: &str, since: OffsetDateTime, now: OffsetDateTime) -> Result<bool, Error> {
        let last_day = now - Duration::days(1);
        let has_gap = sqlx::query_scalar!(
            r#"SELECT (EXISTS (SELECT 1 FROM runs INDEXED BY runs_by_end
                               WHERE ended_at IS NOT NULL AND julianday(ended_at) <= julianday(?2))
                       OR EXISTS (SELECT 1 FROM nights WHERE day <> ?1 AND julianday(ended_at) <= julianday(?2)))
                  AND NOT EXISTS (SELECT 1 FROM runs INDEXED BY runs_by_end
                                  WHERE ended_at IS NOT NULL AND julianday(ended_at) > julianday(?2)
                                    AND julianday(ended_at) <= julianday(?3))
                  AND NOT EXISTS (SELECT 1 FROM nights WHERE day <> ?1 AND julianday(ended_at) > julianday(?2)
                                    AND julianday(ended_at) <= julianday(?4)) AS "has_gap!: bool""#,
            day,
            since,
            last_day,
            now
        );
        Ok(has_gap.fetch_one(&self.pool).await?)
    }

    /// When somebody has last written in a chat, or got the end of an answer, if that was after `since`.
    pub(crate) async fn last_chatted(&self, since: OffsetDateTime) -> Result<Option<OffsetDateTime>, Error> {
        let ended = sqlx::query_scalar!(
            r#"SELECT ended_at AS "at!: OffsetDateTime" FROM runs INDEXED BY runs_full
               WHERE ended_at IS NOT NULL AND emptied_at IS NULL AND kind = 'chat'
                 AND julianday(ended_at) > julianday(?)
               ORDER BY julianday(ended_at) DESC LIMIT 1"#,
            since
        );
        let open = sqlx::query_scalar!(
            r#"SELECT created_at AS "at!: OffsetDateTime" FROM runs INDEXED BY runs_open
               WHERE status IN ('queued','running','waiting') AND kind = 'chat' ORDER BY id DESC LIMIT 1"#
        );
        let last = ended.fetch_optional(&self.pool).await?.max(open.fetch_optional(&self.pool).await?);
        Ok(last.filter(|last| *last > since))
    }
}
