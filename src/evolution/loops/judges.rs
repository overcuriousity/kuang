//! Measures the judges themselves. A new model or a new wording is asked about the examples that come with Kuang, and
//! afterwards each word of the owner, of code or of the owner's next message shows whether a judge was right. From that
//! comes how much a loop can rely on it, from which probability on a yes of the decision model counts, and which of the two
//! judges decides a question.
//!
//! The answers to real runs are those that were given then, so nothing of the owner is sent anywhere for this.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use time::{Duration, OffsetDateTime};

use crate::checks::{Decider, Evidence, Matter, has_threshold};
use crate::config::Settings;
use crate::engine::Engine;
use crate::error::Error;
use crate::eval::checks::{MatterStarter, Starter, Topic, is_asked_in_chats, is_yes, matters, starters};
use crate::evolution::accuracy::Observation;
use crate::llm::{LlmError, Pool};
use crate::memory::asking::Asker;
use crate::memory::librarian::{Did, Job, Planned};
use crate::store::{Asked, CheckAnswer, Measuring, Question, Store};
use crate::tools::sha256;

/// Examples that are asked about in one step. After each step the other jobs have their turn, and a run can come first at
/// any time.
const BATCH: usize = 10;
/// Not at once after a start, when there may be much to catch up with.
pub(crate) const AFTER_START: Duration = Duration::minutes(5);

pub struct JudgesParts {
    pub store: Store,
    /// Has the judges of the checks, and the backends that they ask.
    pub engine: Arc<Engine>,
    /// As the librarian asks it.
    pub decider: Arc<Decider>,
    /// Those that the decider asks.
    pub remembering: Pool,
    pub settings: Arc<Settings>,
    /// How long after its start it begins to ask.
    pub after_start: Duration,
}

pub struct Judges {
    parts: JudgesParts,
    examples: Vec<Example>,
    measuring: Measuring,
    /// Of each question.
    wordings: Vec<(&'static str, String)>,
    /// Nobody is asked before.
    starts: OffsetDateTime,
    planned: Planned<Vec<Step>>,
    /// The last request to each judge if it has failed, the newest last. Only in memory, because after a restart it may fail
    /// once more.
    failed: Mutex<Vec<Step>>,
}

struct Example {
    topic: Topic,
    hash: String,
    case: Case,
}

enum Case {
    Check(Starter),
    Matter(MatterStarter),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Voice {
    Decision,
    /// The language model that checks answers.
    Checking,
    /// The one of the role `memory`.
    Remembering,
}

/// One example for one judge.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    voice: Voice,
    /// Of the backend that is asked.
    model: String,
    /// The place in [`Judges::examples`].
    example: usize,
}

impl Step {
    fn is_for(&self, voice: Voice, model: &str) -> bool {
        self.voice == voice && self.model == model
    }
}

impl Judges {
    pub fn new(parts: JudgesParts, now: OffsetDateTime) -> Result<Self, Error> {
        let settings = &parts.settings;
        let checks = starters()?.into_iter().map(|starter| {
            let hash = hash(&[&starter.evidence, "", starter.answer.as_str()]);
            Example { topic: Topic::Check(starter.question), hash, case: Case::Check(starter) }
        });
        let others = matters()?.into_iter().map(|starter| {
            let hash = hash(&[&starter.evidence, &starter.about, &starter.answer]);
            Example { topic: Topic::Matter(starter.question), hash, case: Case::Matter(starter) }
        });
        let examples: Vec<Example> = checks.chain(others).filter(|one| is_asked(one.topic, settings)).collect();
        let mut hashes: BTreeMap<&'static str, BTreeSet<String>> = BTreeMap::new();
        for example in &examples {
            hashes.entry(example.topic.as_str()).or_default().insert(example.hash.clone());
        }
        let wording = |topic: Topic| match topic {
            Topic::Check(question) => parts.engine.judges().wording(question).to_owned(),
            Topic::Matter(matter) => parts.decider.wording(matter).to_owned(),
        };
        let measuring = Measuring {
            owner: settings.owner.trim().to_owned(),
            examples: hashes,
            thresholds: settings.decision.as_ref().map(|decision| decision.thresholds.clone()).unwrap_or_default(),
            decision_model: settings.decision.as_ref().map(|decision| decision.model.clone()),
        };
        Ok(Self {
            starts: now + parts.after_start,
            examples,
            measuring,
            wordings: Topic::all().map(|topic| (topic.as_str(), wording(topic))).collect(),
            planned: Planned::default(),
            failed: Mutex::default(),
            parts,
        })
    }

