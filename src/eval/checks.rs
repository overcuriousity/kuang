//! `kuang eval checks`: asks each judge alone about examples whose right answer is known, and counts.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Args, ValueEnum};
use oc_kit::identity::users;
use serde::{Deserialize, Serialize};

use super::{median, millis};
use crate::beside_service;
use crate::checks::{Evidence, Judges, Wordings, decide, likeliest};
use crate::config::{APP, Settings, secrets};
use crate::config_file::{read, settings};
use crate::db::{self, Use};
use crate::error::Error;
use crate::llm::{LlmError, NamedBackend, Pool};
use crate::store::{CheckAnswer, Judged, Question, Store};
use crate::tools::redact::Redactor;

const STARTERS: &str = include_str!("../../evals/checks.jsonl");

/// What a threshold is measured on, at least.
const EXAMPLES: usize = 50;
/// How many of these have to be marked by the owner, because a model has written the others.
const OWN: usize = 20;
/// Of the answers with yes, how many have to be right. For the objective also of those with `not_met`, because each of
/// these sends a worker back to its work.
const RIGHT_PERCENT: usize = 90;
/// How many examples have to reach it, or a single lucky one would do.
const REACHED: usize = 10;
/// How many answers have to be `not_met` for the share of the right ones to say anything.
const NOT_METS: usize = 5;
/// How many of these have to be marked by the owner.
const REACHED_OWN: usize = 5;
/// After so many failures in a row a judge will not answer the others either.
const FAILURES: usize = 3;

#[derive(Debug, Args)]
pub struct Options {
    /// Whom to ask [default: the language model and, if one is set, the decision model].
    #[arg(long)]
    judge: Option<Asked>,
    /// Only this question.
    #[arg(long, value_parser = PossibleValuesParser::new(Question::ALL.map(Question::as_str))
        .try_map(|name| name.parse::<Question>()))]
    question: Option<Question>,
    /// At most this many examples of each question, those that you have marked first.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    limit: Option<u32>,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
    /// Save the proposed thresholds of the questions that were asked. Nothing else is ever changed.
    #[arg(long)]
    save: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Asked {
    Language,
    Decision,
    Both,
}

/// One of the examples that come with Kuang.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Starter {
    pub question: Question,
    /// As `checks::evidence` writes it.
    pub evidence: String,
    /// The right one.
    pub answer: CheckAnswer,
    /// The language, and what is special about it.
    pub note: String,
}

pub fn starters() -> Result<Vec<Starter>, Error> {
    let read = |(index, line)| {
        serde_json::from_str(line)
            .map_err(|error| Error::Config(format!("Line {} of evals/checks.jsonl is broken: {error}.", index + 1)))
    };
    STARTERS.lines().enumerate().map(read).collect()
}

struct Example {
    question: Question,
    evidence: Evidence,
    right: CheckAnswer,
    /// The owner has marked it.
    own: bool,
}

/// What a decision model gave for an example: the probability of yes, or for the objective that of `met`.
#[derive(Debug, Clone, Copy)]
pub struct Rated {
    pub probability: f64,
    /// Yes, or `met`, is the right answer.
    pub is_yes: bool,
    pub own: bool,
    /// Whether `not_met` is the right answer, where a decision below a threshold would be that. Nothing where it would be
    /// `blocked`, and for a question with yes or no.
    pub not_met: Option<bool>,
}

/// The answers of one kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Share {
    pub answers: usize,
    pub right: usize,
}

