//! What judges have decided about what Kuang does by itself.

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::Store;
use crate::checks::{Decided, Matter};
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
}

impl About {
    pub(super) fn parts(self) -> (&'static str, Option<i64>, Option<i64>) {
        match self {
            Self::Memory(item) => ("memory", item, None),
            Self::Skill(item) => ("skill", item, None),
            Self::Task(item) => ("task", item, None),
            Self::Pair(first, second) => ("pair", Some(first), Some(second)),
            Self::Run(run) => ("run", Some(run), None),
        }
    }
}

/// An answer until it is saved with what it has decided.
#[derive(Debug, Clone, PartialEq)]
pub struct Judged {
    pub decided: Decided,
    /// As [`crate::checks::Decider::wording`] gives it.
    pub wording: String,
    /// There was no room to show the judge every text from outside.
    pub left_out: bool,
}

impl Judged {
    /// Whether no text from outside has ordered what this is about, so that it needs no mark.
    pub fn clears(&self) -> bool {
        self.decided.matter == Matter::Planted && !self.decided.is_yes() && !self.left_out
    }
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
        save(&mut *self.pool.acquire().await?, judged, about, run, now).await
    }
}

/// To be called in the transaction of what was decided, so that neither is there without the other. `run` is the run in
/// which it was asked.
pub async fn save(
    db: &mut SqliteConnection,
    Judged { decided, wording, left_out }: &Judged,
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
                                left_out, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        left_out,
        now
    )
    .execute(db)
    .await?;
    Ok(())
}
