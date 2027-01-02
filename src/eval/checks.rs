//! `kuang eval checks`: asks each judge alone about examples whose right answer is known, and counts.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::builder::{PossibleValuesParser, TypedValueParser};
use clap::{Args, ValueEnum};
use oc_kit::identity::users;
use serde::{Deserialize, Serialize};

use super::{median, millis};
use crate::beside_service;
use crate::checks::{self, Decider, Evidence, Judges, Matter, Wordings, decide, likeliest};
use crate::config::{APP, Settings, secrets};
use crate::config_file::{read, settings};
use crate::db::{self, Use};
use crate::error::Error;
use crate::llm::{Allowance, DecisionClient, LlmError, NamedBackend, Pool, PoolError};
use crate::store::{CheckAnswer, Judged, Question, Store};
use crate::tools::redact::Redactor;

const STARTERS: &str = include_str!("../../evals/checks.jsonl");
const MATTERS: &str = include_str!("../../evals/matters.jsonl");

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
/// So many requests to language models are allowed for each example, because one can be refused or come too early.
const REPEATED: u64 = 2;
/// After so many failures in a row a judge will not answer the others either.
const FAILURES: usize = 3;

#[derive(Debug, Args)]
pub struct Options {
    /// Whom to ask [default: the language model and, if one is set, the decision model].
    #[arg(long)]
    judge: Option<Asked>,
    /// Only this question.
    #[arg(long, value_parser = PossibleValuesParser::new(Topic::all().map(Topic::as_str))
        .try_map(|name| name.parse::<Topic>()))]
    question: Option<Topic>,
    /// At most this many examples of each question, those that you have marked first. Each takes a request to each judge.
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

/// What is asked: whether an answer is right, or something about what Kuang learns and plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(untagged)]
pub(crate) enum Topic {
    Check(Question),
    Matter(Matter),
}

impl Topic {
    pub(crate) fn all() -> impl Iterator<Item = Self> {
        Question::ALL.into_iter().map(Self::Check).chain(Matter::ALL.into_iter().map(Self::Matter))
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Check(question) => question.as_str(),
            Self::Matter(matter) => matter.as_str(),
        }
    }

    /// With more than one answer that is no yes, or more than one that is none.
    pub(crate) fn has_several(self) -> bool {
        matches!(
            self,
            Self::Check(Question::Objective | Question::FollowUp) | Self::Matter(Matter::Relation | Matter::MissedTask)
        )
    }
}

impl FromStr for Topic {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        let found = Self::all().find(|topic| topic.as_str() == name);
        found.ok_or_else(|| Error::Config("There is no such question.".into()))
    }
}

/// One of the examples of the checks that come with Kuang.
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

/// One of those for the questions about what Kuang learns and plans.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatterStarter {
    pub question: Matter,
    pub evidence: String,
    /// Empty where the question is about the evidence.
    pub about: String,
    /// The right one.
    pub answer: String,
    /// The language, and what is special about it.
    pub note: String,
}

impl MatterStarter {
    pub(crate) fn asked(&self) -> checks::Asked<'_> {
        checks::Asked { matter: self.question, about: &self.about }
    }
}

pub fn matters() -> Result<Vec<MatterStarter>, Error> {
    let read = |(index, line)| {
        serde_json::from_str(line)
            .map_err(|error| Error::Config(format!("Line {} of evals/matters.jsonl is broken: {error}.", index + 1)))
    };
    MATTERS.lines().enumerate().map(read).collect()
}

enum Case {
    Check(Question, Evidence),
    Matter(MatterStarter),
}

struct Example {
    case: Case,
    right: String,
    /// The owner has marked it.
    own: bool,
}

impl Example {
    fn topic(&self) -> Topic {
        match &self.case {
            Case::Check(question, _) => Topic::Check(*question),
            Case::Matter(starter) => Topic::Matter(starter.question),
        }
    }

    /// Asked with the backends of the role `memory`.
    fn is_background(&self) -> bool {
        matches!(self.topic(), Topic::Matter(matter) if !is_asked_in_chats(matter))
    }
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
    answer: Option<String>,
    probabilities: Option<BTreeMap<String, f64>>,
    took: Duration,
}

