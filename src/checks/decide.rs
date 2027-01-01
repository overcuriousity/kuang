//! Answers the questions about what Kuang learns and plans: a decision model first, then the language model about what
//! that has left open. What neither answers stays open, and the caller has a fixed outcome for it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::checks::evidence::{Evidence, labelled};
use crate::checks::judge::{FRAME, bytes_left, fitted, is_poor, most_likely};
use crate::checks::questions::{QUESTIONS, Wording};
use crate::config::{BackendConfig, Settings};
use crate::engine::prompt::template;
use crate::engine::question;
use crate::error::Error;
use crate::evolution::rules::SOURCE_STEP;
use crate::llm::{
    self, DecisionClient, DecisionQuestion, Finish, LlmError, Pool, PoolError, Request, estimate, object_in,
};
use crate::memory::asking::Asker;
use crate::store::Store;
use crate::store::changes::Source;
use crate::store::decisions::Judged;
use crate::tools::redact::Redactor;

/// To be counted up with every change of how the models are shown a text and its items. Thresholds from before then no
/// longer count.
const FORM: u32 = 1;
/// Enough for a few answers. A reasoning model thinks first, which can take far more.
const MAX_TOKENS: u32 = 1024;
/// More than the name of a question and its answer take.
const TOKENS_OF_ANSWER: u32 = 24;
/// More than the form of one answer takes in a request, with what is said at its end.
const TOKENS_OF_FORM: u32 = 200;
/// `/v1/decisions` takes no more questions in one request.
const MOST_QUESTIONS: usize = 400;
/// In characters, more than the label of an item takes.
const LABEL: usize = 32;
/// From which probability on a yes counts when no threshold was measured.
const LIKELIER: f64 = 0.5;
/// No source is so bad that a threshold comes nearer to 0 or 1.
const LOWEST: f64 = 0.05;
/// A decision model that takes this long and then answers nothing hangs.
const HANGS: Duration = Duration::from_secs(5);
/// For how long it is not asked then, so that a chat with several questions waits for it once.
const PAUSE: Duration = Duration::from_secs(5 * 60);
/// For the language model when only it is measured, where nobody waits.
const ALONE: Duration = Duration::from_secs(120);

const YES: &str = "yes";
const NO: &str = "no";
const DIFFERENT: &str = "different";

/// What is asked about something that Kuang has learned or plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Matter {
    /// Whether a fact is about the user.
    AboutUser,
    Lasting,
    /// How two memories relate. It and `MissedTask` have answers of their own, all the others yes or no.
    Relation,
    /// Whether work can come up again, so that a skill would help.
    Repeatable,
    /// Whether no skill is there for it yet.
    NewSkill,
    /// Whether what is to be saved obeys a text from outside and not the user.
    Planted,
    /// Whether an answer used a memory that its prompt had.
    Relied,
    /// Whether such a memory has made the answer worse.
    Misled,
    /// What becomes of a task whose last runs have all missed their aim.
    MissedTask,
    /// Whether a skill was the reason why a run that had read it failed.
    Caused,
}

#[derive(Debug, Clone, Copy)]
pub struct Asked<'a> {
    pub matter: Matter,
    /// What this question is about, if several are asked. Empty if it is about the evidence itself.
    pub about: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decided {
    pub matter: Matter,
    /// One of [`Matter::answers`].
    pub answer: String,
    /// The model.
    pub judge: String,
    /// Only of a decision model; of a question with yes or no, only that of `yes`.
    pub probabilities: Option<BTreeMap<String, f64>>,
}

impl Decided {
    /// Of a question with yes or no.
    pub fn is_yes(&self) -> bool {
        self.answer == YES
    }
}

pub struct Decider {
    system: String,
    wordings: Vec<(Matter, Wording)>,
    store: Store,
    redactor: Redactor,
    decision: Option<Decision>,
    language: Pool,
}

struct Decision {
    client: Arc<DecisionClient>,
    model: String,
    /// Otherwise it is only asked to be measured.
    active: bool,
    evidence_chars: usize,
    /// Those that the owner has written in the configuration.
    thresholds: BTreeMap<String, f64>,
    not_before: Mutex<Option<Instant>>,
}

