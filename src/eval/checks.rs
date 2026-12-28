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

use crate::checks::{Evidence, Judges, Wordings, likeliest};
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
/// Of the answers with yes, how many have to be right.
const RIGHT_PERCENT: usize = 90;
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
    /// Save the proposed thresholds. Nothing else is ever changed.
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
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Proposal {
    Threshold {
        value: f64,
        /// How many examples reach it, and how many of these rightly.
        yes: usize,
        right: usize,
        /// Those that do not reach it although yes is right.
        missed: usize,
    },
    TooFewExamples,
    /// At no value are enough of the answers with yes right.
    NotSeparated,
}

/// The lowest probability at which enough of the answers with yes are right.
pub fn propose(rated: &[Rated]) -> Proposal {
    if rated.len() < EXAMPLES || rated.iter().filter(|one| one.own).count() < OWN {
        return Proposal::TooFewExamples;
    }
    let mut rated = rated.to_vec();
    rated.sort_by(|one, other| other.probability.total_cmp(&one.probability));
    let all = rated.iter().filter(|one| one.is_yes).count();
    let (mut yes, mut right) = (0, 0);
    let mut lowest = Proposal::NotSeparated;
    // Equal ones reach a threshold together.
    for equal in rated.chunk_by(|one, next| one.probability == next.probability) {
        yes += equal.len();
        right += equal.iter().filter(|one| one.is_yes).count();
        if right * 100 >= yes * RIGHT_PERCENT {
            lowest = Proposal::Threshold { value: equal[0].probability, yes, right, missed: all - right };
        }
    }
    lowest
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
}

pub async fn run(config: Option<&Path>, options: &Options) -> Result<(), Error> {
    let cfg = read(config, false)?;
    let settings = settings(&cfg)?;
    let (language, decision) = wanted(options, &settings)?;
    let data = cfg.data_dir(APP);
    if !db::exists(&data)? {
        return Err(Error::Config(format!(
            "There is no database in {}. Start the server once; if its data is elsewhere, name that folder in \
             KUANG__DATA_DIR, which is /var/lib/kuang for the systemd service.",
            data.display()
        )));
    }
    let pool = db::open_as_it_is(&data, Use::Read).await?;
    // `app.owner` names one account, so there is one owner. Without that account, only the examples of Kuang are asked.
    let owner = users::by_username(&pool, settings.owner.trim()).await?.map(|user| user.id);
    let store = Store::new(pool);
    let wordings = Wordings::load(&data)?;
    let examples = examples(&store, owner, &wordings, options).await?;
    let judges = Judges::new(&data, &settings, store.clone(), Redactor::new(secrets(&cfg, &settings)))?;
    let backends = if language { backends(&settings)? } else { Pool::new(Vec::new()) };

    announce(&examples, &backends, &judges, &settings, decision);
    let mut report = Report::default();
    // First, because it is the faster one, so that it is soon known if either cannot be reached.
    let mut rows = Vec::new();
    if let Some(settings) = settings.decision.as_ref().filter(|_| decision) {
        let said = ask(&examples, "decision", async |example: &Example| {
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
        })
        .await?;
        rows = counted(&examples, &said, Judged::Decision, &wordings);
        for row in &mut rows {
            row.threshold = Some(threshold(&store, &settings.model, row, &examples, &said).await?);
        }
        report.decision_model = Some(settings.model.clone());
    }
    if language {
        let answered = &mut report.backends;
        let said = ask(&examples, "language", async |example: &Example| {
            let asked = judges.ask_language_alone(&example.evidence, example.question, &backends).await;
            let (answer, backend) = asked.map_err(|failure| (failure.to_string(), failure.error))?;
            *answered.entry(backend.unwrap_or_default()).or_default() += 1;
            Ok((Some(answer).filter(|answer| *answer != CheckAnswer::Unknown), None))
        })
        .await?;
        rows.splice(..0, counted(&examples, &said, Judged::Language, &wordings));
    }
    rows.sort_by_key(|row| row.question);
    report.results = rows;

    if options.save
        && let Some(model) = &report.decision_model
    {
        save(&data, model, &mut report.results).await?;
    }
    if options.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(oc_kit::OcError::internal)?);
    } else {
        print!("{}", written(&report, options.save));
    }
    Ok(())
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
        eprintln!("Language model: {count} requests to {}.", hosts.join(", or if that fails "));
    }
    if let (Some(host), Some(settings), true) = (judges.decision_host(), &settings.decision, decision) {
        eprintln!("Decision model: {count} requests to {} at {host}.", settings.model);
    }
}