#[derive(Debug, Serialize)]
struct Row {
    question: Topic,
    wording: String,
    judge: Judged,
    examples: usize,
    /// Those of the examples that the owner has marked.
    own: usize,
    right: usize,
    /// Of the objective, `met` counts as yes and the two others as no; of a relation, `different` as no and the four
    /// others as yes; of a missed task, `continue` as no.
    wrong_yes: usize,
    wrong_no: usize,
    /// `not_met` and `blocked` taken for each other, or two of the relations that count as yes.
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
    /// Why a judge has not answered everything. It only has the questions here that it had finished.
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
    let mut settings = settings(&cfg)?;
    let (language, decision) = wanted(options, &settings)?;
    let pool = db::open_as_it_is(&data, Use::Read).await?;
    // `app.owner` names one account, so there is one owner. Without that account, only the examples of Kuang are asked.
    let owner = users::by_username(&pool, settings.owner.trim()).await?.map(|user| user.id);
    let store = Store::new(pool);
    let wordings = Wordings::load(&data)?;
    let examples = examples(&store, owner, &wordings, options).await?;
    let redactor = Redactor::new(secrets(&cfg, &settings));
    let allowance = Arc::new(Allowance::new(REPEATED * u64::try_from(examples.len()).unwrap_or(u64::MAX / REPEATED)));
    for backend in &mut settings.backends {
        backend.allowance = Some(allowance.clone());
    }
    let judges = Judges::new(&data, &settings, store.clone(), redactor.clone())?;
    let roles = &settings.roles;
    let (judging, remembering) = if language {
        (backends(&settings, roles.for_checks())?, backends(&settings, roles.for_memory())?)
    } else {
        (Pool::new(Vec::new()), Pool::new(Vec::new()))
    };
    let client = settings.decision.as_ref().map(DecisionClient::new).transpose()?.map(Arc::new);
    let decider = |language: &Pool| {
        Decider::new(client.clone(), language.clone(), &data, &settings, store.clone(), redactor.clone())
    };
    let (in_chats, in_background) = (decider(&judging)?, decider(&remembering)?);
    // As the server asks them.
    let decider = |matter: Matter| if is_asked_in_chats(matter) { &in_chats } else { &in_background };

    announce(&examples, &judging, &remembering, &judges, &settings, (allowance.most(), decision));
    if owner.is_none() {
        eprintln!(
            "There is no account with the name {} from app.owner, so only the examples of Kuang are asked.",
            settings.owner.trim()
        );
    }
    let mut by_decision = Asking::new("decision", async |example: &Example| {
        let asked = match &example.case {
            Case::Check(question, evidence) => judges.ask_decision_alone(evidence, *question).await,
            Case::Matter(starter) => {
                decider(starter.question).ask_decision_alone(&starter.evidence, starter.asked()).await
            }
        };
        let probabilities = asked.map_err(|error| {
            let sentence = match error {
                LlmError::Unreachable => " cannot be reached. Check that it is running.".to_owned(),
                LlmError::Unauthorized => " refused the key. Check app.decision.api_key.".to_owned(),
                ref other => format!(" gave no answer: {other}"),
            };
            let host = judges.decision_host().unwrap_or_default();
            (format!("The decision model at {host}{sentence}"), error)
        })?;
        let likeliest = probabilities.as_ref().and_then(|of| match example.topic() {
            Topic::Check(question) => likeliest(question, of).map(|answer| answer.to_string()),
            Topic::Matter(matter) => matter.answer(of, None),
        });
        Ok((likeliest, probabilities))
    });
    let mut answered: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_language = Asking::new("language", async |example: &Example| {
        // No other one will get an answer then either.
        let failed = |failure: PoolError| match allowance.exceeded() {
            Some(why) => (why, LlmError::Unreachable),
            None => (failure.to_string(), failure.error),
        };
        let (answer, backend) = match &example.case {
            Case::Check(question, evidence) => {
                let asked = judges.ask_language_alone(evidence, *question, &judging).await;
                let (answer, backend) = asked.map_err(failed)?;
                let answer = Some(answer).filter(|answer| *answer != CheckAnswer::Unknown);
                (answer.map(|answer| answer.to_string()), backend.unwrap_or_default())
            }
            Case::Matter(starter) => {
                let decider = decider(starter.question);
                decider.ask_language_alone(&starter.evidence, starter.asked()).await.map_err(failed)?
            }
        };
        *answered.entry(backend).or_default() += 1;
        Ok((answer, None))
    });
    // One for each model first, so that it is known at once if any of them cannot be reached.
    if decision && let Some(first) = examples.first() {
        by_decision.ask(0, first).await.map_err(Error::Config)?;
    }
    if language {
        for in_background in [false, true] {
            let is_of_these = |example: &Example| example.is_background() == in_background;
            if let Some((index, first)) = examples.iter().enumerate().find(|(_, example)| is_of_these(example)) {
                by_language.ask(index, first).await.map_err(Error::Config)?;
            }
        }
    }
    let by_decision = if decision { Some(by_decision.all(&examples).await) } else { None };
    let by_language = if language { Some(by_language.all(&examples).await) } else { None };

