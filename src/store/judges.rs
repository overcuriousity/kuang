//! How often each judge is right, and from which probability on a yes of the decision model counts.

use std::collections::{BTreeMap, BTreeSet};

use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqliteConnection;
use sqlx::types::Json;
use time::{Duration, OffsetDateTime, UtcOffset};

use super::acts::{self, Loop, NewAct};
use super::changes::{Changed, Kind, NewChange, What, record};
use super::{CheckAnswer, Question, Store, Verdict, VerdictSource};
use crate::checks::{has_threshold, likeliest};
use crate::error::Error;
use crate::evolution::accuracy::{Observation, Tally, Weighed, best_threshold, weighed};
use crate::evolution::odds::Rates;
use crate::evolution::rules::{Act, JUDGE_FEWEST, JUDGE_LAST, JUDGE_REST_HOURS};

/// Runs that are looked at in one transaction.
const RUNS: usize = 50;

/// What the settings and this version say of the judges.
#[derive(Debug, Clone, Default)]
pub(crate) struct Measuring {
    /// The username in `app.owner`. The runs of others teach nothing.
    pub(crate) owner: String,
    /// The hashes of the examples that come with Kuang, by question.
    pub(crate) examples: BTreeMap<&'static str, BTreeSet<String>>,
    /// Those that the owner has written in the configuration. They win.
    pub(crate) thresholds: BTreeMap<String, f64>,
    pub(crate) decision_model: Option<String>,
}

/// A judge that is asked one question in one wording.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Asked {
    /// The model.
    pub(crate) judge: String,
    pub(crate) question: String,
    pub(crate) wording: String,
}

/// Saved as JSON in the log, so a change of its form needs a migration.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Standing {
    /// Without one, the likeliest answer counts.
    value: Option<f64>,
}

/// A threshold as a change has left it.
#[derive(Debug, Clone, PartialEq)]
pub struct Moved {
    pub model: String,
    /// The name of a [`Question`] or of a [`crate::checks::Matter`].
    pub question: String,
    pub before: Option<f64>,
    pub value: Option<f64>,
}

impl Moved {
    /// A sentence for the owner.
    pub fn told(&self) -> String {
        let Self { model, question, before, value } = self;
        let in_words = |value: &Option<f64>| {
            value.map_or_else(|| "its likeliest answer".to_owned(), |value| format!("{:.0}% or more", value * 100.0))
        };
        format!(
            "Of {model}, what counts as yes to {question} is now {}. Before: {}.",
            in_words(value),
            in_words(before)
        )
    }
}

/// What a judge has said in a run where it is known what is right.
struct Known {
    of: Asked,
    observation: Observation,
    created_at: OffsetDateTime,
}

/// The answer that a source with more authority than the judge has given for the run.
struct Higher {
    owner_or_code: Option<bool>,
    any: Option<bool>,
}

impl Store {
    /// How often this judge says yes to what is good and no to what is bad, as far as it was measured.
    pub async fn rates(&self, judge: &str, question: &str, wording: &str) -> Result<Rates, Error> {
        let row = sqlx::query!(
            "SELECT good_accepted, good, bad_caught, bad FROM judge_rates WHERE judge = ? AND question = ? AND wording = ?",
            judge,
            question,
            wording
        );
        let row = row.fetch_optional(&self.pool).await?;
        Ok(row.map_or(Rates::ASSUMED, |row| {
            Tally { good_accepted: row.good_accepted, good: row.good, bad_caught: row.bad_caught, bad: row.bad }.rates()
        }))
    }