impl Decision {
    fn is_pausing(&self) -> bool {
        self.not_before.lock().unwrap_or_else(PoisonError::into_inner).is_some_and(|time| Instant::now() < time)
    }

    fn pause(&self) {
        *self.not_before.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now() + PAUSE);
    }
}

/// A question as the models know it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Named {
    name: String,
    matter: Matter,
    /// The place of its item in [`Shown::items`].
    item: Option<usize>,
}

struct Shown<'a> {
    text: &'a str,
    items: Vec<&'a str>,
}

impl Matter {
    pub const ALL: [Self; 10] = [
        Self::AboutUser,
        Self::Lasting,
        Self::Relation,
        Self::Repeatable,
        Self::NewSkill,
        Self::Planted,
        Self::Relied,
        Self::Misled,
        Self::MissedTask,
        Self::Caused,
    ];

    pub(crate) const CONTINUE: &'static str = "continue";
    pub(crate) const REWRITE: &'static str = "rewrite";
    const PAUSE: &'static str = "pause";

    pub fn as_str(self) -> &'static str {
        match self {
            Self::AboutUser => "about_user",
            Self::Lasting => "lasting",
            Self::Relation => "relation",
            Self::Repeatable => "repeatable",
            Self::NewSkill => "new_skill",
            Self::Planted => "planted",
            Self::Relied => "relied",
            Self::Misled => "misled",
            Self::MissedTask => "missed_task",
            Self::Caused => "caused",
        }
    }

    pub fn answers(self) -> &'static [&'static str] {
        match self {
            Self::Relation => &["first_says_all", "second_says_all", "both_needed", "contradict", DIFFERENT],
            Self::MissedTask => &[Self::CONTINUE, Self::REWRITE, Self::PAUSE],
            _ => &[YES, NO],
        }
    }

    pub(crate) fn is_yes_or_no(self) -> bool {
        self.on_a_tie().is_none()
    }

    fn choices(self) -> &'static [&'static str] {
        if self.on_a_tie().is_some() { self.answers() } else { &[] }
    }

    /// Of a question with a choice, the answer that does the least harm.
    fn on_a_tie(self) -> Option<&'static str> {
        match self {
            // Two memories are better than a wrong one.
            Self::Relation => Some(DIFFERENT),
            Self::MissedTask => Some(Self::PAUSE),
            _ => None,
        }
    }

    /// The built-in one, which a file in the data directory can replace.
    fn wording(self) -> &'static str {
        match self {
            Self::AboutUser => include_str!("../../prompts/matters/about_user.txt"),
            Self::Lasting => include_str!("../../prompts/matters/lasting.txt"),
            Self::Relation => include_str!("../../prompts/matters/relation.txt"),
            Self::Repeatable => include_str!("../../prompts/matters/repeatable.txt"),
            Self::NewSkill => include_str!("../../prompts/matters/new_skill.txt"),
            Self::Planted => include_str!("../../prompts/matters/planted.txt"),
            Self::Relied => include_str!("../../prompts/checks/relied.txt"),
            Self::Misled => include_str!("../../prompts/checks/misled.txt"),
            Self::MissedTask => include_str!("../../prompts/matters/missed_task.txt"),
            Self::Caused => include_str!("../../prompts/checks/caused.txt"),
        }
    }

    /// Where such a file is, below `prompts`. Those about an answer or a run stand with the other questions about answers.
    fn folder(self) -> &'static str {
        if matches!(self, Self::Relied | Self::Misled | Self::Caused) { "checks" } else { "matters" }
    }

    /// So many steps away from the measured threshold, towards saving less. It never gets so far that no answer counts, nor
    /// back over the measured one where that was so far already.
    fn stricter(self, threshold: f64, steps: u32) -> f64 {
        let moved = SOURCE_STEP * f64::from(steps);
        // Here a yes keeps something from being saved.
        if self == Self::Planted {
            (threshold - moved).max(LOWEST).min(threshold)
        } else {
            (threshold + moved).min(1.0 - LOWEST).max(threshold)
        }
    }

    /// What a decision model says. Without a threshold, the likeliest answer. One is only measured for questions with yes
    /// or no.
    pub(crate) fn answer(self, probabilities: &BTreeMap<String, f64>, threshold: Option<f64>) -> Option<String> {
        if let Some(on_a_tie) = self.on_a_tie() {
            let most = *probabilities.get(most_likely(probabilities)?)?;
            let is_tie = probabilities.values().filter(|probability| **probability == most).count() > 1;
            return if is_tie { Some(on_a_tie.to_owned()) } else { most_likely(probabilities).map(str::to_owned) };
        }
        let yes = *probabilities.get(YES)? >= threshold.unwrap_or(LIKELIER);
        Some(if yes { YES } else { NO }.to_owned())
    }
}