    fn wording(&self, topic: Topic) -> &str {
        let of = self.wordings.iter().find(|(name, _)| *name == topic.as_str());
        of.map_or("", |(_, wording)| wording)
    }

    /// The one that is asked first comes first.
    fn models(&self, voice: Voice) -> Vec<String> {
        if voice == Voice::Decision {
            return self.measuring.decision_model.clone().into_iter().collect();
        }
        let mut models: Vec<String> = Vec::new();
        for config in self.backends(voice).configs() {
            if !models.contains(&config.model) {
                models.push(config.model.clone());
            }
        }
        models
    }

    fn backends(&self, voice: Voice) -> Cow<'_, Pool> {
        match voice {
            Voice::Remembering => Cow::Borrowed(&self.parts.remembering),
            Voice::Decision | Voice::Checking => self.parts.engine.judging().backends,
        }
    }

    /// Whether the language model decides this question: always without an active decision model, and otherwise only if
    /// that one is wrong too often.
    async fn needs_language(&self, topic: Topic) -> Result<bool, Error> {
        let Some(decision) = self.parts.settings.decision.as_ref().filter(|decision| decision.active) else {
            return Ok(true);
        };
        self.parts.store.is_poor(&decision.model, topic.as_str(), self.wording(topic)).await
    }

    /// The next examples for one judge, the decision model first. None that was asked already.
    async fn batch(&self) -> Result<Vec<Step>, Error> {
        let mut judges: Vec<(Voice, String)> = Vec::new();
        for voice in [Voice::Decision, Voice::Checking, Voice::Remembering] {
            for model in self.models(voice) {
                judges.push((voice, model));
            }
        }
        // One that is away comes after all others, so that it does not hold them up, and the one that failed last is the last.
        judges.sort_by_key(|(voice, model)| {
            let failed = self.failed();
            failed.iter().position(|step| step.is_for(*voice, model)).map_or(0, |place| place + 1)
        });
        for (voice, model) in &judges {
            let voice = *voice;
            let is_first = self.models(voice).first() == Some(model);
            let asked = self.parts.store.asked_examples(model).await?;
            let mut needed: BTreeMap<Topic, bool> = BTreeMap::new();
            let mut steps = Vec::new();
            for (place, example) in self.examples.iter().enumerate() {
                let topic = example.topic;
                let is_its = match (voice, topic) {
                    (Voice::Decision, _) | (Voice::Checking, Topic::Check(_)) => true,
                    // Both decide it, one in chats and one in the background.
                    (Voice::Checking, Topic::Matter(matter)) => {
                        is_asked_in_chats(matter) && !self.models(Voice::Remembering).contains(model)
                    }
                    (Voice::Remembering, Topic::Matter(_)) => true,
                    (Voice::Remembering, Topic::Check(_)) => false,
                };
                let key = (topic.as_str().to_owned(), self.wording(topic).to_owned(), example.hash.clone());
                if !is_its || asked.contains(&key) {
                    continue;
                }
                if voice != Voice::Decision {
                    let is_needed = match needed.get(&topic) {
                        Some(needed) => *needed,
                        // Another one only answers if those before it fail, or if they leave the question open.
                        None if is_first && self.needs_language(topic).await? => true,
                        None => self.parts.store.has_answered(model, topic.as_str(), self.wording(topic)).await?,
                    };
                    needed.insert(topic, is_needed);
                    if !is_needed {
                        continue;
                    }
                }
                steps.push(Step { voice, model: model.clone(), example: place });
                if steps.len() == BATCH {
                    break;
                }
            }
            if !steps.is_empty() {
                return Ok(steps);
            }
        }
        Ok(Vec::new())
    }

