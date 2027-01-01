//! What judges have decided about what Kuang does by itself, and what they say of how a run went.

use std::collections::BTreeMap;

use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;

use super::{NewCheck, Store};
use crate::checks::{Decided, Matter, likeliest};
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
    /// The answer of a run, and the message that followed it if the question is about that.
    Answer(i64, Option<i64>),
}

impl About {
    pub(super) fn parts(self) -> (&'static str, Option<i64>, Option<i64>) {
        match self {
            Self::Memory(item) => ("memory", item, None),
            Self::Skill(item) => ("skill", item, None),
            Self::Task(item) => ("task", item, None),
            Self::Pair(first, second) => ("pair", Some(first), Some(second)),
            Self::Run(run) => ("run", Some(run), None),
            Self::Answer(run, follow_up) => ("run", Some(run), follow_up),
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
    let row = Row {
        question: decided.matter.as_str(),
        wording,
        judge: &decided.judge,
        probabilities: decided.probabilities.as_ref(),
        answer: &decided.answer,
        left_out: *left_out,
        beside: false,
    };
    insert(db, row, about, run, now).await
}

/// Of a question outside of [`Question::CHECKS`](super::Question::CHECKS), which has an answer. The numbers of the run and,
/// if it is about one, of the message that followed it are kept with it.
pub(super) async fn save_check(
    db: &mut SqliteConnection,
    check: &NewCheck,
    (about, follow_up): (i64, Option<i64>),
    run: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let is_decision = check.judge == Some(super::Judged::Decision);
    let row = Row {
        question: check.question.as_str(),
        wording: &check.wording,
        judge: check.judged_by().ok_or(Error::Impossible)?,
        probabilities: check.probabilities.as_ref().filter(|_| is_decision),
        answer: check.answer.as_str(),
        left_out: false,
        beside: false,
    };
    insert(db, row, About::Answer(about, follow_up), run, now).await
}

/// What the decision model has said to it where the language model has judged.
pub(super) async fn save_beside(
    db: &mut SqliteConnection,
    check: &NewCheck,
    (about, follow_up): (i64, Option<i64>),
    run: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let NewCheck { decision_model: Some(model), probabilities: Some(probabilities), .. } = check else { return Ok(()) };
    let Some(answer) = likeliest(check.question, probabilities) else { return Ok(()) };
    if check.judge == Some(super::Judged::Decision) {
        return Ok(());
    }
    let row = Row {
        question: check.question.as_str(),
        wording: &check.wording,
        judge: model,
        probabilities: Some(probabilities),
        answer: answer.as_str(),
        left_out: false,
        beside: true,
    };
    insert(db, row, About::Answer(about, follow_up), run, now).await
}

struct Row<'a> {
    question: &'a str,
    wording: &'a str,
    judge: &'a str,
    probabilities: Option<&'a BTreeMap<String, f64>>,
    answer: &'a str,
    left_out: bool,
    beside: bool,
}

async fn insert(
    db: &mut SqliteConnection,
    row: Row<'_>,
    about: About,
    run: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let Row { question, wording, judge, probabilities, answer, left_out, beside } = row;
    let (about, item, other) = about.parts();
    let kind = if probabilities.is_some() { "decision" } else { "language" };
    let probabilities = probabilities.map(Json);
    sqlx::query!(
        "INSERT INTO decisions (question, wording, about, item, other, run_id, judge, kind, probabilities, answer,
                                left_out, beside, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        question,
        wording,
        about,
        item,
        other,
        run,
        judge,
        kind,
        probabilities,
        answer,
        left_out,
        beside,
        now
    )
    .execute(db)
    .await?;
    Ok(())
}