impl Share {
    fn is_enough(right: usize, answers: usize) -> bool {
        right * 100 >= answers * RIGHT_PERCENT
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Proposal {
    Threshold {
        value: f64,
        /// How many examples reach it, and how many of these rightly.
        yes: usize,
        right: usize,
        /// Those that do not reach it although yes is right.
        missed: usize,
        /// Of the objective only: the answers with `not_met` at this value.
        #[serde(skip_serializing_if = "Option::is_none")]
        not_met: Option<Share>,
    },
    TooFewExamples,
    /// At no value are enough of the answers with yes right.
    NotSeparated,
    /// At this value they are, but that proves too little.
    Unproven {
        value: f64,
        yes: usize,
        /// Those that reach it and are marked by the owner.
        own: usize,
        right: usize,
        missed: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        not_met: Option<Share>,
        missing: Vec<Missing>,
    },
}

/// What a threshold lacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Missing {
    /// Too few examples reach it.
    Examples,
    /// Too few of those that reach it are marked by the owner.
    OwnMarks,
    /// Too few of the examples whose right answer is yes reach it.
    Yeses,
    /// No example lies below it.
    Below,
    /// Too few answers are `not_met`.
    FewNotMet,
    /// Too few of the answers with `not_met` are right.
    NotMet,
}

/// The lowest probability at which enough of the answers are right, and at which that is no accident.
pub fn propose(question: Question, rated: &[Rated]) -> Proposal {
    if rated.len() < EXAMPLES || rated.iter().filter(|one| one.own).count() < OWN {
        return Proposal::TooFewExamples;
    }
    let mut rated = rated.to_vec();
    rated.sort_by(|one, other| other.probability.total_cmp(&one.probability));
    let all = rated.iter().filter(|one| one.is_yes).count();
    let (mut yes, mut right, mut own) = (0, 0, 0);
    let mut lowest = None;
    let mut unproven = Proposal::NotSeparated;
    // Equal ones reach a threshold together.
    for equal in rated.chunk_by(|one, next| one.probability == next.probability) {
        yes += equal.len();
        right += equal.iter().filter(|one| one.is_yes).count();
        own += equal.iter().filter(|one| one.own).count();
        if !Share::is_enough(right, yes) {
            continue;
        }
        let (value, missed) = (equal[0].probability, all - right);
        let not_met = (question == Question::Objective).then(|| {
            let below = rated[yes..].iter().filter_map(|one| one.not_met);
            below.fold(Share { answers: 0, right: 0 }, |share, is_right| Share {
                answers: share.answers + 1,
                right: share.right + usize::from(is_right),
            })
        });
        let lacks = [
            (yes < REACHED, Missing::Examples),
            (own < REACHED_OWN, Missing::OwnMarks),
            (right * 2 < all, Missing::Yeses),
            (yes == rated.len(), Missing::Below),
            (not_met.is_some_and(|of| of.answers < NOT_METS), Missing::FewNotMet),
            (not_met.is_some_and(|of| !Share::is_enough(of.right, of.answers)), Missing::NotMet),
        ];
        let missing: Vec<Missing> = lacks.into_iter().filter(|(lacks, _)| *lacks).map(|(_, what)| what).collect();
        if missing.is_empty() {
            lowest = Some(Proposal::Threshold { value, yes, right, missed, not_met });
        } else {
            unproven = Proposal::Unproven { value, yes, own, right, missed, not_met, missing };
        }
    }
    lowest.unwrap_or(unproven)
}

/// What a judge said to an example.
struct Said {
    /// Nothing if it cannot be used.
    answer: Option<CheckAnswer>,
    probabilities: Option<BTreeMap<String, f64>>,
    took: Duration,
}

#[derive(Debug, Serialize)]
struct Row {
    question: Question,
    wording: String,
    judge: Judged,
    examples: usize,
    /// Those of the examples that the owner has marked.
    own: usize,
    right: usize,
    /// Of the objective, `met` counts as yes and the two others as no.
    wrong_yes: usize,
    wrong_no: usize,
    /// `not_met` and `blocked` taken for each other.
    mixed_up: usize,
    unusable: usize,
    median_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    threshold: Option<Threshold>,
}

#[derive(Debug, Serialize)]
struct Threshold {
    proposed: Proposal,
    /// What the proposal is measured on: the examples with a usable answer.
    examples: usize,
    own: usize,
    /// The one that counts from now on, if there is one.
    saved: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
struct Report {
    /// How many answers each backend of the language model gave.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    backends: BTreeMap<String, usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_model: Option<String>,
    results: Vec<Row>,
    /// Why a judge has no results here.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    failed: BTreeMap<&'static str, String>,
}

pub async fn run(config: Option<&Path>, options: &Options) -> Result<(), Error> {
    // The keys are read only later, because without a database that may be the wrong user.
    let cfg = read(config, true)?;
    let data = cfg.data_dir(APP);
    if !db::exists(&data)? {
        beside_service::belongs_here(&cfg, &data, config)?;
        return Err(Error::Config(format!(
            "There is no database in {}; start the server once, or name the folder with its data in KUANG__DATA_DIR.",
            data.display()
        )));
    }
    let cfg = read(config, false)?;
    let settings = settings(&cfg)?;
    let (language, decision) = wanted(options, &settings)?;
    let pool = db::open_as_it_is(&data, Use::Read).await?;
    // `app.owner` names one account, so there is one owner. Without that account, only the examples of Kuang are asked.
    let owner = users::by_username(&pool, settings.owner.trim()).await?.map(|user| user.id);
    let store = Store::new(pool);
    let wordings = Wordings::load(&data)?;
    let examples = examples(&store, owner, &wordings, options).await?;
    let judges = Judges::new(&data, &settings, store.clone(), Redactor::new(secrets(&cfg, &settings)))?;
    let backends = if language { backends(&settings)? } else { Pool::new(Vec::new()) };

    announce(&examples, &backends, &judges, &settings, decision);
    if owner.is_none() {
        eprintln!(
            "There is no account with the name {} from app.owner, so only the examples of Kuang are asked.",
            settings.owner.trim()
        );
    }
    let mut by_decision = Asking::new("decision", async |example: &Example| {
        let asked = judges.ask_decision_alone(&example.evidence, example.question).await;
        let probabilities = asked.map_err(|error| {
            let sentence = match error {
                LlmError::Unreachable => " cannot be reached. Check that it is running.".to_owned(),
                LlmError::Unauthorized => " refused the key. Check app.decision.api_key.".to_owned(),
                ref other => format!(" gave no answer: {other}"),
            };
            let host = judges.decision_host().unwrap_or_default();
            (format!("The decision model at {host}{sentence}"), error)
        })?;
        Ok((probabilities.as_ref().and_then(|of| likeliest(example.question, of)), probabilities))
    });
    let mut answered: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_language = Asking::new("language", async |example: &Example| {
        let asked = judges.ask_language_alone(&example.evidence, example.question, &backends).await;
        let (answer, backend) = asked.map_err(|failure| (failure.to_string(), failure.error))?;
        *answered.entry(backend.unwrap_or_default()).or_default() += 1;
        Ok((Some(answer).filter(|answer| *answer != CheckAnswer::Unknown), None))
    });
    // One of each first, so that it is known at once if either cannot be reached.
    if let Some(first) = examples.first() {
        if decision {
            by_decision.ask(first).await.map_err(Error::Config)?;
        }
        if language {
            by_language.ask(first).await.map_err(Error::Config)?;
        }
    }
    let by_decision = if decision { Some(by_decision.all(&examples).await) } else { None };
    let by_language = if language { Some(by_language.all(&examples).await) } else { None };

    let mut report = Report::default();
    match by_language {
        Some(Ok(said)) => {
            report.results = counted(&examples, &said, Judged::Language, &wordings);
            report.backends = answered;
        }
        Some(Err(sentence)) => {
            report.failed.insert("language", sentence);
        }
        None => {}
    }
    match (by_decision, &settings.decision) {
        (Some(Ok(said)), Some(settings)) => {
            let mut rows = counted(&examples, &said, Judged::Decision, &wordings);
            for row in &mut rows {
                row.threshold = Some(threshold(&store, &settings.model, row, &examples, &said).await?);
            }
            report.results.extend(rows);
            report.decision_model = Some(settings.model.clone());
        }
        (Some(Err(sentence)), _) => {
            report.failed.insert("decision", sentence);
        }
        _ => {}
    }
    report.results.sort_by_key(|row| row.question);

    let saved = match &report.decision_model {
        Some(model) if options.save => save(&data, model, &mut report.results).await,
        _ => Ok(()),
    };
    // Also if something went wrong, because the results took long.
    if !report.results.is_empty() {
        if options.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(oc_kit::OcError::internal)?);
        } else {
            print!("{}", written(&report, options.save && saved.is_ok()));
        }
    }
    saved?;
    if report.failed.is_empty() {
        return Ok(());
    }
    Err(Error::Config(report.failed.into_values().collect::<Vec<_>>().join("\n")))
}