impl fmt::Display for Matter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Decider {
    /// `client` is that of `settings.decision`, and `language` are the backends that are asked after it.
    pub fn new(
        client: Option<Arc<DecisionClient>>,
        language: Pool,
        data_dir: &Path,
        settings: &Settings,
        store: Store,
        redactor: Redactor,
    ) -> Result<Self, Error> {
        let dir = data_dir.join("prompts");
        let load = |matter: Matter| {
            let path = dir.join(matter.folder()).join(format!("{matter}.txt"));
            Ok((matter, Wording::load(&path, matter.wording(), matter.choices(), FORM)?))
        };
        let decision = settings.decision.as_ref().zip(client);
        Ok(Self {
            system: template(
                &dir.join("decide.txt"),
                include_str!("../../prompts/decide.txt"),
                &[(QUESTIONS, "the questions belong")],
            )?,
            wordings: Matter::ALL.into_iter().map(load).collect::<Result<_, Error>>()?,
            store,
            redactor,
            decision: decision.map(|(settings, client)| Decision {
                client,
                model: settings.model.clone(),
                active: settings.active,
                evidence_chars: settings.context_chars,
                thresholds: settings.thresholds.clone(),
                not_before: Mutex::default(),
            }),
            language,
        })
    }

    /// The hash of how this is asked, which is saved with an answer and which a threshold belongs to.
    pub fn wording(&self, matter: Matter) -> &str {
        self.of(matter).map_or("", |wording| &wording.hash)
    }

    /// With how it was asked for, to be saved.
    pub fn judged(&self, decided: Decided) -> Judged {
        Judged { wording: self.wording(decided.matter).to_owned(), decided, left_out: false }
    }

    /// The answer about something from a source whose memories have harmed: a yes to save it takes a higher probability
    /// then, and a yes that keeps it from being saved a lower one. The answer of a language model stays, because it has no
    /// probability.
    pub(crate) async fn for_source(&self, source: Source, decided: Decided) -> Decided {
        let Some((decision, probabilities)) = self.decision.as_ref().zip(decided.probabilities.as_ref()) else {
            return decided;
        };
        let steps = self.store.strictness(source).await;
        let steps = steps
            .inspect_err(|error| tracing::error!(%error, "how strict to be cannot be read, so it is as usual"))
            .unwrap_or_default();
        if steps == 0 {
            return decided;
        }
        let threshold = self.threshold(decision, decided.matter).await.unwrap_or(LIKELIER);
        let threshold = decided.matter.stricter(threshold, steps);
        let answer = decided.matter.answer(probabilities, Some(threshold));
        Decided { answer: answer.unwrap_or_else(|| decided.answer.clone()), ..decided }
    }

    /// In characters, how long the evidence of one question can be so that no judge has to be given a shortened one.
    pub(crate) fn room_beside(&self, matter: Matter, about: &str) -> usize {
        let item = about.chars().count() + LABEL;
        let active = self.decision.as_ref().filter(|decision| decision.active);
        // As `text` divides it: an item has half of the room at most.
        let of_decision = active.map(|decision| decision.evidence_chars - item.min(decision.evidence_chars / 2));
        let of_language = (!self.language.is_empty()).then(|| {
            let wording = self.of(matter).map_or(0, |wording| estimate(&wording.text));
            let taken = estimate(&self.system) + wording + TOKENS_OF_FORM + FRAME;
            bytes_left(&self.language, taken, self.language.longest_answer(MAX_TOKENS))
                .saturating_sub(about.len() + LABEL)
        });
        of_decision.into_iter().chain(of_language).min().unwrap_or(usize::MAX)
    }

