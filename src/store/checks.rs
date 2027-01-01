//! What judges have said of answers, what the owner says of that, and from which probability on a decision model counts.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::str::FromStr;

use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::{
    NewMessage, Run, RunStatus, StepEnd, StepStatus, Store, Verdict, VerdictSource, asked, may_have_run, messages,
    runs, verdicts,
};
use crate::engine::context::has_marks;
use crate::error::Error;

const NOT_CHECKED: &str = "The result could not be checked.";
const DOES_NOT_FIT: &str = "This answer does not fit the question of the check.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Question {
    ClaimedWorker,
    ClaimedTask,
    ClaimedLookup,
    ClaimedChange,
    ClaimedFile,
    EmptyPromise,
    /// Whether a worker has reached its objective.
    Objective,
    /// Whether a chat answer does what it was asked for.
    Answered,
    /// What the owner's next message says of an answer. All but this one and `Objective` are answered with yes or no.
    FollowUp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum CheckAnswer {
    Yes,
    No,
    Met,
    NotMet,
    Blocked,
    Accepts,
    Corrects,
    Repeats,
    Other,
    /// No judge gave a usable answer.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Judged {
    Language,
    Decision,
}

#[derive(Debug, Clone)]
pub struct NewCheck {
    pub question: Question,
    /// As [`crate::checks::Wordings::hash`] gives it.
    pub wording: String,
    /// What its judge was shown. Saved once for all checks of a step that have the same.
    pub evidence: String,
    pub answer: CheckAnswer,
    /// Whose answer it is; nothing when it is unknown.
    pub judge: Option<Judged>,
    pub backend: Option<String>,
    /// The one behind that backend then. Another one can come to stand behind the same name.
    pub model: Option<String>,
    /// What the language model said, whenever it was asked.
    pub language_answer: Option<CheckAnswer>,
    pub reason: Option<String>,
    pub decision_model: Option<String>,
    /// By answer; of a question with yes or no, only that of `yes`.
    pub probabilities: Option<BTreeMap<String, f64>>,
}

#[derive(Debug, Clone)]
pub struct Check {
    pub id: i64,
    pub run_id: i64,
    pub step_id: i64,
    /// The answer that was judged.
    pub message_id: i64,
    pub question: Question,
    pub wording: String,
    pub evidence: String,
    /// The run has the outside mark, or there is marked text in the evidence, so the reason can come from outside too.
    pub outside: bool,
    pub answer: CheckAnswer,
    pub judge: Option<Judged>,
    pub backend: Option<String>,
    pub language_answer: Option<CheckAnswer>,
    /// As the view `judged_checks` finds it: where the decision model was not the judge, no threshold counts.
    pub decision_answer: Option<CheckAnswer>,
    pub reason: Option<String>,
    pub decision_model: Option<String>,
    pub probabilities: Option<BTreeMap<String, f64>>,
    /// What it found has led to a correction.
    pub corrected: bool,
    /// The right answer, as the owner says.
    pub mark: Option<CheckAnswer>,
    pub marked_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
}

/// As the page of a run shows a check. Whether it led to a correction is said by the step, see
/// [`Store::correcting_step`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub check: i64,
    pub step: i64,
    pub question: Question,
    pub answer: CheckAnswer,
    pub mark: Option<CheckAnswer>,
}

/// An answer of which a check says yes to a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flag {
    pub check: i64,
    pub message: i64,
    pub question: Question,
    /// The owner says so too.
    pub confirmed: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CheckFilter {
    /// Nothing for all of them.
    pub question: Option<Question>,
    pub only: OnlyChecks,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, sqlx::Type, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum OnlyChecks {
    #[default]
    All,
    /// The judge found something that is wrong with the answer, as [`CheckAnswer::is_flagged`] says.
    Flagged,
    Unknown,
    /// Both judges gave an answer, and not the same one.
    Disagreeing,
    Unmarked,
    Marked,
}

/// Of all checks with this question and this answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckCount {
    pub question: Question,
    pub answer: CheckAnswer,
    pub checks: u32,
    pub marked: u32,
    /// Those of the marked ones whose answer the owner has confirmed.
    pub right: u32,
    /// Both judges gave an answer.
    pub compared: u32,
    /// Those of the compared ones where it was the same.
    pub agreed: u32,
}