/// Whether to ask the language model, and whether to ask the decision model.
fn wanted(options: &Options, settings: &Settings) -> Result<(bool, bool), Error> {
    let is_set = settings.decision.is_some();
    let (language, decision) = match options.judge {
        None => (true, is_set),
        Some(Asked::Language) => (true, false),
        Some(Asked::Decision) => (false, true),
        Some(Asked::Both) => (true, true),
    };
    if decision && !is_set {
        return Err(Error::Config("There is no decision model; set one under app.decision.".into()));
    }
    if options.save && options.limit.is_some() {
        return Err(Error::Config(
            "A threshold is only saved if all examples were asked; leave out --limit or --save.".into(),
        ));
    }
    if options.save && !decision {
        return Err(Error::Config(
            "Only a decision model has thresholds to save; set one under app.decision and ask it.".into(),
        ));
    }
    Ok((language, decision))
}

/// Those of the role `checks`, as the server puts them together.
fn backends(settings: &Settings) -> Result<Pool, Error> {
    let roles = &settings.roles;
    let names = if roles.checks.is_empty() { &roles.base } else { &roles.checks };
    let configs = names.iter().filter_map(|name| settings.backends.iter().find(|config| config.name == *name));
    Ok(Pool::new(configs.map(|config| NamedBackend::new(config).map(Arc::new)).collect::<Result<_, _>>()?))
}