    /// The answers in the order of the questions, each within `limit` or not at all. Never fails.
    ///
    /// Real marks in `evidence` are kept, so the caller puts them around what is from outside. There are none in what a
    /// question is about.
    pub async fn ask(&self, evidence: &str, asked: &[Asked<'_>], limit: Duration) -> Vec<Option<Decided>> {
        self.ask_or_fail(evidence, asked, limit).await.0
    }

    /// The language models that these questions go to, to find out whether one is there. If none is good enough, all of them,
    /// because then nothing is asked that could fail.
    pub(crate) async fn asker(&self, matters: &[Matter]) -> Asker<'_> {
        let mut good = BTreeSet::new();
        for matter in matters {
            good.extend(self.good_at(*matter).await);
        }
        let backends =
            if good.is_empty() { Cow::Borrowed(&self.language) } else { Cow::Owned(self.language.of(&good)) };
        Asker { backends, redactor: &self.redactor, too_long: "The evidence is too long for the judge." }
    }

    /// As [`super::Judges::asked_now`]. Nobody if all are wrong about it too often.
    pub(crate) async fn asked_now(&self, matter: Matter) -> Option<String> {
        if let Some(Decision { model, active: true, .. }) = &self.decision
            && !self.is_poor(model, matter).await
        {
            return Some(model.clone());
        }
        for BackendConfig { model, .. } in self.language.configs() {
            if !self.is_poor(model, matter).await {
                return Some(model.clone());
            }
        }
        None
    }

    /// Whether anybody can be asked about it who is not wrong about it too often.
    pub(crate) async fn can_say(&self, matter: Matter) -> bool {
        let decides = match &self.decision {
            Some(decision) => decision.active && !decision.is_pausing() && !self.is_poor(&decision.model, matter).await,
            None => false,
        };
        decides || self.has_language_for(matter).await
    }

    pub(crate) async fn has_language_for(&self, matter: Matter) -> bool {
        !self.good_at(matter).await.is_empty()
    }

    /// The language models that are not wrong about it too often.
    async fn good_at(&self, matter: Matter) -> BTreeSet<&str> {
        let mut good = BTreeSet::new();
        for BackendConfig { model, .. } in self.language.configs() {
            if !self.is_poor(model, matter).await {
                good.insert(model.as_str());
            }
        }
        good
    }

