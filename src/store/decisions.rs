//! What judges have decided about what Kuang does by itself.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::Store;
use crate::checks::Decided;
use crate::error::Error;

/// What an answer was about, by its number. Nothing in the place of the number if nothing was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum About {
    Memory(Option<i64>),
    Skill(Option<i64>),
    Task(Option<i64>),
    /// Two memories.
    Pair(i64, i64),
    Run(i64),
    None,
}

impl About {
    fn parts(self) -> (&'static str, Option<i64>, Option<i64>) {
        match self {
            Self::Memory(item) => ("memory", item, None),
            Self::Skill(item) => ("skill", item, None),
            Self::Task(item) => ("task", item, None),
            Self::Pair(first, second) => ("pair", Some(first), Some(second)),
            Self::Run(run) => ("run", Some(run), None),
            Self::None => ("none", None, None),
        }
    }
}

/// An answer until it is saved with what it has decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Judged {
    pub decided: Decided,
    /// As [`crate::checks::Decider::wording`] gives it.
    pub wording: String,
}

impl Store {
    /// Of an answer after which nothing was saved.
    pub async fn save_decision(
        &self,
        judged: &Judged,
        about: About,
        run: Option<i64>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        save(&mut *self.pool.acquire().await?, &judged.decided, &judged.wording, about, run, now).await
    }
}

/// To be called in the transaction of what was decided, so that neither is there without the other. `wording` is as
/// [`crate::checks::Decider::wording`] gives it, and `run` is the run in which it was asked.
pub async fn save(
    db: &mut SqliteConnection,
    decided: &Decided,
    wording: &str,
    about: About,
    run: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let (about, item, other) = about.parts();
    let question = decided.matter.as_str();
    let kind = if decided.probabilities.is_some() { "decision" } else { "language" };
    let probabilities = decided.probabilities.as_ref().map(Json);
    sqlx::query!(
        "INSERT INTO decisions (question, wording, about, item, other, run_id, judge, kind, probabilities, answer,
                                created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        question,
        wording,
        about,
        item,
        other,
        run,
        decided.judge,
        kind,
        probabilities,
        decided.answer,
        now
    )
    .execute(db)
    .await?;
    Ok(())
}