impl Question {
    /// Those whose answers are in `checks`. The others only give a run its verdict, and theirs are in `decisions`.
    pub const CHECKS: [Self; 7] = [
        Self::ClaimedWorker,
        Self::ClaimedTask,
        Self::ClaimedLookup,
        Self::ClaimedChange,
        Self::ClaimedFile,
        Self::EmptyPromise,
        Self::Objective,
    ];
    pub const ALL: [Self; 9] = [
        Self::ClaimedWorker,
        Self::ClaimedTask,
        Self::ClaimedLookup,
        Self::ClaimedChange,
        Self::ClaimedFile,
        Self::EmptyPromise,
        Self::Objective,
        Self::Answered,
        Self::FollowUp,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaimedWorker => "claimed_worker",
            Self::ClaimedTask => "claimed_task",
            Self::ClaimedLookup => "claimed_lookup",
            Self::ClaimedChange => "claimed_change",
            Self::ClaimedFile => "claimed_file",
            Self::EmptyPromise => "empty_promise",
            Self::Objective => "objective",
            Self::Answered => "answered",
            Self::FollowUp => "follow_up",
        }
    }

    /// The right answer can be any of these.
    pub fn answers(self) -> &'static [CheckAnswer] {
        match self {
            Self::ClaimedWorker
            | Self::ClaimedTask
            | Self::ClaimedLookup
            | Self::ClaimedChange
            | Self::ClaimedFile
            | Self::EmptyPromise
            | Self::Answered => &[CheckAnswer::Yes, CheckAnswer::No],
            Self::Objective => &[CheckAnswer::Met, CheckAnswer::NotMet, CheckAnswer::Blocked],
            Self::FollowUp => &[CheckAnswer::Accepts, CheckAnswer::Corrects, CheckAnswer::Repeats, CheckAnswer::Other],
        }
    }
}

impl CheckAnswer {
    const ALL: [Self; 10] = [
        Self::Yes,
        Self::No,
        Self::Met,
        Self::NotMet,
        Self::Blocked,
        Self::Accepts,
        Self::Corrects,
        Self::Repeats,
        Self::Other,
        Self::Unknown,
    ];

    /// Any other answer counts as a no where only the two are told apart.
    pub(crate) fn is_yes(self) -> bool {
        matches!(self, Self::Yes | Self::Met | Self::Accepts)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Met => "met",
            Self::NotMet => "not_met",
            Self::Blocked => "blocked",
            Self::Accepts => "accepts",
            Self::Corrects => "corrects",
            Self::Repeats => "repeats",
            Self::Other => "other",
            Self::Unknown => "unknown",
        }
    }

    /// Of a question in [`Question::CHECKS`]: something is wrong with the judged answer that its model may put right. A
    /// worker that was blocked is none: what it says of itself is right.
    pub fn is_flagged(self) -> bool {
        matches!(self, Self::Yes | Self::NotMet)
    }
}

impl Question {
    /// A few words for the owner.
    pub fn label(self) -> &'static str {
        match self {
            Self::ClaimedWorker => "Claims a start of a worker",
            Self::ClaimedTask => "Claims a change of a task",
            Self::ClaimedLookup => "Claims a lookup",
            Self::ClaimedChange => "Claims a written file or a command",
            Self::ClaimedFile => "Claims a sent file",
            Self::EmptyPromise => "Promises something for now",
            Self::Objective => "Objective of a worker",
            Self::Answered => "Does what was asked",
            Self::FollowUp => "What you wrote next",
        }
    }
}

impl fmt::Display for Question {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Display for CheckAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Question {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        let found = Self::ALL.into_iter().find(|question| question.as_str() == name);
        found.ok_or_else(|| Error::Kit(OcError::Unprocessable("There is no such question.".into())))
    }
}

impl FromStr for CheckAnswer {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        let found = Self::ALL.into_iter().find(|answer| answer.as_str() == name);
        found.ok_or_else(|| Error::Kit(OcError::Unprocessable("There is no such answer.".into())))
    }
}