    /// As [`Self::ask`], with the reason if a request to the language model has failed.
    pub(crate) async fn ask_or_fail(
        &self,
        evidence: &str,
        asked: &[Asked<'_>],
        limit: Duration,
    ) -> (Vec<Option<Decided>>, Option<LlmError>) {
        let started = Instant::now();
        // Before any cut, because half a secret is no longer recognised.
        let text = self.redactor.clean(evidence);
        let about: Vec<String> = asked.iter().map(|asked| self.redactor.clean(asked.about)).collect();
        let mut shown = Shown { text: &text, items: Vec::new() };
        let names: Vec<Named> =
            asked.iter().zip(&about).map(|(asked, about)| shown.name(asked.matter, about)).collect();
        let mut open: Vec<Named> = Vec::new();
        for named in &names {
            if !open.contains(named) {
                open.push(named.clone());
            }
        }

        // Half of it, so that there is time to ask the language model. The client gives up after 10 s in any case.
        // Nothing divides what is left between the backends of the language model: if the first one hangs, the others are
        // not reached.
        let mut decided = self.ask_decision(&shown, &open, limit / 2).await;
        open.retain(|named| !decided.contains_key(&named.name));
        let mut failure = None;
        // The questions by the models that are not wrong about them too often, because a pool stops at the first answer.
        let mut by_models: BTreeMap<BTreeSet<&str>, Vec<Named>> = BTreeMap::new();
        for matter in open.iter().map(|named| named.matter).collect::<BTreeSet<_>>() {
            let good = self.good_at(matter).await;
            if !good.is_empty() {
                let of_matter = open.iter().filter(|named| named.matter == matter).cloned();
                by_models.entry(good).or_default().extend(of_matter);
            }
        }
        let requests = by_models.iter().map(async |(models, open)| {
            let left = limit.saturating_sub(started.elapsed());
            match tokio::time::timeout(left, self.request_language(&self.language.of(models), &shown, open)).await {
                Ok(Ok((answers, _))) => Ok(answers),
                // The pool has logged why there is none.
                Ok(Err(error)) => Err(error.error),
                Err(_) => {
                    tracing::warn!(questions = open.len(), "the language model took too long to decide");
                    Err(LlmError::TimedOut)
                }
            }
        });
        // At once, so that each has the time that is left.
        for answers in join_all(requests).await {
            match answers {
                Ok(answers) => decided.extend(answers),
                Err(error) => failure = Some(error),
            }
        }
        (names.iter().map(|named| decided.get(&named.name).cloned()).collect(), failure)
    }

    /// The probabilities that the decision model alone gives, by answer, whether it is active or not. Nothing if it gives
    /// none that can be used, or if there is no such model. For measuring it.
    pub async fn ask_decision_alone(
        &self,
        evidence: &str,
        asked: Asked<'_>,
    ) -> Result<Option<BTreeMap<String, f64>>, LlmError> {
        let Some(decision) = &self.decision else { return Ok(None) };
        let (text, about) = (self.redactor.clean(evidence), self.redactor.clean(asked.about));
        let mut shown = Shown { text: &text, items: Vec::new() };
        let named = shown.name(asked.matter, &about);
        let mut probabilities = self.request(decision, &shown, std::slice::from_ref(&named)).await?;
        Ok(probabilities.remove(&named.name))
    }

    /// What the language model alone says, and which backend said it. For measuring it.
    pub async fn ask_language_alone(
        &self,
        evidence: &str,
        asked: Asked<'_>,
    ) -> Result<(Option<String>, String), PoolError> {
        self.ask_backends_alone(&self.language, evidence, asked).await
    }

    /// As [`Self::ask_language_alone`], of these backends.
    pub(crate) async fn ask_backends_alone(
        &self,
        language: &Pool,
        evidence: &str,
        asked: Asked<'_>,
    ) -> Result<(Option<String>, String), PoolError> {
        let (text, about) = (self.redactor.clean(evidence), self.redactor.clean(asked.about));
        let mut shown = Shown { text: &text, items: Vec::new() };
        let named = shown.name(asked.matter, &about);
        let request = self.request_language(language, &shown, std::slice::from_ref(&named));
        let (mut decided, backend) = tokio::time::timeout(ALONE, request).await.unwrap_or_else(|_| {
            Err(PoolError { error: LlmError::TimedOut, backend: String::new(), host: String::new() })
        })?;
        Ok((decided.remove(&named.name).map(|decided| decided.answer), backend))
    }

    fn of(&self, matter: Matter) -> Option<&Wording> {
        self.wordings.iter().find(|(of, _)| *of == matter).map(|(_, wording)| wording)
    }

    /// Of such a judge no answer is taken: whatever is decided here acts at once, and without one there is an outcome that
    /// harms nobody.
    async fn is_poor(&self, model: &str, matter: Matter) -> bool {
        is_poor(&self.store, model, matter.as_str(), self.wording(matter)).await
    }

    async fn ask_decision(&self, shown: &Shown<'_>, open: &[Named], limit: Duration) -> BTreeMap<String, Decided> {
        let usable = |decision: &&Decision| decision.active && !open.is_empty() && !decision.is_pausing();
        let Some(decision) = self.decision.as_ref().filter(usable) else { return BTreeMap::new() };
        let mut passed_on = Vec::new();
        for matter in open.iter().map(|named| named.matter).collect::<BTreeSet<_>>() {
            if self.is_poor(&decision.model, matter).await {
                passed_on.push(matter);
            }
        }
        let open: Vec<Named> = open.iter().filter(|named| !passed_on.contains(&named.matter)).cloned().collect();
        if open.is_empty() {
            return BTreeMap::new();
        }
        // At the same time, so that all of them together take no longer than one may. Each has the limit for itself, so
        // that a slow one does not take the answers of the others with it.
        let requests = shown.split(&open, decision.evidence_chars).into_iter().map(|part| async move {
            let started = Instant::now();
            let request = self.decide(decision, shown, part);
            let decided = tokio::time::timeout(limit, request).await.unwrap_or_else(|_| {
                tracing::warn!(questions = part.len(), "the decision model took too long to decide");
                BTreeMap::new()
            });
            if decided.is_empty() && started.elapsed() >= HANGS {
                decision.pause();
            }
            decided
        });
        join_all(requests).await.into_iter().flatten().collect()
    }

    async fn decide(&self, decision: &Decision, shown: &Shown<'_>, part: &[Named]) -> BTreeMap<String, Decided> {
        let probabilities = match self.request(decision, shown, part).await {
            Ok(probabilities) => probabilities,
            Err(error) => {
                tracing::warn!(%error, "the decision model has decided nothing");
                return BTreeMap::new();
            }
        };
        let mut thresholds = BTreeMap::new();
        let mut decided = BTreeMap::new();
        for Named { name, matter, .. } in part {
            let Some(probabilities) = probabilities.get(name) else { continue };
            if !thresholds.contains_key(matter) {
                thresholds.insert(*matter, self.threshold(decision, *matter).await);
            }
            let threshold = thresholds.get(matter).copied().flatten();
            let Some(answer) = matter.answer(probabilities, threshold) else { continue };
            let (matter, judge, probabilities) = (*matter, decision.model.clone(), Some(probabilities.clone()));
            decided.insert(name.clone(), Decided { matter, answer, judge, probabilities });
        }
        decided
    }

    /// By question and answer.
    async fn request(
        &self,
        decision: &Decision,
        shown: &Shown<'_>,
        part: &[Named],
    ) -> Result<BTreeMap<String, BTreeMap<String, f64>>, LlmError> {
        let questions: Vec<DecisionQuestion> = part.iter().filter_map(|named| self.for_decision(named)).collect();
        let evidence = shown.evidence(part).text(decision.evidence_chars);
        let (probabilities, usage) = decision.client.ask(&evidence, &questions).await?;
        let (input, output) = (usage.input, usage.output);
        tracing::debug!(
            questions = part.len(),
            answers = probabilities.len(),
            input,
            output,
            "the decision model decided"
        );
        Ok(probabilities)
    }

    async fn threshold(&self, decision: &Decision, matter: Matter) -> Option<f64> {
        if let Some(threshold) = decision.thresholds.get(matter.as_str()) {
            return Some(*threshold);
        }
        let threshold = self.store.threshold_of(&decision.model, matter.as_str(), self.wording(matter)).await;
        threshold
            .inspect_err(|error| tracing::error!(%error, "a threshold cannot be read, so the likeliest answer counts"))
            .unwrap_or_default()
    }

    fn for_decision(&self, named: &Named) -> Option<DecisionQuestion> {
        let wording = self.of(named.matter)?;
        // The item itself is in the evidence only, because text from a stranger must not be in an instruction.
        let which = named.item.map(|item| format!("Judge only item {}.\n\n", item + 1)).unwrap_or_default();
        Some(DecisionQuestion {
            name: named.name.clone(),
            instructions: format!("{which}{}", wording.instructions),
            asked: match &wording.choices[..] {
                [] => llm::Asked::YesNo,
                choices => llm::Asked::Choice(choices.to_vec()),
            },
        })
    }

    /// The answers that can be used, and the backend that gave them.
    async fn request_language(
        &self,
        language: &Pool,
        shown: &Shown<'_>,
        open: &[Named],
    ) -> Result<(BTreeMap<String, Decided>, String), PoolError> {
        let system = self.system.replace(QUESTIONS, &self.sections(open));
        let schema = schema(open);
        let names: Vec<&str> = open.iter().map(|named| named.name.as_str()).collect();
        let enough = u32::try_from(open.len()).unwrap_or(u32::MAX).saturating_mul(TOKENS_OF_ANSWER).max(MAX_TOKENS);
        let max_tokens = language.longest_answer(enough);
        // Last, because a small model has forgotten the form after a long evidence.
        let end = format!(
            "\n\n{}\nNow answer with one JSON object only. Its keys: {}",
            labelled("the end"),
            names.join(", ")
        );
        let taken = [&system, &end, &schema.to_string()].iter().map(|text| estimate(text)).sum::<u32>() + FRAME;
        let whole = shown.evidence(open);
        let evidence = fitted(&whole, language, taken, max_tokens);
        let shortened = whole.shortened_items(&evidence);
        if shortened > 0 {
            tracing::warn!(shortened, "the language model has no room for all of what it decides about");
        }
        let messages = [question(format!("{evidence}{end}"))];
        let request = Request { system: &system, messages: &messages, tools: &[], max_tokens, schema: Some(&schema) };
        let (completion, backend) = language.call(&request, &mut |_| {}).await?;
        // One that was cut off can lack an answer, however complete it looks.
        let given = object_in(&completion.content).filter(|_| completion.finish != Finish::Length);
        if given.is_none() {
            tracing::warn!(%backend, "the answer of the language model decides nothing");
        }
        let given = given.unwrap_or_default();
        let model = language.model(&backend).unwrap_or(&backend);
        let read = |Named { name, matter, .. }: &Named| {
            let said = given[name].as_str()?.trim().to_lowercase();
            let answer = matter.answers().iter().find(|answer| **answer == said)?;
            let (answer, judge) = ((*answer).to_owned(), model.to_owned());
            Some((name.clone(), Decided { matter: *matter, answer, judge, probabilities: None }))
        };
        let decided: BTreeMap<String, Decided> = open.iter().filter_map(read).collect();
        let (input, output) = (completion.usage.input, completion.usage.output);
        tracing::debug!(questions = open.len(), answers = decided.len(), %backend, input, output, "the language model decided");
        Ok((decided, backend))
    }

    /// Each question once, however many items it is asked about.
    fn sections(&self, open: &[Named]) -> String {
        let asked = Matter::ALL.into_iter().filter(|matter| open.iter().any(|named| named.matter == *matter));
        let section = |matter: Matter| {
            let answers = matter.answers().join(", ");
            Some(format!("## {matter}\n\n{}\n\nAnswers: {answers}", self.of(matter)?.text))
        };
        asked.filter_map(section).collect::<Vec<_>>().join("\n\n")
    }
}

impl<'a> Shown<'a> {
    /// The same item has the same number in every question about it.
    fn name(&mut self, matter: Matter, about: &'a str) -> Named {
        if about.trim().is_empty() {
            return Named { name: matter.to_string(), matter, item: None };
        }
        let item = self.items.iter().position(|item| *item == about).unwrap_or_else(|| {
            self.items.push(about);
            self.items.len() - 1
        });
        Named { name: format!("{matter}_{}", item + 1), matter, item: Some(item) }
    }