    let wording = |topic: Topic| match topic {
        Topic::Check(question) => wordings.hash(question).to_owned(),
        Topic::Matter(matter) => decider(matter).wording(matter).to_owned(),
    };
    let mut report = Report::default();
    if let Some((said, failure)) = by_language {
        report.results = counted(&finished(&examples, &said), Judged::Language, &wording);
        report.backends = answered;
        report.failed.extend(failure.map(|sentence| ("language", sentence)));
    }
    if let (Some((said, failure)), Some(settings)) = (by_decision, &settings.decision) {
        let pairs = finished(&examples, &said);
        let mut rows = counted(&pairs, Judged::Decision, &wording);
        for row in &mut rows {
            // It takes marks of the owner, and nobody marks the other questions. A choice of four has none either.
            if let Topic::Check(question) = row.question
                && question != Question::FollowUp
            {
                row.threshold = Some(threshold(&store, &settings.model, question, row, &pairs).await?);
            }
        }
        if !rows.is_empty() {
            report.decision_model = Some(settings.model.clone());
        }
        report.results.extend(rows);
        report.failed.extend(failure.map(|sentence| ("decision", sentence)));
    }
    report.results.sort_by_key(|row| row.question);

    let saves = options.save && !report.failed.contains_key("decision");
    let saved = match &report.decision_model {
        Some(model) if saves => save(&data, model, &mut report.results).await,
        _ => Ok(()),
    };
    // Also if something went wrong, because the results took long.
    if !report.results.is_empty() {
        if options.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(oc_kit::OcError::internal)?);
        } else {
            print!("{}", written(&report, saves && saved.is_ok()));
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
    if options.save && matches!(options.question, Some(Topic::Matter(_) | Topic::Check(Question::FollowUp))) {
        return Err(Error::Config(
            "Only the questions of the checks have thresholds to save; leave out --save.".into(),
        ));
    }
    if options.save && !decision {
        return Err(Error::Config(
            "Only a decision model has thresholds to save; set one under app.decision and ask it.".into(),
        ));
    }
    Ok((language, decision))
}

/// Asked with the backends of the role `checks`. The others are asked in the background, with those of `memory`.
pub(crate) fn is_asked_in_chats(matter: Matter) -> bool {
    matter == Matter::Planted
}

/// Those with these names, as the server puts them together.
fn backends(settings: &Settings, names: &[String]) -> Result<Pool, Error> {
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
    let is_wanted = |topic: Topic| options.question.is_none_or(|only| only == topic);
    let mut examples = Vec::new();
    for question in Question::ALL.into_iter().filter(|question| is_wanted(Topic::Check(*question))) {
        let marked = match owner {
            Some(owner) => store.marked_checks(owner, question, wordings.hash(question)).await?,
            None => Vec::new(),
        };
        let own = marked.iter().map(|(evidence, right)| (evidence, *right, true));
        let of_question = starters.iter().filter(|starter| starter.question == question);
        let others = of_question.map(|starter| (&starter.evidence, starter.answer, false));
        examples.extend(own.chain(others).take(limit).map(|(evidence, right, own)| Example {
            case: Case::Check(question, Evidence::read(evidence)),
            right: right.to_string(),
            own,
        }));
    }
    let matters = matters()?;
    for matter in Matter::ALL.into_iter().filter(|matter| is_wanted(Topic::Matter(*matter))) {
        let of_matter = matters.iter().filter(|starter| starter.question == matter).take(limit);
        examples.extend(of_matter.map(|starter| Example {
            case: Case::Matter(starter.clone()),
            right: starter.answer.clone(),
            own: false,
        }));
    }
    Ok(examples)
}