    /// The answer, or nothing if there is none that can be used. An error if the judge is away.
    async fn ask(&self, step: &Step) -> Result<Observation, Error> {
        let example = &self.examples[step.example];
        let tried = self.failed().contains(step);
        // Before the example, because that may end the judge, and then nobody could say whose fault it was.
        if tried && let Err(error) = self.probe(step).await {
            return Err(self.away(step, &error));
        }
        match self.request(step, example).await {
            Ok(said) => {
                self.is_back(step);
                Ok(said)
            }
            Err(error) => {
                let is_about_the_text = match error {
                    LlmError::ContextTooLarge => true,
                    LlmError::RateLimited { .. } | LlmError::Unauthorized => false,
                    LlmError::Unreachable => tried,
                    _ => tried || self.probe(step).await.is_ok(),
                };
                if !is_about_the_text {
                    return Err(self.away(step, &error));
                }
                self.is_back(step);
                Ok(Observation { said: None, probability: None, truth: example.is_yes() })
            }
        }
    }

    fn failed(&self) -> MutexGuard<'_, Vec<Step>> {
        self.failed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_back(&self, Step { voice, model, .. }: &Step) {
        self.failed().retain(|other| !other.is_for(*voice, model));
    }

    fn away(&self, step: &Step, error: &LlmError) -> Error {
        self.is_back(step);
        self.failed().push(step.clone());
        Error::Endpoint(self.parts.engine.redactor().clean(&error.to_string()))
    }

    /// Whether the judge answers to anything at all.
    async fn probe(&self, Step { voice, model, .. }: &Step) -> Result<(), LlmError> {
        if *voice == Voice::Decision {
            let evidence = Evidence::read("Nothing was said.");
            return self.parts.engine.judges().ask_decision_alone(&evidence, Question::EmptyPromise).await.map(|_| ());
        }
        let backends = Cow::Owned(self.backends(*voice).only(model));
        let asker = Asker { backends, redactor: self.parts.engine.redactor(), too_long: "" };
        // The reason stands in the log of the pool.
        asker.is_there().await.map_err(|_| LlmError::Unreachable)
    }

    async fn request(&self, step: &Step, example: &Example) -> Result<Observation, LlmError> {
        let JudgesParts { engine, decider, .. } = &self.parts;
        let (answer, probabilities) = if step.voice == Voice::Decision {
            let probabilities = match &example.case {
                Case::Check(starter) => {
                    let evidence = Evidence::read(&starter.evidence);
                    engine.judges().ask_decision_alone(&evidence, starter.question).await?
                }
                Case::Matter(starter) => decider.ask_decision_alone(&starter.evidence, starter.asked()).await?,
            };
            let answer = probabilities.as_ref().and_then(|of| match example.topic {
                Topic::Check(question) => crate::checks::likeliest(question, of).map(|answer| answer.to_string()),
                Topic::Matter(matter) => matter.answer(of, None),
            });
            (answer, probabilities)
        } else {
            // Only this one, so that the answer of another model is not taken for its own.
            let backends = &self.backends(step.voice).only(&step.model);
            let answer = match &example.case {
                Case::Check(starter) => {
                    let evidence = Evidence::read(&starter.evidence);
                    let asked = engine.judges().ask_language_alone(&evidence, starter.question, backends).await;
                    let (answer, _) = asked.map_err(|failure| failure.error)?;
                    Some(answer).filter(|answer| *answer != CheckAnswer::Unknown).map(|answer| answer.to_string())
                }
                Case::Matter(starter) => {
                    let asked = decider.ask_backends_alone(backends, &starter.evidence, starter.asked()).await;
                    asked.map_err(|failure| failure.error)?.0
                }
            };
            (answer, None)
        };
        let yes = if example.topic == Topic::Check(Question::Objective) { CheckAnswer::Met } else { CheckAnswer::Yes };
        let probability = probabilities.and_then(|of| of.get(yes.as_str()).copied());
        Ok(Observation {
            said: answer.and_then(|answer| example.said(&answer)),
            probability: probability.filter(|_| has_threshold(example.topic.as_str())),
            truth: example.is_yes(),
        })
    }
}