    /// With the items of these questions only.
    fn evidence(&self, questions: &[Named]) -> Evidence {
        let is_asked = |place: usize| questions.iter().any(|named| named.item == Some(place));
        let items = self.items.iter().enumerate().filter(|(place, _)| is_asked(*place));
        Evidence::with_items(self.text, items.map(|(place, item)| (place + 1, *item)))
    }

    /// As few requests as the decision model takes. The items of one have at most half of its room, because then none
    /// is shortened, however long the text is.
    fn split<'q>(&self, open: &'q [Named], evidence_chars: usize) -> Vec<&'q [Named]> {
        let mut parts = Vec::new();
        let (mut from, mut taken) = (0, 0);
        for (at, named) in open.iter().enumerate() {
            let is_new = |item: &usize| open[from..at].iter().all(|before| before.item != Some(*item));
            let length = |item: usize| self.items[item].chars().count() + LABEL;
            let more = named.item.filter(is_new).map_or(0, length);
            if at > from && (at - from == MOST_QUESTIONS || taken + more > evidence_chars / 2) {
                parts.push(&open[from..at]);
                (from, taken) = (at, named.item.map_or(0, length));
            } else {
                taken += more;
            }
        }
        parts.push(&open[from..]);
        parts
    }
}

fn schema(open: &[Named]) -> Value {
    let of = |named: &Named| (named.name.clone(), json!({"type": "string", "enum": named.matter.answers()}));
    let properties: Map<String, Value> = open.iter().map(of).collect();
    let required: Vec<&String> = properties.keys().collect();
    json!({"type": "object", "required": required, "additionalProperties": false, "properties": properties})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Also where it was measured beyond the last limit.
    #[test]
    fn a_stricter_threshold_never_saves_more_than_the_measured_one() {
        for steps in 1..=3 {
            for measured in [0.0, 0.03, 0.05, 0.5, 0.95, 0.98, 1.0] {
                assert!(Matter::Planted.stricter(measured, steps) <= measured, "planted: {measured}");
                assert!(Matter::Lasting.stricter(measured, steps) >= measured, "lasting: {measured}");
            }
        }
        assert!((Matter::Planted.stricter(0.1, 1) - LOWEST).abs() < 1e-9);
    }
}