/// By question, those of the owner first.
async fn examples(
    store: &Store,
    owner: Option<i64>,
    wordings: &Wordings,
    options: &Options,
) -> Result<Vec<Example>, Error> {
    let starters = starters()?;
    let limit = options.limit.map_or(usize::MAX, |limit| usize::try_from(limit).unwrap_or(usize::MAX));
    let mut examples = Vec::new();
    for question in Question::ALL.into_iter().filter(|question| options.question.is_none_or(|only| only == *question)) {
        let marked = match owner {
            Some(owner) => store.marked_checks(owner, question, wordings.hash(question)).await?,
            None => Vec::new(),
        };
        let own = marked.iter().map(|(evidence, right)| (evidence, *right, true));
        let of_question = starters.iter().filter(|starter| starter.question == question);
        let others = of_question.map(|starter| (&starter.evidence, starter.answer, false));
        examples.extend(own.chain(others).take(limit).map(|(evidence, right, own)| Example {
            question,
            evidence: Evidence::read(evidence),
            right,
            own,
        }));
    }
    Ok(examples)
}

/// On standard error, so that standard output has only the result.
fn announce(examples: &[Example], backends: &Pool, judges: &Judges, settings: &Settings, decision: bool) {
    let count = examples.len();
    let own = examples.iter().filter(|example| example.own).count();
    eprintln!("{count} examples, {own} of them with parts of your own conversations.");
    let hosts: Vec<String> = backends.hosts().map(|(name, host)| format!("{name} at {host}")).collect();
    if !hosts.is_empty() {
        eprintln!("Language model: at least {count} requests to {}.", hosts.join(", or if that fails "));
    }
    if let (Some(host), Some(settings), true) = (judges.decision_host(), &settings.decision, decision) {
        eprintln!("Decision model: at least {count} requests to {} at {host}.", settings.model);
    }
}

type Answer = (Option<CheckAnswer>, Option<BTreeMap<String, f64>>);

/// One judge at work, one request after the other, so that the times are those of a single one.
struct Asking<F> {
    judge: &'static str,
    one: F,
    said: Vec<Said>,
    /// In a row.
    failures: usize,
}

impl<F: AsyncFnMut(&Example) -> Result<Answer, (String, LlmError)>> Asking<F> {
    fn new(judge: &'static str, one: F) -> Self {
        Self { judge, one, said: Vec::new(), failures: 0 }
    }

    /// An error if the judge will not answer the others either.
    async fn ask(&mut self, example: &Example) -> Result<(), String> {
        let began = Instant::now();
        let asked = (self.one)(example).await;
        let took = began.elapsed();
        let (answer, probabilities) = match asked {
            Ok(answer) => {
                self.failures = 0;
                answer
            }
            Err((sentence, error)) => {
                // An example that is too long says nothing about the next one.
                self.failures += usize::from(error != LlmError::ContextTooLarge);
                if matches!(error, LlmError::Unreachable | LlmError::Unauthorized) {
                    return Err(sentence);
                }
                if self.failures == FAILURES {
                    return Err(format!("{sentence} This was the third failure in a row."));
                }
                (None, None)
            }
        };
        self.said.push(Said { answer, probabilities, took });
        Ok(())
    }

    /// Goes on after those that were asked already.
    async fn all(mut self, examples: &[Example]) -> Result<Vec<Said>, String> {
        for (index, example) in examples.iter().enumerate().skip(self.said.len()) {
            self.ask(example).await?;
            if examples.get(index + 1).is_none_or(|next| next.question != example.question) {
                eprintln!("{}: {} is done, {} of {}.", self.judge, example.question, index + 1, examples.len());
            }
        }
        Ok(self.said)
    }
}

