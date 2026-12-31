//! Which nights the housekeeping has done.

use time::{OffsetDateTime, UtcOffset};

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
            "INSERT INTO nights (day, job) VALUES (?, ?) ON CONFLICT (day) DO UPDATE SET job = excluded.job",
            day,
            job
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Has the night done again from this part on, if it is done. One that is under way goes on where it is.
    pub(crate) async fn reopen_night(&self, day: &str, job: &str) -> Result<(), Error> {
        sqlx::query!("UPDATE nights SET job = ?, ended_at = NULL WHERE day = ? AND ended_at IS NOT NULL", job, day)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub(crate) async fn end_night(&self, day: &str, now: OffsetDateTime) -> Result<(), Error> {
        let now = now.to_offset(UtcOffset::UTC);
        sqlx::query!("UPDATE nights SET ended_at = ? WHERE day = ?", now, day).execute(&self.pool).await?;
        Ok(())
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