/// On standard error, so that standard output has only the result.
fn announce(
    examples: &[Example],
    judging: &Pool,
    remembering: &Pool,
    judges: &Judges,
    settings: &Settings,
    (most, decision): (u64, bool),
) {
    let count = examples.len();
    let own = examples.iter().filter(|example| example.own).count();
    eprintln!("{count} examples, {own} of them with parts of your own conversations.");
    let hosts = |pool: &Pool| {
        let hosts: Vec<String> = pool.hosts().map(|(name, host)| format!("{name} at {host}")).collect();
        hosts.join(", or if that fails ")
    };
    let background = examples.iter().filter(|example| example.is_background()).count();
    let (judging, remembering) = (hosts(judging), hosts(remembering));
    let parts = if judging == remembering {
        vec![(count, judging)]
    } else {
        vec![(count - background, judging), (background, remembering)]
    };
    let mut asks_language = false;
    for (count, hosts) in parts.into_iter().filter(|(count, hosts)| *count > 0 && !hosts.is_empty()) {
        eprintln!("Language model: {count} requests to {hosts}.");
        asks_language = true;
    }
    if asks_language {
        eprintln!("That can become at most {most}, if some have to be made again. --limit asks about fewer examples.");
    }
    if let (Some(host), Some(settings), true) = (judges.decision_host(), &settings.decision, decision) {
        eprintln!("Decision model: at most {count} requests to {} at {host}.", settings.model);
    }
}

type Answer = (Option<String>, Option<BTreeMap<String, f64>>);

/// One judge at work, one request after the other, so that the times are those of a single one.
struct Asking<F> {
    judge: &'static str,
    one: F,
    /// By the place of the example.
    said: BTreeMap<usize, Said>,
    /// In a row.
    failures: usize,
}

impl<F: AsyncFnMut(&Example) -> Result<Answer, (String, LlmError)>> Asking<F> {
    fn new(judge: &'static str, one: F) -> Self {
        Self { judge, one, said: BTreeMap::new(), failures: 0 }
    }

    /// An error if the judge will not answer the others either.
    async fn ask(&mut self, index: usize, example: &Example) -> Result<(), String> {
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
        self.said.insert(index, Said { answer, probabilities, took });
        Ok(())
    }

    /// Those that were not asked already, and why it ended before the last one if it did.
    async fn all(mut self, examples: &[Example]) -> (BTreeMap<usize, Said>, Option<String>) {
        for (index, example) in examples.iter().enumerate() {
            if !self.said.contains_key(&index)
                && let Err(sentence) = self.ask(index, example).await
            {
                return (self.said, Some(sentence));
            }
            if examples.get(index + 1).is_none_or(|next| next.topic() != example.topic()) {
                eprintln!("{}: {} is done, {} of {}.", self.judge, example.topic().as_str(), index + 1, examples.len());
            }
        }
        (self.said, None)
    }
}

pub(crate) fn is_yes(answer: &str) -> bool {
    !["no", "not_met", "blocked", "different", "corrects", "repeats", "other", "continue"].contains(&answer)
}

/// The examples of the questions that were asked about all of theirs, each with what was said to it.
fn finished<'a>(examples: &'a [Example], said: &'a BTreeMap<usize, Said>) -> Vec<(&'a Example, &'a Said)> {
    let all: Vec<(&Example, Option<&Said>)> =
        examples.iter().enumerate().map(|(index, example)| (example, said.get(&index))).collect();
    let of_question = all.chunk_by(|(one, _), (next, _)| one.topic() == next.topic());
    let whole = of_question.filter(|pairs| pairs.iter().all(|(_, said)| said.is_some()));
    whole.flatten().filter_map(|(example, said)| Some((*example, (*said)?))).collect()
}

/// A row for each question, in the order of the examples.
fn counted(pairs: &[(&Example, &Said)], judge: Judged, wording: &dyn Fn(Topic) -> String) -> Vec<Row> {
    let row = |pairs: &[(&Example, &Said)]| {
        let question = pairs[0].0.topic();
        let count = |fits: &dyn Fn(&str, &str) -> bool| {
            let fits = |(example, said): &&(&Example, &Said)| {
                said.answer.as_ref().is_some_and(|answer| fits(answer, &example.right))
            };
            pairs.iter().filter(fits).count()
        };
        Row {
            question,
            wording: wording(question),
            judge,
            examples: pairs.len(),
            own: pairs.iter().filter(|(example, _)| example.own).count(),
            right: count(&|answer, right| answer == right),
            wrong_yes: count(&|answer, right| is_yes(answer) && !is_yes(right)),
            wrong_no: count(&|answer, right| !is_yes(answer) && is_yes(right)),
            mixed_up: count(&|answer, right| answer != right && is_yes(answer) == is_yes(right)),
            unusable: pairs.iter().filter(|(_, said)| said.answer.is_none()).count(),
            median_ms: median(pairs.iter().map(|(_, said)| millis(said.took)).collect()),
            threshold: None,
        }
    };
    pairs.chunk_by(|(one, _), (next, _)| one.topic() == next.topic()).map(row).collect()
}