fn is_yes(answer: CheckAnswer) -> bool {
    matches!(answer, CheckAnswer::Yes | CheckAnswer::Met)
}

/// A row for each question that was asked, in the order of the examples.
fn counted(examples: &[Example], said: &[Said], judge: Judged, wordings: &Wordings) -> Vec<Row> {
    let pairs: Vec<(&Example, &Said)> = examples.iter().zip(said).collect();
    let row = |pairs: &[(&Example, &Said)]| {
        let question = pairs[0].0.question;
        let count = |fits: &dyn Fn(CheckAnswer, CheckAnswer) -> bool| {
            pairs.iter().filter(|(example, said)| said.answer.is_some_and(|answer| fits(answer, example.right))).count()
        };
        Row {
            question,
            wording: wordings.hash(question).to_owned(),
            judge,
            examples: pairs.len(),
            own: pairs.iter().filter(|(example, _)| example.own).count(),
            right: count(&|answer, right| answer == right),
            wrong_yes: count(&|answer, right| is_yes(answer) && !is_yes(right)),
            wrong_no: count(&|answer, right| !is_yes(answer) && is_yes(right)),
            mixed_up: count(&|answer, right| answer != right && !is_yes(answer) && !is_yes(right)),
            unusable: pairs.iter().filter(|(_, said)| said.answer.is_none()).count(),
            median_ms: median(pairs.iter().map(|(_, said)| millis(said.took)).collect()),
            threshold: None,
        }
    };
    pairs.chunk_by(|(one, _), (next, _)| one.question == next.question).map(row).collect()
}

async fn threshold(
    store: &Store,
    model: &str,
    row: &Row,
    examples: &[Example],
    said: &[Said],
) -> Result<Threshold, Error> {
    let yes = if row.question == Question::Objective { CheckAnswer::Met } else { CheckAnswer::Yes };
    let rate = |(example, said): (&Example, &Said)| {
        let probabilities = said.probabilities.as_ref()?;
        let probability = *probabilities.get(yes.as_str())?;
        // What the server decides below a threshold; none is as high as this.
        let below = decide(row.question, probabilities, f64::INFINITY);
        let not_met = (below == Some(CheckAnswer::NotMet)).then_some(example.right == CheckAnswer::NotMet);
        Some(Rated { probability, is_yes: is_yes(example.right), own: example.own, not_met })
    };
    let of_question = examples.iter().zip(said).filter(|(example, _)| example.question == row.question);
    let rated: Vec<Rated> = of_question.filter_map(rate).collect();
    Ok(Threshold {
        proposed: propose(row.question, &rated),
        examples: rated.len(),
        own: rated.iter().filter(|one| one.own).count(),
        saved: store.threshold(model, row.question, &row.wording).await?,
    })
}

async fn save(data: &Path, model: &str, rows: &mut [Row]) -> Result<(), Error> {
    let store = Store::new(db::open_as_it_is(data, Use::Write).await?);
    for row in rows {
        let Some(Threshold { proposed: Proposal::Threshold { value, .. }, examples, saved, .. }) = &mut row.threshold
        else {
            continue;
        };
        let count = u32::try_from(*examples).unwrap_or(u32::MAX);
        store.save_threshold(model, row.question, &row.wording, *value, count).await?;
        *saved = Some(*value);
    }
    Ok(())
}