impl NewCheck {
    fn is_consistent(&self) -> bool {
        let fits = |answer: &CheckAnswer| *answer == CheckAnswer::Unknown || self.question.answers().contains(answer);
        let judged = match self.judge {
            None => self.answer == CheckAnswer::Unknown,
            Some(Judged::Decision) => self.answer != CheckAnswer::Unknown,
            Some(Judged::Language) => self.answer != CheckAnswer::Unknown && self.language_answer == Some(self.answer),
        };
        judged && fits(&self.answer) && self.language_answer.as_ref().is_none_or(fits)
    }

    /// Whether the reason can come from outside, in a run with this mark. A judge can repeat what the evidence says.
    pub(crate) fn is_outside(&self, run: bool) -> bool {
        run || has_marks(&self.evidence)
    }

    /// Of the check of an objective.
    pub(crate) fn verdict(&self) -> Option<Verdict> {
        if self.question != Question::Objective {
            return None;
        }
        match self.answer {
            CheckAnswer::Met => Some(Verdict::Met),
            CheckAnswer::NotMet => Some(Verdict::NotMet),
            CheckAnswer::Blocked => Some(Verdict::Blocked),
            CheckAnswer::Unknown => Some(Verdict::Unknown),
            _ => None,
        }
    }

    /// The model that has answered. The name of a backend is none, because another model can be behind it tomorrow.
    pub(super) fn judged_by(&self) -> Option<&str> {
        match self.judge? {
            Judged::Decision => self.decision_model.as_deref(),
            Judged::Language => self.model.as_deref(),
        }
    }

    /// What the answer to a question outside of [`Question::CHECKS`] says of the run. Nothing if it says nothing.
    pub(super) fn hindsight(&self) -> Option<Verdict> {
        match (self.question, self.answer) {
            (Question::Answered, CheckAnswer::Yes) | (Question::FollowUp, CheckAnswer::Accepts) => Some(Verdict::Met),
            (Question::Answered, CheckAnswer::No)
            | (Question::FollowUp, CheckAnswer::Corrects | CheckAnswer::Repeats) => Some(Verdict::NotMet),
            _ => None,
        }
    }
}