type Answer = (Option<CheckAnswer>, Option<BTreeMap<String, f64>>);

/// One request after the other, so that the times are those of a single one.
async fn ask(
    examples: &[Example],
    judge: &str,
    mut one: impl AsyncFnMut(&Example) -> Result<Answer, (String, LlmError)>,
) -> Result<Vec<Said>, Error> {
    let mut said = Vec::with_capacity(examples.len());
    let mut failures = 0;
    for of_question in examples.chunk_by(|one, next| one.question == next.question) {
        for example in of_question {
            let began = Instant::now();
            let asked = one(example).await;
            let took = began.elapsed();
            let (answer, probabilities) = match asked {
                Ok(answer) => {
                    failures = 0;
                    answer
                }
                Err((sentence, error)) => {
                    // An example that is too long says nothing about the next one.
                    failures += usize::from(error != LlmError::ContextTooLarge);
                    if matches!(error, LlmError::Unreachable | LlmError::Unauthorized) {
                        return Err(Error::Config(sentence));
                    }
                    if failures == FAILURES {
                        return Err(Error::Config(format!("{sentence} This was the third failure in a row.")));
                    }
                    (None, None)
                }
            };
            said.push(Said { answer, probabilities, took });
        }
        eprintln!("{judge}: {} is done, {} of {}.", of_question[0].question, said.len(), examples.len());
    }
    Ok(said)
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
            median_ms: median(pairs.iter().map(|(_, said)| said.took).collect()),
            threshold: None,
        }
    };
    pairs.chunk_by(|(one, _), (next, _)| one.question == next.question).map(row).collect()
}

fn median(mut times: Vec<Duration>) -> u64 {
    times.sort_unstable();
    let middle = |index: usize| times.get(index).copied().unwrap_or_default();
    let median = (middle(times.len().saturating_sub(1) / 2) + middle(times.len() / 2)) / 2;
    u64::try_from(median.as_millis()).unwrap_or(u64::MAX)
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
        let probability = *said.probabilities.as_ref()?.get(yes.as_str())?;
        Some(Rated { probability, is_yes: is_yes(example.right), own: example.own })
    };
    let of_question = examples.iter().zip(said).filter(|(example, _)| example.question == row.question);
    let rated: Vec<Rated> = of_question.filter_map(rate).collect();
    Ok(Threshold {
        proposed: propose(&rated),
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
    if !report.backends.is_empty() {
        let answers: Vec<String> = report.backends.iter().map(|(name, count)| format!("{count} from {name}")).collect();
        let _ = writeln!(text, "\nAnswers of the language model: {}.", answers.join(", "));
    }
    if let Some(model) = &report.decision_model {
        let _ = writeln!(
            text,
            "\nThe decision model is counted above with what it finds likeliest. A threshold for {model} is the lowest \
             probability at which at least {RIGHT_PERCENT}% of its answers with yes are right:\n"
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
        Proposal::Threshold { value, yes, right, missed } => (
            format!("{value}. Of {yes} answers with yes, {right} are right, and {missed} are missed ({on})."),
            *saved == Some(*value),
        ),
        Proposal::TooFewExamples => {
            (format!("none yet. It takes {EXAMPLES} examples, {OWN} of them with your mark; there are {on}."), false)
        }
        Proposal::NotSeparated => (format!("none. The model does not separate the cases ({on})."), false),
    };
    match saved {
        Some(value) if !is_saved => format!("{text} {value} was saved before and still counts."),
        _ => text,
    }
}