fn written(report: &Report, save: bool) -> String {
    let mut text = String::new();
    // Writing to a string cannot fail.
    let _ = writeln!(
        text,
        "{:<15} {:<9} {:>8} {:>4} {:>6} {:>10} {:>9} {:>9} {:>9} {:>9}",
        "question", "judge", "examples", "own", "right", "wrong yes", "wrong no", "mixed up", "unusable", "median"
    );
    for row in &report.results {
        let judge = if row.judge == Judged::Language { "language" } else { "decision" };
        let mixed_up = if row.question == Question::Objective { row.mixed_up.to_string() } else { "-".to_owned() };
        let _ = writeln!(
            text,
            "{:<15} {judge:<9} {:>8} {:>4} {:>6} {:>10} {:>9} {mixed_up:>9} {:>9} {:>6} ms",
            row.question.as_str(),
            row.examples,
            row.own,
            row.right,
            row.wrong_yes,
            row.wrong_no,
            row.unusable,
            row.median_ms
        );
    }
    if report.results.iter().any(|row| row.question == Question::Objective) {
        text.push_str(
            "\nOf the objective, met counts as yes. Mixed up are not_met and blocked taken for each other.\n",
        );
    }
    text.push_str(if report.results.iter().any(|row| row.question != Question::Objective) {
        "\nHalf of the examples of Kuang are yes, far more than in real use, so there more of the answers with yes are \
         wrong than measured here.\n"
    } else {
        "\nA third of the examples of Kuang are met, so where fewer are, more of the answers with met are wrong than \
         measured here.\n"
    });
    if !report.backends.is_empty() {
        let answers: Vec<String> = report.backends.iter().map(|(name, count)| format!("{count} from {name}")).collect();
        let _ = writeln!(text, "\nAnswers of the language model: {}.", answers.join(", "));
    }
    if let Some(model) = &report.decision_model {
        let _ = writeln!(
            text,
            "\nThe decision model is counted above with what it finds likeliest. A threshold for {model} is the lowest \
             probability at which at least {RIGHT_PERCENT}% of its answers with yes are right and enough examples \
             show it{}:\n",
            if report.results.iter().any(|row| row.question == Question::Objective) {
                format!(
                    ". Of the objective, it also has to give at least {NOT_METS} answers with not_met, and at least \
                     {RIGHT_PERCENT}% of these have to be right"
                )
            } else {
                String::new()
            }
        );
        for row in &report.results {
            if let Some(threshold) = &row.threshold {
                let _ = writeln!(text, "{}: {}", row.question, proposed(threshold));
            }
        }
        let proposes =
            |row: &Row| row.threshold.as_ref().is_some_and(|of| matches!(of.proposed, Proposal::Threshold { .. }));
        text.push_str(match (report.results.iter().any(proposes), save) {
            (true, true) => "\nThe proposed thresholds are saved.\n",
            (true, false) => "\nNothing was saved. --save saves the proposed thresholds.\n",
            (false, true) => "\nThere was nothing to save.\n",
            (false, false) => "",
        });
    }
    text
}

fn proposed(threshold: &Threshold) -> String {
    let Threshold { proposed, examples, own, saved } = threshold;
    let on = format!("{examples} examples, {own} of them with your mark");
    let (text, is_saved) = match proposed {
        Proposal::Threshold { value, yes, right, missed, not_met } => (
            {
                let of_not_met = not_met.as_ref().map_or_else(String::new, |of| {
                    format!(". Of {} answers with not_met, {} are right", of.answers, of.right)
                });
                format!(
                    "{value}. Of {yes} answers with yes, {right} are right, and {missed} are missed{of_not_met} ({on})."
                )
            },
            *saved == Some(*value),
        ),
        Proposal::TooFewExamples => {
            (format!("none yet. It takes {EXAMPLES} examples, {OWN} of them with your mark; there are {on}."), false)
        }
        Proposal::NotSeparated => (format!("none. The model does not separate the cases ({on})."), false),
        Proposal::Unproven { value, yes, own: reached, right, missed, not_met, missing } => {
            let words = |what: &Missing| match what {
                Missing::Examples => format!("only {yes} examples reach it; it takes {REACHED}"),
                Missing::OwnMarks => {
                    format!("only {reached} of the examples that reach it have your mark; it takes {REACHED_OWN}")
                }
                Missing::Yeses => format!(
                    "only {right} of the {} examples whose right answer is yes reach it; it takes half of them",
                    right + missed
                ),
                Missing::NotMet => {
                    let Share { answers, right } = not_met.unwrap_or(Share { answers: 0, right: 0 });
                    format!("only {right} of its {answers} answers with not_met are right; it takes {RIGHT_PERCENT}%")
                }
                Missing::FewNotMet => {
                    let answers = not_met.map_or(0, |of| of.answers);
                    format!("only {answers} of its answers are not_met; it takes {NOT_METS}")
                }
                Missing::Below => "no example lies below it, so it separates nothing".to_owned(),
            };
            let missing: Vec<String> = missing.iter().map(words).collect();
            let missing = missing.join(", and ");
            (format!("none. At {value}, {right} of {yes} answers with yes are right, but {missing} ({on})."), false)
        }
    };
    match saved {
        Some(value) if !is_saved => format!("{text} {value} was saved before and still counts."),
        _ => text,
    }
}