    /// Whether it was measured and is wrong so often that the other judge is to be asked.
    pub(crate) async fn is_poor(&self, judge: &str, question: &str, wording: &str) -> Result<bool, Error> {
        Ok(sqlx::query_scalar!(
            r#"SELECT EXISTS (SELECT 1 FROM judge_rates WHERE judge = ? AND question = ? AND wording = ? AND is_poor)
                 AS "is_poor!: bool""#,
            judge,
            question,
            wording
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// The question, the wording and the hash of each example that this judge was asked.
    pub(crate) async fn asked_examples(&self, judge: &str) -> Result<BTreeSet<(String, String, String)>, Error> {
        let rows = sqlx::query!(
            r#"SELECT question, wording, example AS "example!" FROM observations WHERE judge = ? AND example IS NOT NULL"#,
            judge
        );
        let rows = rows.fetch_all(&self.pool).await?;
        Ok(rows.into_iter().map(|row| (row.question, row.wording, row.example)).collect())
    }

    /// Saves what a judge has said to an example, also that this was of no use, so that it is not asked again.
    pub(crate) async fn save_example(
        &self,
        of: &Asked,
        example: &str,
        said: Observation,
        measuring: &Measuring,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let (Asked { judge, question, wording }, Observation { said, probability, truth }) = (of, said);
        let at = now.to_offset(UtcOffset::UTC);
        sqlx::query!(
            "INSERT OR REPLACE INTO observations (judge, question, wording, example, said, probability, truth, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            judge,
            question,
            wording,
            example,
            said,
            probability,
            truth,
            at
        )
        .execute(&mut *tx)
        .await?;
        count(&mut tx, of, measuring, now).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Takes up what sources with more authority have said of runs since the last time. False if there was nothing.
    pub(crate) async fn observe_runs(&self, measuring: &Measuring, now: OffsetDateTime) -> Result<bool, Error> {
        if acts::next_to_weigh(&mut *self.pool.acquire().await?, Loop::Judges).await?.is_none() {
            return Ok(false);
        }
        let mut tx = self.write().await?;
        let mut touched = BTreeSet::new();
        for _ in 0..RUNS {
            let Some(run) = acts::next_to_weigh(&mut tx, Loop::Judges).await? else { break };
            acts::weighed(&mut tx, Loop::Judges, run).await?;
            touched.extend(observe(&mut tx, run, measuring).await?);
        }
        for of in &touched {
            count(&mut tx, of, measuring, now).await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Sets the thresholds of the decision model anew that are due, by what it has said in the last observations, and counts
    /// anew where another threshold has come to count, from the settings or because the owner has undone one. `wordings` are
    /// the present ones.
    pub(crate) async fn set_thresholds(
        &self,
        wordings: &[(&'static str, String)],
        measuring: &Measuring,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        let Some(judge) = &measuring.decision_model else { return Ok(()) };
        let due = now - Duration::hours(JUDGE_REST_HOURS.into());
        let rows = sqlx::query!(
            r#"SELECT r.question, r.wording, r.threshold, t.value AS "value?: f64",
                      r.measured_at IS NULL OR julianday(r.measured_at) <= julianday(?) AS "is_due!: bool"
               FROM judge_rates r LEFT JOIN thresholds t
                 ON t.model = r.judge AND t.question = r.question AND t.wording = r.wording
               WHERE r.judge = ?"#,
            due,
            judge
        );
        for row in rows.fetch_all(&self.pool).await? {
            if !wordings.iter().any(|(question, wording)| *question == row.question && *wording == row.wording) {
                continue;
            }
            let configured = measuring.thresholds.get(&row.question).copied();
            let is_due = row.is_due && configured.is_none() && has_threshold(&row.question);
            if !is_due && configured.or(row.value) == row.threshold {
                continue;
            }
            let of = Asked { judge: judge.clone(), question: row.question, wording: row.wording };
            let mut tx = self.write().await?;
            if is_due {
                set_threshold(&mut tx, &of, measuring, now).await?;
            }
            count(&mut tx, &of, measuring, now).await?;
            tx.commit().await?;
        }
        Ok(())
    }

    /// Takes the place of the one before, by the owner's word. `examples` is on how many it was measured.
    pub async fn save_threshold(
        &self,
        model: &str,
        question: Question,
        wording: &str,
        value: f64,
        examples: u32,
    ) -> Result<(), Error> {
        let mut tx = self.write().await?;
        let of = Asked { judge: model.to_owned(), question: question.to_string(), wording: wording.to_owned() };
        let now = OffsetDateTime::now_utc();
        let (_, changed) = moved(&mut tx, &of, value, examples, now).await?;
        record(&mut tx, NewChange::by_owner(What::Edited, now), &[changed]).await?;
        tx.commit().await?;
        Ok(())
    }

    /// What a change has done to a threshold.
    pub(crate) async fn threshold_after(&self, changed: &Changed) -> Result<Moved, Error> {
        let of = sqlx::query!("SELECT model, question FROM thresholds WHERE id = ?", changed.item);
        let of = of.fetch_one(&self.pool).await?;
        let before = changed.before.as_ref().ok_or(Error::Impossible)?;
        let (before, value) = (read(before)?.value, read(&changed.after)?.value);
        Ok(Moved { model: of.model, question: of.question, before, value })
    }
}

/// Of the judge of a verdict, by the name that it has there. Nothing for the owner and for code.
pub(super) async fn rates_of(db: &mut SqliteConnection, judge: Option<&str>) -> Result<Rates, Error> {
    let Some((judge, wording)) = judge.and_then(|judge| judge.rsplit_once(' ')) else { return Ok(Rates::ASSUMED) };
    let row = sqlx::query!(
        "SELECT good_accepted, good, bad_caught, bad FROM judge_rates WHERE judge = ? AND wording = ?",
        judge,
        wording
    );
    let row = row.fetch_optional(db).await?;
    Ok(row.map_or(Rates::ASSUMED, |row| {
        Tally { good_accepted: row.good_accepted, good: row.good, bad_caught: row.bad_caught, bad: row.bad }.rates()
    }))
}

/// Notes anew what judges have said in this run beside what is right, and gives those of whom something has changed.
async fn observe(db: &mut SqliteConnection, run: i64, measuring: &Measuring) -> Result<Vec<Asked>, Error> {
    let before = sqlx::query_as!(Asked, "SELECT judge, question, wording FROM observations WHERE run_id = ?", run);
    let mut touched = before.fetch_all(&mut *db).await?;
    sqlx::query!("DELETE FROM observations WHERE run_id = ?", run).execute(&mut *db).await?;
    for Known { of, observation: Observation { said, probability, truth }, created_at } in
        known(db, run, &measuring.owner).await?
    {
        let Asked { judge, question, wording } = &of;
        sqlx::query!(
            "INSERT INTO observations (judge, question, wording, run_id, said, probability, truth, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            judge,
            question,
            wording,
            run,
            said,
            probability,
            truth,
            created_at
        )
        .execute(&mut *db)
        .await?;
        touched.push(of);
    }
    Ok(touched)
}

/// Only what sources with more authority say is right, never what the judge itself or one like it has said: a text from
/// outside can have made it say that.
async fn known(db: &mut SqliteConnection, run: i64, owner: &str) -> Result<Vec<Known>, Error> {
    let of = sqlx::query!(
        r#"SELECT r.outside AS "outside: bool" FROM runs r JOIN threads t ON t.id = r.thread_id
             JOIN oc_users u ON u.id = t.user_id
           WHERE r.id = ? AND r.kind <> 'nightly' AND u.username = ? COLLATE NOCASE"#,
        run,
        owner
    );
    let Some(of) = of.fetch_optional(&mut *db).await? else { return Ok(Vec::new()) };
    let Higher { owner_or_code, any } = higher(db, run, of.outside).await?;
    let mut known = Vec::new();
    let mut add = |judge: String, question: Question, wording: &str, answer: Answered, truth: bool, at| {
        known.push(Known {
            of: Asked { judge, question: question.to_string(), wording: wording.to_owned() },
            observation: Observation { said: answer.said, probability: answer.probability, truth },
            created_at: at,
        });
    };

    let checks = sqlx::query!(
        r#"SELECT c.question AS "question: Question", c.wording, c.mark AS "mark: CheckAnswer", c.model,
                  c.language_answer AS "language_answer: CheckAnswer", c.decision_model,
                  c.probabilities AS "probabilities: Json<BTreeMap<String, f64>>", c.created_at AS "at: OffsetDateTime"
           FROM steps s CROSS JOIN checks c ON c.step_id = s.id WHERE s.run_id = ? ORDER BY s.seq DESC"#,
        run
    );
    let mut is_last = true;
    for check in checks.fetch_all(&mut *db).await? {
        let mut truth = check.mark.map(CheckAnswer::is_yes);
        // The verdicts are about the last answer of a worker, and only its objective is about that.
        if check.question == Question::Objective && std::mem::take(&mut is_last) {
            truth = truth.or(any);
        }
        let Some(truth) = truth else { continue };
        if let (Some(model), Some(answer)) = (check.model, check.language_answer) {
            add(model, check.question, &check.wording, Answered::of(answer), truth, check.at);
        }
        if let (Some(model), Some(probabilities)) = (check.decision_model, check.probabilities) {
            let answer = Answered::rated(check.question, &probabilities.0);
            add(model, check.question, &check.wording, answer, truth, check.at);
        }
    }

    let decisions = sqlx::query!(
        r#"SELECT question AS "question: Question", wording, judge, answer AS "answer: CheckAnswer",
                  probabilities AS "probabilities: Json<BTreeMap<String, f64>>", created_at AS "at: OffsetDateTime"
           FROM decisions WHERE about = 'run' AND item = ? AND question IN ('answered','follow_up')"#,
        run
    );
    for row in decisions.fetch_all(&mut *db).await? {
        let Some(truth) = (if row.question == Question::FollowUp { owner_or_code } else { any }) else { continue };
        let answer = match row.probabilities {
            Some(probabilities) => Answered::rated(row.question, &probabilities.0),
            None => Answered::of(row.answer),
        };
        add(row.judge, row.question, &row.wording, answer, truth, row.at);
    }
    Ok(known)
}

struct Answered {
    said: Option<bool>,
    probability: Option<f64>,
}

impl Answered {
    /// `other` gives a run no verdict, so it is neither right nor wrong.
    fn of(answer: CheckAnswer) -> Self {
        let says_nothing = matches!(answer, CheckAnswer::Other | CheckAnswer::Unknown);
        Self { said: (!says_nothing).then(|| answer.is_yes()), probability: None }
    }

    fn rated(question: Question, probabilities: &BTreeMap<String, f64>) -> Self {
        let yes = if question == Question::Objective { CheckAnswer::Met } else { CheckAnswer::Yes };
        let probability = probabilities.get(yes.as_str()).copied().filter(|_| has_threshold(question.as_str()));
        likeliest(question, probabilities)
            .map_or(Self { said: None, probability }, |answer| Self { probability, ..Self::of(answer) })
    }
}

/// What the owner wrote next is read by a judge too. After text from outside, that could have led it, so it teaches nothing
/// then.
async fn higher(db: &mut SqliteConnection, run: i64, outside: bool) -> Result<Higher, Error> {
    let given = sqlx::query!(
        r#"SELECT source AS "source: VerdictSource", verdict AS "verdict: Verdict" FROM verdicts
           WHERE run_id = ? AND source <> 'model'"#,
        run
    );
    let mut given = given.fetch_all(&mut *db).await?;
    given.sort_by_key(|given| given.source);
    let mut counts = given.iter().filter(|given| given.source != VerdictSource::FollowUp || !outside);
    let first = counts.next();
    let owner_or_code = first.filter(|first| first.source != VerdictSource::FollowUp);
    let is_met = |verdict: Verdict| verdict == Verdict::Met;
    Ok(Higher {
        owner_or_code: owner_or_code.map(|given| is_met(given.verdict)),
        any: first.map(|given| is_met(given.verdict)),
    })
}

struct Seen {
    said: Option<bool>,
    probability: Option<f64>,
    truth: bool,
}

impl From<Seen> for Observation {
    fn from(Seen { said, probability, truth }: Seen) -> Self {
        Self { said, probability, truth }
    }
}

/// The newest ones from runs since then, and no more than count.
async fn from_runs(
    db: &mut SqliteConnection,
    Asked { judge, question, wording }: &Asked,
    since: Option<OffsetDateTime>,
) -> Result<Vec<Observation>, Error> {
    let seen = sqlx::query_as!(
        Seen,
        r#"SELECT said AS "said: bool", probability, truth AS "truth: bool" FROM observations INDEXED BY observations_newest
           WHERE judge = ?1 AND question = ?2 AND wording = ?3 AND run_id IS NOT NULL
             AND (?4 IS NULL OR julianday(created_at) > julianday(?4))
           ORDER BY created_at DESC, id DESC LIMIT ?5"#,
        judge,
        question,
        wording,
        since,
        JUDGE_LAST
    );
    Ok(seen.fetch_all(db).await?.into_iter().map(Observation::from).collect())
}

/// Nothing if too little is known of this judge yet.
async fn observations(
    db: &mut SqliteConnection,
    of: &Asked,
    measuring: &Measuring,
) -> Result<Option<Vec<Weighed>>, Error> {
    let Asked { judge, question, wording } = of;
    let rows = sqlx::query!(
        r#"SELECT example AS "example!", said AS "said: bool", probability, truth AS "truth: bool" FROM observations
           WHERE judge = ? AND question = ? AND wording = ? AND example IS NOT NULL"#,
        judge,
        question,
        wording
    );
    let present = measuring.examples.get(question.as_str());
    // Those of an earlier version may be gone.
    let rows = rows.fetch_all(&mut *db).await?.into_iter();
    let rows = rows.filter(|row| present.is_some_and(|present| present.contains(&row.example)));
    let bundled: Vec<Observation> =
        rows.map(|row| Observation { said: row.said, probability: row.probability, truth: row.truth }).collect();
    let is_whole = present.is_some_and(|present| present.len() == bundled.len());
    let real = from_runs(db, of, None).await?;
    Ok(weighed(is_whole.then_some(&bundled[..]), &real))
}

/// Counts anew how often this judge is right.
async fn count(db: &mut SqliteConnection, of: &Asked, measuring: &Measuring, now: OffsetDateTime) -> Result<(), Error> {
    let Asked { judge, question, wording } = of;
    let Some(observations) = observations(db, of, measuring).await? else {
        sqlx::query!(
            "DELETE FROM judge_rates WHERE judge = ? AND question = ? AND wording = ?",
            judge,
            question,
            wording
        )
        .execute(db)
        .await?;
        return Ok(());
    };
    let threshold = if measuring.decision_model.as_ref() == Some(judge) {
        let saved = sqlx::query_scalar!(
            "SELECT value FROM thresholds WHERE model = ? AND question = ? AND wording = ?",
            judge,
            question,
            wording
        );
        measuring.thresholds.get(question).copied().or(saved.fetch_optional(&mut *db).await?.flatten())
    } else {
        None
    };
    let tally = Tally::of(&observations, threshold);
    let (is_poor, at) = (tally.is_poor(), now.to_offset(UtcOffset::UTC));
    let was_poor = sqlx::query_scalar!(
        r#"SELECT is_poor AS "is_poor: bool" FROM judge_rates WHERE judge = ? AND question = ? AND wording = ?"#,
        judge,
        question,
        wording
    );
    if was_poor.fetch_optional(&mut *db).await?.unwrap_or(false) != is_poor {
        tracing::info!(judge, question, is_poor, "whether a judge is good enough for a question has changed");
    }
    sqlx::query!(
        "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at, threshold,
                                  is_poor)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (judge, question, wording) DO UPDATE SET
           good_accepted = excluded.good_accepted, good = excluded.good, bad_caught = excluded.bad_caught,
           bad = excluded.bad, updated_at = excluded.updated_at, threshold = excluded.threshold,
           is_poor = excluded.is_poor",
        judge,
        question,
        wording,
        tally.good_accepted,
        tally.good,
        tally.bad_caught,
        tally.bad,
        at,
        threshold,
        is_poor
    )
    .execute(db)
    .await?;
    Ok(())
}

/// After the owner has undone a threshold or saved one, only what was observed since then counts.
async fn set_threshold(
    db: &mut SqliteConnection,
    of: &Asked,
    measuring: &Measuring,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let Asked { judge, question, wording } = of;
    let at = now.to_offset(UtcOffset::UTC);
    sqlx::query!(
        "UPDATE judge_rates SET measured_at = ? WHERE judge = ? AND question = ? AND wording = ?",
        at,
        judge,
        question,
        wording
    )
    .execute(&mut *db)
    .await?;
    let by_owner = sqlx::query_scalar!(
        r#"SELECT c.created_at AS "at: OffsetDateTime" FROM thresholds t
             CROSS JOIN changed x ON x.kind = 'threshold' AND x.item = t.id JOIN changes c ON c.id = x.change_id
           WHERE t.model = ? AND t.question = ? AND t.wording = ? AND c.by = 'owner'
           ORDER BY x.change_id DESC LIMIT 1"#,
        judge,
        question,
        wording
    );
    let observations = match by_owner.fetch_optional(&mut *db).await? {
        Some(since) => from_runs(db, of, Some(since)).await?.into_iter().map(|one| (one, 1.0)).collect(),
        None => observations(db, of, measuring).await?.unwrap_or_default(),
    };
    let examples = u32::try_from(observations.iter().filter(|(one, _)| one.probability.is_some()).count());
    let examples = examples.unwrap_or(u32::MAX);
    if examples < JUDGE_FEWEST {
        return Ok(());
    }
    let is_objective = question == Question::Objective.as_str();
    let Some(value) = best_threshold(&observations, is_objective) else { return Ok(()) };
    let (before, changed) = moved(db, of, value, examples, now).await?;
    if before == Some(value) {
        return Ok(());
    }
    let tally = Tally::of(&observations, Some(value));
    let measured = json!({
        "judge": judge, "question": question, "wording": wording, "uses": examples, "good": tally.good,
        "good_accepted": tally.good_accepted, "bad": tally.bad, "bad_caught": tally.bad_caught, "line": value,
        "certainty": null,
    });
    let act = NewAct { of: Loop::Judges, item: Some(changed.item), act: Act::Adjust, measured: &measured };
    acts::save(db, act, Some((What::Edited, &[changed])), now).await?;
    tracing::info!(judge, question, value, "the threshold of a question was set anew");
    Ok(())
}

/// The value that counts now, and the change to another one. The row is there after that.
async fn moved(
    db: &mut SqliteConnection,
    Asked { judge, question, wording }: &Asked,
    value: f64,
    examples: u32,
    now: OffsetDateTime,
) -> Result<(Option<f64>, Changed), Error> {
    let now = now.to_offset(UtcOffset::UTC);
    let row = sqlx::query!(
        r#"INSERT INTO thresholds (model, question, wording, value, examples, created_at) VALUES (?, ?, ?, NULL, ?, ?)
           ON CONFLICT (model, question, wording) DO UPDATE SET examples = excluded.examples
           RETURNING id AS "id!", value"#,
        judge,
        question,
        wording,
        examples,
        now
    );
    let row = row.fetch_one(db).await?;
    let changed = Changed {
        kind: Kind::Threshold,
        item: row.id,
        before: Some(written(row.value)?),
        after: written(Some(value))?,
    };
    Ok((row.value, changed))
}

fn written(value: Option<f64>) -> Result<Value, Error> {
    serde_json::to_value(Standing { value }).map_err(|error| OcError::internal(error).into())
}

fn read(standing: &Value) -> Result<Standing, Error> {
    Standing::deserialize(standing).map_err(|error| OcError::internal(error).into())
}

pub(super) async fn standing(db: &mut SqliteConnection, id: i64) -> Result<Option<Value>, Error> {
    let value = sqlx::query_scalar!("SELECT value FROM thresholds WHERE id = ?", id);
    value.fetch_optional(db).await?.map(written).transpose()
}

/// Only for `record`.
pub(super) async fn set_standing(
    db: &mut SqliteConnection,
    id: i64,
    standing: &Value,
    now: OffsetDateTime,
) -> Result<(), Error> {
    let (Standing { value }, now) = (read(standing)?, now.to_offset(UtcOffset::UTC));
    sqlx::query!("UPDATE thresholds SET value = ?, created_at = ? WHERE id = ?", value, now, id).execute(db).await?;
    Ok(())
}