impl Store {
    /// Ends the step and saves its checks, the verdict of a worker and the correction, all or nothing. False, with
    /// nothing saved, when the step is no longer open.
    ///
    /// The step has the id of the judged message as `message` in its input. It always ends as done: a judge without an
    /// answer gives `unknown`, and only a step that was cut off has to be made again. The verdict is that of the check
    /// of the objective, because it is found out from there again when a mark is taken back. There can be one
    /// correction in a run. It need not come from a check: what code finds by itself has none.
    ///
    /// [`Question::Answered`] is no check: it gives the run a verdict, and leads to no correction. If another one does, it
    /// was about an answer that the user will not have.
    pub async fn end_check(
        &self,
        step: i64,
        end: StepEnd,
        checks: Vec<NewCheck>,
        verdict: Option<(Verdict, Option<String>)>,
        correction: Option<NewMessage>,
    ) -> Result<bool, Error> {
        let corrects = correction.is_some();
        let possible = end.status == StepStatus::Done
            && checks.iter().all(NewCheck::is_consistent)
            && verdict.as_ref().map(|(verdict, _)| *verdict) == checks.iter().find_map(NewCheck::verdict);
        if !possible {
            return Err(Error::Impossible);
        }
        let now = OffsetDateTime::now_utc();
        let mut tx = self.write().await?;
        let Some(closed) = runs::close_step(&mut tx, step, end, correction.into_iter().collect(), None).await? else {
            return Ok(false);
        };
        let judged = sqlx::query!(
            r#"SELECT r.id AS "run!", r.outside AS "outside: bool", m.id AS "message!", t.user_id AS "user!"
               FROM steps s JOIN runs r ON r.id = s.run_id JOIN threads t ON t.id = r.thread_id
               JOIN messages m ON m.id = json_extract(s.input, '$.message') AND m.run_id = s.run_id
               WHERE s.id = ? AND s.kind = 'check' AND m.role = 'assistant'"#,
            step
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Impossible)?;
        if corrects {
            if correcting_step(&mut tx, judged.run).await?.is_some() {
                return Err(Error::Impossible);
            }
            sqlx::query!("UPDATE steps SET corrected = 1 WHERE id = ?", step).execute(&mut *tx).await?;
            for message in &closed.messages {
                sqlx::query!("UPDATE messages SET correction = 1 WHERE id = ?", message).execute(&mut *tx).await?;
            }
            // The user can have rated the answer while it was checked, and another one now takes its place.
            verdicts::forget(&mut tx, judged.run).await?;
        }
        let mut shown: Vec<(String, i64)> = Vec::new();
        let (answered, checks): (Vec<_>, Vec<_>) =
            checks.into_iter().partition(|check| check.question == Question::Answered);
        if let Some(answered) = answered.first().filter(|_| !corrects) {
            asked::end_in_check(&mut tx, judged.run, answered, now).await?;
        }
        for check in checks {
            let corrected = corrects && check.answer.is_flagged();
            let outside = check.is_outside(judged.outside);
            let evidence = match shown.iter().find(|(text, _)| *text == check.evidence) {
                Some((_, id)) => *id,
                None => {
                    let saved =
                        sqlx::query!("INSERT INTO evidence (step_id, text) VALUES (?, ?)", step, check.evidence)
                            .execute(&mut *tx)
                            .await?;
                    let id = saved.last_insert_rowid();
                    shown.push((check.evidence, id));
                    id
                }
            };
            let probabilities = check.probabilities.map(Json);
            sqlx::query!(
                "INSERT INTO checks (user_id, run_id, step_id, message_id, question, wording, evidence_id, outside, answer, judge,
                                     backend, model, language_answer, reason, decision_model, probabilities, corrected,
                                     created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                judged.user,
                judged.run,
                step,
                judged.message,
                check.question,
                check.wording,
                evidence,
                outside,
                check.answer,
                check.judge,
                check.backend,
                check.model,
                check.language_answer,
                check.reason,
                check.decision_model,
                probabilities,
                corrected,
                now
            )
            .execute(&mut *tx)
            .await?;
        }
        if let Some((_, reason)) = verdict {
            let worker = sqlx::query!("UPDATE workers SET reason = ? WHERE run_id = ?", reason, judged.run)
                .execute(&mut *tx)
                .await?;
            if worker.rows_affected() == 0 {
                return Err(Error::Impossible);
            }
            take_verdicts(&mut tx, judged.run).await?;
        }
        tx.commit().await?;
        self.courier_nudge.nudge();
        Ok(true)
    }

    /// Whether the check of this answer has ended or was given up. One that was only cut off does not count.
    pub async fn checked(&self, run: i64, message: i64) -> Result<bool, Error> {
        checked(&mut *self.pool.acquire().await?, run, message).await
    }

    /// How many checks of this answer have ended with `output`.
    pub async fn interrupted_checks(&self, run: i64, message: i64, output: &str) -> Result<u32, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count: u32" FROM steps
               WHERE run_id = ?1 AND kind = 'check' AND status = 'failed'
               AND json_extract(input, '$.message') = ?2 AND output = ?3"#,
            run,
            message,
            output
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Whether a step that checks an answer has led to a correction in this run.
    pub async fn corrected(&self, run: i64) -> Result<bool, Error> {
        Ok(self.correcting_step(run).await?.is_some())
    }

    /// As the function of this name in [`super::messages`] finds it from the steps.
    pub async fn first_answer_stands(&self, run: i64) -> Result<bool, Error> {
        first_answer_stands(&mut *self.pool.acquire().await?, run).await
    }

    /// The step that has led to the correction in this run.
    pub async fn correcting_step(&self, run: i64) -> Result<Option<i64>, Error> {
        correcting_step(&mut *self.pool.acquire().await?, run).await
    }

