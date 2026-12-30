//! Who has said how a run went. Each source keeps its own verdict, and the one with the most authority counts.

use sqlx::SqliteConnection;
use time::OffsetDateTime;

use super::{RunStatus, Store, Verdict, VerdictSource, runs};
use crate::error::Error;

impl Store {
    /// Saves what this source says of the run, in place of what it said before, and gives the verdict that counts now.
    /// Nothing takes its verdict back, and so does `unknown`: who does not know leaves the word to the next source.
    /// Refused for a run that has failed or was cancelled, unless it is the owner who judges it: it has no result.
    /// `judge` is the model and the hash of the wording, and `message` is the one that a follow-up verdict comes from.
    pub async fn judge_run(
        &self,
        run: i64,
        source: VerdictSource,
        verdict: Option<Verdict>,
        judge: Option<&str>,
        message: Option<i64>,
        now: OffsetDateTime,
    ) -> Result<Verdict, Error> {
        let mut tx = self.write().await?;
        let counts = self::judge(&mut tx, run, source, verdict, judge, message, now).await?;
        tx.commit().await?;
        // A confirmed run can be one to learn from.
        self.nudge_librarian();
        Ok(counts)
    }
}

/// As [`Store::judge_run`], in the transaction of what has led to it.
pub(super) async fn judge(
    db: &mut SqliteConnection,
    run: i64,
    source: VerdictSource,
    verdict: Option<Verdict>,
    judge: Option<&str>,
    message: Option<i64>,
    now: OffsetDateTime,
) -> Result<Verdict, Error> {
    if source == VerdictSource::Owner {
        // So that no thumb takes this away when it goes.
        forget_thumbs(db, run).await?;
    }
    put(db, run, source, verdict, judge, message, now).await
}

/// Of the owner, who goes on having the thumbs that are there.
pub(super) async fn judge_by_thumb(
    db: &mut SqliteConnection,
    run: i64,
    verdict: Option<Verdict>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    put(db, run, VerdictSource::Owner, verdict, None, None, now).await?;
    Ok(())
}

async fn forget_thumbs(db: &mut SqliteConnection, run: i64) -> Result<(), Error> {
    sqlx::query!("DELETE FROM thumbs WHERE run_id = ?", run).execute(db).await?;
    Ok(())
}

async fn put(
    db: &mut SqliteConnection,
    run: i64,
    source: VerdictSource,
    verdict: Option<Verdict>,
    judge: Option<&str>,
    message: Option<i64>,
    now: OffsetDateTime,
) -> Result<Verdict, Error> {
    if source != VerdictSource::Owner {
        let run = runs::find(&mut *db, run).await?.ok_or(Error::Impossible)?;
        if matches!(run.status, RunStatus::Failed | RunStatus::Cancelled | RunStatus::Skipped) {
            return Err(Error::Impossible);
        }
    }
    if let Some(verdict) = verdict.filter(|verdict| *verdict != Verdict::Unknown) {
        sqlx::query!(
            "INSERT OR REPLACE INTO verdicts (run_id, source, verdict, judge, message_id, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
            run,
            source,
            verdict,
            judge,
            message,
            now
        )
        .execute(&mut *db)
        .await?;
    } else {
        sqlx::query!("DELETE FROM verdicts WHERE run_id = ? AND source = ?", run, source).execute(&mut *db).await?;
    }
    take_highest(db, run).await
}

/// Of a run whose answer is no longer the one that was judged.
pub(super) async fn forget(db: &mut SqliteConnection, run: i64) -> Result<(), Error> {
    sqlx::query!("DELETE FROM verdicts WHERE run_id = ?", run).execute(&mut *db).await?;
    forget_thumbs(db, run).await?;
    take_highest(db, run).await?;
    Ok(())
}

async fn take_highest(db: &mut SqliteConnection, run: i64) -> Result<Verdict, Error> {
    let given = sqlx::query!(
        r#"SELECT source AS "source: VerdictSource", verdict AS "verdict: Verdict" FROM verdicts WHERE run_id = ?"#,
        run
    )
    .fetch_all(&mut *db)
    .await?;
    let highest = given.into_iter().min_by_key(|given| given.source);
    let (verdict, source) = highest.map_or((Verdict::Unknown, None), |given| (given.verdict, Some(given.source)));
    let done = sqlx::query!("UPDATE runs SET verdict = ?, verdict_source = ? WHERE id = ?", verdict, source, run)
        .execute(db)
        .await?;
    if done.rows_affected() == 0 {
        return Err(Error::Impossible);
    }
    Ok(verdict)
}