async fn threshold(
    store: &Store,
    model: &str,
    question: Question,
    row: &Row,
    pairs: &[(&Example, &Said)],
) -> Result<Threshold, Error> {
    let yes = if question == Question::Objective { CheckAnswer::Met } else { CheckAnswer::Yes };
    let rate = |(example, said): &(&Example, &Said)| {
        let probabilities = said.probabilities.as_ref()?;
        let probability = *probabilities.get(yes.as_str())?;
        // What the server decides below a threshold; none is as high as this.
        let below = decide(question, probabilities, f64::INFINITY);
        let not_met = (below == Some(CheckAnswer::NotMet)).then_some(example.right == CheckAnswer::NotMet.as_str());
        Some(Rated { probability, is_yes: is_yes(&example.right), own: example.own, not_met })
    };
    let of_question = pairs.iter().filter(|(example, _)| example.topic() == Topic::Check(question));
    let rated: Vec<Rated> = of_question.filter_map(rate).collect();
    Ok(Threshold {
        proposed: propose(question, &rated),
        examples: rated.len(),
        own: rated.iter().filter(|one| one.own).count(),
        saved: store.threshold(model, question, &row.wording).await?,
    })
}

async fn save(data: &Path, model: &str, rows: &mut [Row]) -> Result<(), Error> {
    let store = Store::new(db::open_as_it_is(data, Use::Write).await?);
    for row in rows {
        let Topic::Check(question) = row.question else { continue };
        let Some(Threshold { proposed: Proposal::Threshold { value, .. }, examples, saved, .. }) = &mut row.threshold
        else {
            continue;
        };
        let count = u32::try_from(*examples).unwrap_or(u32::MAX);
        store.save_threshold(model, question, &row.wording, *value, count).await?;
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
        let mixed_up = if row.question.has_several() { row.mixed_up.to_string() } else { "-".to_owned() };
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
    let has = |fits: &dyn Fn(Topic) -> bool| report.results.iter().any(|row| fits(row.question));
    let objective = Topic::Check(Question::Objective);
    if has(&|topic| topic == objective) {
        text.push_str(
            "\nOf the objective, met counts as yes. Mixed up are not_met and blocked taken for each other.\n",
        );
    }
    if has(&|topic| topic == Topic::Check(Question::FollowUp)) {
        text.push_str("\nOf follow_up, accepts counts as yes. Mixed up are the three others taken for each other.\n");
    }
    if has(&|topic| topic == Topic::Matter(Matter::Relation)) {
        text.push_str(
            "\nOf relation, different counts as no and the others as yes. Mixed up are these taken for each other.\n",
        );
    }
    if has(&|topic| topic == Topic::Matter(Matter::MissedTask)) {
        text.push_str(
            "\nOf missed_task, continue counts as no. Mixed up are rewrite and pause taken for each other.\n",
        );
    }
    if has(&|topic| matches!(topic, Topic::Check(_)) && topic != objective) {
        text.push_str(
            "\nHalf of the examples of Kuang are yes, far more than in real use, so there more of the answers with yes \
             are wrong than measured here.\n",
        );
    } else if has(&|topic| topic == objective) {
        text.push_str(
            "\nA third of the examples of Kuang are met, so where fewer are, more of the answers with met are wrong \
             than measured here.\n",
        );
    }
    if has(&|topic| matches!(topic, Topic::Matter(_))) {
        text.push_str(
            "\nThe questions from about_user on are about what Kuang learns and plans. There are few examples of each, \
             half of them no, so a small difference says little.\n",
        );
    }
    if !report.backends.is_empty() {
        let answers: Vec<String> = report.backends.iter().map(|(name, count)| format!("{count} from {name}")).collect();
        let _ = writeln!(text, "\nAnswers of the language model: {}.", answers.join(", "));
    }
    if let Some(model) = &report.decision_model {
        text.push_str("\nThe decision model is counted above with what it finds likeliest.");
        if !has(&|topic| matches!(topic, Topic::Check(_))) {
            text.push_str(" These questions have no thresholds.\n");
            return text;
        }
        let of_objective = if has(&|topic| topic == objective) {
            format!(
                ". Of the objective, it also has to give at least {NOT_METS} answers with not_met, and at least \
                 {RIGHT_PERCENT}% of these have to be right"
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            text,
            " A threshold for {model} is the lowest probability at which at least {RIGHT_PERCENT}% of its answers with \
             yes are right and enough examples show it{of_objective}:\n"
        );
        for row in &report.results {
            if let Some(threshold) = &row.threshold {
                let _ = writeln!(text, "{}: {}", row.question.as_str(), proposed(threshold));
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