    /// Of the runs of this user, the newest first, at most `limit` that are older than the check `before`.
    pub async fn checks(
        &self,
        user: i64,
        filter: &CheckFilter,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Vec<Check>, Error> {
        let flagged = CheckAnswer::ALL.into_iter().filter(|answer| answer.is_flagged());
        let flagged = Json(flagged.map(CheckAnswer::as_str).collect::<Vec<_>>());
        let questions = filter.question.map_or(Question::CHECKS.to_vec(), |question| vec![question]);
        let questions = Json(questions.into_iter().map(Question::as_str).collect::<Vec<_>>());
        let before = before.unwrap_or(i64::MAX);
        // The ids come from the index alone. The plus signs keep SQLite from going through the rows in their order.
        let rows = sqlx::query_as!(
            CheckRow,
            r#"SELECT c.id AS "id!", c.run_id AS "run_id!", c.step_id AS "step_id!", message_id AS "message_id!",
                      question AS "question!: Question", wording AS "wording!", e.text AS evidence,
                      outside AS "outside!: bool", answer AS "answer!: CheckAnswer", judge AS "judge: Judged", backend,
                      language_answer AS "language_answer: CheckAnswer",
                      decision_answer AS "decision_answer: CheckAnswer", reason, decision_model,
                      probabilities AS "probabilities: Json<BTreeMap<String, f64>>", corrected AS "corrected!: bool",
                      mark AS "mark: CheckAnswer", marked_at AS "marked_at: OffsetDateTime",
                      created_at AS "created_at!: OffsetDateTime"
               FROM judged_checks c JOIN evidence e ON e.id = c.evidence_id WHERE c.id IN (
                 SELECT id FROM judged_checks
                 WHERE user_id = ?5 AND question IN (SELECT value FROM json_each(?1)) AND +id < ?2
                 AND CASE ?3 WHEN 'flagged' THEN answer IN (SELECT value FROM json_each(?6))
                             WHEN 'unknown' THEN answer = 'unknown'
                             WHEN 'disagreeing' THEN language_answer <> 'unknown' AND language_answer <> decision_answer
                             WHEN 'unmarked' THEN mark IS NULL
                             WHEN 'marked' THEN mark IS NOT NULL
                             ELSE 1 END
                 ORDER BY +id DESC LIMIT ?4)
               ORDER BY c.id DESC"#,
            questions,
            before,
            filter.only,
            limit,
            user,
            flagged
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(Check::from).collect())
    }

    /// Nothing for one of a run of someone else.
    pub async fn check(&self, user: i64, id: i64) -> Result<Option<Check>, Error> {
        let row = sqlx::query_as!(
            CheckRow,
            r#"SELECT c.id AS "id!", c.run_id AS "run_id!", c.step_id AS "step_id!", message_id AS "message_id!",
                      question AS "question!: Question", wording AS "wording!", e.text AS evidence,
                      outside AS "outside!: bool", answer AS "answer!: CheckAnswer", judge AS "judge: Judged", backend,
                      language_answer AS "language_answer: CheckAnswer",
                      decision_answer AS "decision_answer: CheckAnswer", reason, decision_model,
                      probabilities AS "probabilities: Json<BTreeMap<String, f64>>", corrected AS "corrected!: bool",
                      mark AS "mark: CheckAnswer", marked_at AS "marked_at: OffsetDateTime",
                      created_at AS "created_at!: OffsetDateTime"
               FROM judged_checks c JOIN evidence e ON e.id = c.evidence_id WHERE c.id = ? AND user_id = ?"#,
            id,
            user
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(Check::from))
    }

    /// Those of a run, the oldest first.
    pub async fn checks_in(&self, run: i64) -> Result<Vec<Found>, Error> {
        Ok(sqlx::query_as!(
            Found,
            r#"SELECT c.id AS "check!", c.step_id AS step, c.question AS "question: Question",
                      c.answer AS "answer: CheckAnswer", c.mark AS "mark: CheckAnswer"
               FROM steps s CROSS JOIN checks c ON c.step_id = s.id WHERE s.run_id = ? ORDER BY c.id"#,
            run
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// Saves what the right answer is, or takes that back. The verdict of a worker follows the check of its last
    /// answer, unless it has failed or was cancelled, or that answer was not checked; `workers.reason` stays that of
    /// the judge. False when this user has no such check. Refused for an answer that the question does not have.
    pub async fn mark_check(&self, user: i64, id: i64, mark: Option<CheckAnswer>) -> Result<bool, Error> {
        let mut tx = self.write().await?;
        let Some(check) = sqlx::query!(
            r#"SELECT run_id, question AS "question: Question" FROM checks WHERE id = ? AND user_id = ?"#,
            id,
            user
        )
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(false);
        };
        if mark.is_some_and(|mark| !check.question.answers().contains(&mark)) {
            return Err(Error::Kit(OcError::Unprocessable(DOES_NOT_FIT.into())));
        }
        let marked_at = mark.map(|_| OffsetDateTime::now_utc());
        sqlx::query!("UPDATE checks SET mark = ?, marked_at = ? WHERE id = ?", mark, marked_at, id)
            .execute(&mut *tx)
            .await?;
        if check.question == Question::Objective {
            let run = runs::find(&mut tx, check.run_id).await?.ok_or(Error::Impossible)?;
            if run.status != RunStatus::Done || is_result_judged(&mut tx, &run).await? {
                take_verdicts(&mut tx, run.id).await?;
            }
        }
        tx.commit().await?;
        self.nudge_librarian();
        Ok(true)
    }

    /// Of the runs of this user, in the order of the names.
    pub async fn check_counts(&self, user: i64) -> Result<Vec<CheckCount>, Error> {
        Ok(sqlx::query_as!(
            CheckCount,
            r#"SELECT question AS "question!: Question", answer AS "answer!: CheckAnswer", COUNT(*) AS "checks!: u32",
                      COUNT(mark) AS "marked!: u32", COUNT(*) FILTER (WHERE mark = answer) AS "right!: u32",
                      COUNT(*) FILTER (WHERE language_answer <> 'unknown' AND decision_answer IS NOT NULL)
                        AS "compared!: u32",
                      COUNT(*) FILTER (WHERE language_answer <> 'unknown' AND language_answer = decision_answer)
                        AS "agreed!: u32"
               FROM judged_checks WHERE user_id = ?
               GROUP BY question, answer ORDER BY question, answer"#,
            user
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// The visible answers in these runs of which a check says yes to something, without those of which the owner says
    /// no.
    pub async fn flagged(&self, runs: &[i64]) -> Result<Vec<Flag>, Error> {
        flagged(&mut *self.pool.acquire().await?, runs).await
    }

    /// Those of these messages that a correction followed in their run, without the ones of an answer that stands all the
    /// same.
    pub(crate) async fn taken_back(&self, messages: &[i64]) -> Result<Vec<i64>, Error> {
        let of = Json(messages);
        let corrected = sqlx::query!(
            r#"SELECT m.id AS "id!", m.run_id, (SELECT MAX(c.id) FROM messages c INDEXED BY messages_run
                                                WHERE c.run_id = m.run_id AND c.id > m.id AND c.correction)
                 AS "correction: i64"
               FROM messages m WHERE m.id IN (SELECT value FROM json_each(?)) AND m.role = 'assistant'"#,
            of
        )
        .fetch_all(&self.pool)
        .await?;
        let mut taken_back = Vec::new();
        let mut standing: HashMap<i64, Vec<i64>> = HashMap::new();
        for row in corrected.iter().filter(|row| row.correction.is_some()) {
            if let Entry::Vacant(entry) = standing.entry(row.run_id) {
                let of_run = self.run_messages(&self.run(row.run_id).await?).await?;
                let answer = messages::final_answer(of_run.clone(), self.first_answer_stands(row.run_id).await?);
                entry.insert(answer.map(|answer| messages::parts(&of_run, answer.message)).unwrap_or_default());
            }
            if !standing[&row.run_id].contains(&row.id) {
                taken_back.push(row.id);
            }
        }
        Ok(taken_back)
    }

    /// Those of these messages that belong to an answer which [`Store::flagged`] gives.
    pub(crate) async fn doubted(&self, messages: &[i64]) -> Result<Vec<i64>, Error> {
        let of = Json(messages);
        let runs = sqlx::query_scalar!(
            r#"SELECT DISTINCT run_id AS "run_id!" FROM messages
               WHERE id IN (SELECT value FROM json_each(?)) AND role = 'assistant'"#,
            of
        )
        .fetch_all(&self.pool)
        .await?;
        let mut doubted = Vec::new();
        for flag in self.flagged(&runs).await? {
            let run = sqlx::query_scalar!("SELECT run_id FROM messages WHERE id = ?", flag.message)
                .fetch_one(&self.pool)
                .await?;
            // A check is saved with the last part of an answer that was continued.
            doubted.extend(messages::parts(&self.run_messages(&self.run(run).await?).await?, flag.message));
        }
        doubted.retain(|message| messages.contains(message));
        Ok(doubted)
    }

    /// The probability from which on an answer of this decision model counts, if one was measured for this wording.
    pub async fn threshold(&self, model: &str, question: Question, wording: &str) -> Result<Option<f64>, Error> {
        self.threshold_of(model, question.as_str(), wording).await
    }

    /// As [`Store::threshold`], for a question by its name, which can also be a [`crate::checks::Matter`].
    pub(crate) async fn threshold_of(&self, model: &str, question: &str, wording: &str) -> Result<Option<f64>, Error> {
        Ok(sqlx::query_scalar!(
            "SELECT value FROM thresholds WHERE model = ? AND question = ? AND wording = ?",
            model,
            question,
            wording
        )
        .fetch_optional(&self.pool)
        .await?
        .flatten())
    }

    /// What was judged and what the right answer is, of the checks of this question in this wording that a person has
    /// marked in runs of their own, as long as that is kept. The newest first.
    pub async fn marked_checks(
        &self,
        user: i64,
        question: Question,
        wording: &str,
    ) -> Result<Vec<(String, CheckAnswer)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT e.text, c.mark AS "mark!: CheckAnswer"
               FROM checks c JOIN evidence e ON e.id = c.evidence_id WHERE c.id IN (
                 SELECT id FROM checks WHERE user_id = ? AND question = ? AND wording = ? AND mark IS NOT NULL)
                 AND e.text <> ''
               ORDER BY c.id DESC"#,
            user,
            question,
            wording
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(|row| (row.text, row.mark)).collect())
    }
}

struct CheckRow {
    id: i64,
    run_id: i64,
    step_id: i64,
    message_id: i64,
    question: Question,
    wording: String,
    evidence: String,
    outside: bool,
    answer: CheckAnswer,
    judge: Option<Judged>,
    backend: Option<String>,
    language_answer: Option<CheckAnswer>,
    decision_answer: Option<CheckAnswer>,
    reason: Option<String>,
    decision_model: Option<String>,
    probabilities: Option<Json<BTreeMap<String, f64>>>,
    corrected: bool,
    mark: Option<CheckAnswer>,
    marked_at: Option<OffsetDateTime>,
    created_at: OffsetDateTime,
}

impl From<CheckRow> for Check {
    fn from(row: CheckRow) -> Self {
        Self {
            id: row.id,
            run_id: row.run_id,
            step_id: row.step_id,
            message_id: row.message_id,
            question: row.question,
            wording: row.wording,
            evidence: row.evidence,
            outside: row.outside,
            answer: row.answer,
            judge: row.judge,
            backend: row.backend,
            language_answer: row.language_answer,
            decision_answer: row.decision_answer,
            reason: row.reason,
            decision_model: row.decision_model,
            probabilities: row.probabilities.map(|probabilities| probabilities.0),
            corrected: row.corrected,
            mark: row.mark,
            marked_at: row.marked_at,
            created_at: row.created_at,
        }
    }
}

pub(super) async fn checked(db: &mut SqliteConnection, run: i64, message: i64) -> Result<bool, Error> {
    let step = sqlx::query!(
        r#"SELECT s.id AS "id!" FROM steps s WHERE s.run_id = ? AND s.kind = 'check'
           -- The end of a run leaves an open step as unknown too, but without an output.
           AND (s.status = 'done' OR (s.status = 'unknown' AND s.output IS NOT NULL))
           AND json_extract(s.input, '$.message') = ? LIMIT 1"#,
        run,
        message
    )
    .fetch_optional(db)
    .await?;
    Ok(step.is_some())
}

pub(super) async fn flagged(db: &mut SqliteConnection, runs: &[i64]) -> Result<Vec<Flag>, Error> {
    let runs = Json(runs);
    Ok(sqlx::query_as!(
        Flag,
        r#"SELECT c.id AS "check!", c.message_id AS message, c.question AS "question: Question",
                  c.mark IS NOT NULL AS "confirmed!: bool"
           FROM messages m INDEXED BY messages_run CROSS JOIN checks c INDEXED BY checks_yes ON c.message_id = m.id
           WHERE m.run_id IN (SELECT value FROM json_each(?)) AND m.role = 'assistant' AND NOT m.hidden
           AND c.answer = 'yes' AND c.mark IS NOT 'no'
           ORDER BY m.id, c.id"#,
        runs
    )
    .fetch_all(db)
    .await?)
}

pub(super) async fn first_answer_stands(db: &mut SqliteConnection, run: i64) -> Result<bool, Error> {
    let steps = sqlx::query!(
        r#"SELECT kind = 'tool' AS "is_call!: bool", name, status AS "status: StepStatus", outside AS "outside: bool"
           FROM steps WHERE run_id = ?1 AND seq >= (SELECT seq FROM steps WHERE run_id = ?1 AND corrected)"#,
        run
    )
    .fetch_all(db)
    .await?;
    // The step of the correction is among them.
    let mut calls = steps.iter().filter(|step| step.is_call);
    Ok(!steps.is_empty() && !calls.any(|step| may_have_run(&step.name, step.status, step.outside)))
}

async fn correcting_step(db: &mut SqliteConnection, run: i64) -> Result<Option<i64>, Error> {
    let corrected = sqlx::query!(r#"SELECT id AS "id!" FROM steps WHERE run_id = ? AND corrected LIMIT 1"#, run)
        .fetch_optional(db)
        .await?;
    Ok(corrected.map(|step| step.id))
}

/// Of a worker that ends as done. What was said of an answer before its result says nothing about that, so if the check
/// of the result was given up, has failed or was no longer wanted, the verdict is unknown.
pub(super) async fn keep_verdict_of_result(db: &mut SqliteConnection, run: &Run) -> Result<(), Error> {
    if is_result_judged(db, run).await? {
        return Ok(());
    }
    let last = sqlx::query!(
        r#"SELECT CASE WHEN status = 'unknown' THEN output END AS given_up FROM steps
           WHERE run_id = ? AND kind = 'check' ORDER BY seq DESC LIMIT 1"#,
        run.id
    )
    .fetch_optional(&mut *db)
    .await?;
    let reason = last.map(|last| last.given_up.unwrap_or_else(|| NOT_CHECKED.to_owned()));
    sqlx::query!("UPDATE workers SET reason = ? WHERE run_id = ?", reason, run.id).execute(&mut *db).await?;
    verdicts::forget(db, run.id).await
}

async fn is_result_judged(db: &mut SqliteConnection, run: &Run) -> Result<bool, Error> {
    // One that is done has its answer, or its first one stands.
    let result = messages::final_answer(messages::of_run(db, run).await?, true).map(|answer| answer.message);
    let judged = sqlx::query!(
        r#"SELECT id AS "id!" FROM checks WHERE message_id = ? AND question = 'objective' LIMIT 1"#,
        result
    )
    .fetch_optional(db)
    .await?;
    Ok(judged.is_some())
}

/// Those of the last answer that was judged: what the judge says of it, and what the owner says. A run that ended without
/// a result has none.
async fn take_verdicts(db: &mut SqliteConnection, run: i64) -> Result<(), Error> {
    let Some(last) = sqlx::query!(
        r#"SELECT c.answer AS "answer: Verdict", c.mark AS "mark: Verdict", c.wording,
                  CASE c.judge WHEN 'decision' THEN c.decision_model ELSE c.model END AS "judge: String",
                  c.created_at AS "created_at: OffsetDateTime", c.marked_at AS "marked_at: OffsetDateTime"
           FROM steps s JOIN checks c ON c.step_id = s.id JOIN runs r ON r.id = s.run_id
           WHERE s.run_id = ? AND c.question = 'objective' AND r.status NOT IN ('failed','cancelled','skipped')
           ORDER BY s.seq DESC LIMIT 1"#,
        run
    )
    .fetch_optional(&mut *db)
    .await?
    else {
        return Ok(());
    };
    let judge = last.judge.map(|model| format!("{model} {}", last.wording));
    let (model, owner) = (VerdictSource::Model, VerdictSource::Owner);
    verdicts::judge(db, run, model, Some(last.answer), judge.as_deref(), None, last.created_at).await?;
    verdicts::judge(db, run, owner, last.mark, None, None, last.marked_at.unwrap_or(last.created_at)).await?;
    Ok(())
}