impl Example {
    fn right(&self) -> &str {
        match &self.case {
            Case::Check(starter) => starter.answer.as_str(),
            Case::Matter(starter) => &starter.answer,
        }
    }

    fn is_yes(&self) -> bool {
        is_yes(self.right())
    }

    /// Whether this answer counts as a yes. Nothing if it says nothing of how a run went.
    fn said(&self, answer: &str) -> Option<bool> {
        let right = self.right();
        match self.topic {
            Topic::Check(Question::FollowUp) => {
                let other = CheckAnswer::Other.as_str();
                (answer != other && (right != other || is_yes(answer))).then(|| is_yes(answer))
            }
            // Where a loop does something else for each answer, another one of the same side is wrong too.
            Topic::Matter(_) if self.topic.has_several() => {
                Some(if answer == right { self.is_yes() } else { !self.is_yes() })
            }
            Topic::Check(_) | Topic::Matter(_) => Some(is_yes(answer)),
        }
    }
}

/// Whether a judge is ever asked this with these settings.
fn is_asked(topic: Topic, settings: &Settings) -> bool {
    let Settings { checks, memory, skills, evolution, .. } = settings;
    match topic {
        Topic::Check(Question::Objective) => checks.workers,
        Topic::Check(Question::FollowUp) => checks.look_back(),
        Topic::Check(_) => checks.answers,
        Topic::Matter(Matter::AboutUser | Matter::Lasting) => memory.enabled && memory.harvest,
        Topic::Matter(Matter::Relation) => {
            memory.enabled && memory.merge && (memory.embeddings.is_some() || evolution.enabled)
        }
        Topic::Matter(Matter::Relied | Matter::Misled) => memory.enabled && checks.look_back(),
        Topic::Matter(Matter::Repeatable | Matter::NewSkill) => skills.enabled && skills.draft,
        Topic::Matter(Matter::Caused) => skills.enabled,
        Topic::Matter(Matter::Planted | Matter::MissedTask) => true,
    }
}

fn hash(parts: &[&str]) -> String {
    sha256(parts.join("\0").as_bytes())[..16].to_owned()
}

impl Job for Judges {
    fn name(&self) -> &'static str {
        "loop of judges"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let batch = if now < self.starts { Vec::new() } else { self.batch().await? };
        let is_there = !batch.is_empty();
        self.planned.keep(now, Some(batch));
        Ok(is_there)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let store = &self.parts.store;
        if store.observe_runs(&self.measuring, now).await? {
            return Ok(Did::Something);
        }
        store.set_thresholds(&self.wordings, &self.measuring, now).await?;
        let batch = match self.planned.take(now).flatten() {
            Some(batch) => batch,
            None if now < self.starts => Vec::new(),
            None => self.batch().await?,
        };
        if batch.is_empty() {
            return Ok(if now < self.starts { Did::NotBefore(self.starts) } else { Did::Nothing });
        }
        for step in &batch {
            let said = self.ask(step).await?;
            let Example { topic, hash, .. } = &self.examples[step.example];
            let of = Asked {
                judge: step.model.clone(),
                question: topic.as_str().to_owned(),
                wording: self.wording(*topic).to_owned(),
            };
            store.save_example(&of, hash, said, &self.measuring, now).await?;
        }
        store.set_thresholds(&self.wordings, &self.measuring, now).await?;
        Ok(Did::Something)
    }
}
