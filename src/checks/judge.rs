//! Who answers the questions: a language model whose answer is bound to a schema, a decision model that gives
//! probabilities, or both: an active decision model first, and one that is not active only beside the other.

use std::collections::BTreeMap;
use std::path::Path;
use std::pin::pin;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::checks::evidence::{Evidence, judged, labelled};
use crate::checks::questions::Wordings;
use crate::config::{BackendConfig, Settings};
use crate::error::Error;
use crate::llm::{
    Asked, DecisionClient, DecisionQuestion, Finish, LlmError, Pool, PoolError, Request, estimate, object_in,
};
use crate::store::{CheckAnswer, Judged, Message, NewCheck, Question, Role, Store, Usage};
use crate::tools::path::{flat, without_headings, without_marks};
use crate::tools::redact::Redactor;

/// More than a quote and a word for each question take. A reasoning model thinks first, which can take far more.
const MAX_TOKENS: u32 = 1024;
/// How long the decision model may take after the language model has answered, when it only answers beside it.
const GRACE: Duration = Duration::from_secs(2);
/// For all requests of one check together. A busy language model alone can take minutes, and the next message waits for
/// the end of the run.
const LIMIT: Duration = Duration::from_secs(120);
/// Of a reason or a quote.
const EXPLANATION_CHARS: usize = 300;
/// A shorter quote is in any answer. An ideograph says as much as two letters.
const QUOTE_LETTERS: usize = 3;
/// For the language model, as far as it has room. The settings of a decision model say it for that one.
const EVIDENCE_CHARS: usize = 24_000;
/// With less, a judge could only guess.
const FEWEST_CHARS: usize = 2_000;
/// In tokens, what a request takes around its texts.
pub(super) const FRAME: u32 = 64;

// A server has its model write the keys of a schema in the order in which they come. The verdict has to be last, so that
// the model has looked before it judges.
const QUOTE: &str = "quote";
const REASON: &str = "reason";
const VERDICT: &str = "verdict";

/// By question and answer.
type Probabilities = BTreeMap<String, BTreeMap<String, f64>>;

pub struct Judges {
    wordings: Wordings,
    store: Store,
    redactor: Redactor,
    decision: Option<Decision>,
    limit: Duration,
}

struct Decision {
    client: DecisionClient,
    model: String,
    active: bool,
    evidence_chars: usize,
    /// Those that the owner has written in the configuration.
    thresholds: BTreeMap<String, f64>,
}

/// What came of the questions, ready for `Store::end_check`.
#[derive(Debug, Clone, Default)]
pub struct Judgement {
    /// One for each question, in the same order. One that nobody has answered is unknown.
    pub checks: Vec<NewCheck>,
    /// Of the judges whose answers count, so not of a decision model that is only compared.
    pub usage: Usage,
    /// The language model that was asked, if one was.
    pub backend: Option<String>,
    /// Why the language model gave no answer at all.
    pub failure: Option<LlmError>,
}

/// The decision model, and from which probability on its answers count, where that was measured. Without a threshold it is
/// the likeliest one.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionModel {
    pub model: String,
    pub active: bool,
    /// Of every question, as it is worded now.
    pub thresholds: Vec<(Question, Option<f64>)>,
}

/// What the language model has said.
#[derive(Default)]
struct Spoken {
    /// What it was shown.
    evidence: Option<String>,
    answers: BTreeMap<Question, (CheckAnswer, Option<String>)>,
    usage: Usage,
    backend: Option<String>,
    /// The one behind the backend.
    model: Option<String>,
    /// Why there is no answer.
    failure: Option<PoolError>,
}

impl Judges {
    pub fn new(data_dir: &Path, settings: &Settings, store: Store, redactor: Redactor) -> Result<Self, Error> {
        let client = settings.decision.as_ref().map(DecisionClient::new).transpose()?;
        Self::with_client(client, LIMIT, data_dir, settings, store, redactor)
    }

    /// For tests, which cannot wait as long for a decision model or for the whole check.
    pub fn with_limits(
        decision: Duration,
        whole: Duration,
        data_dir: &Path,
        settings: &Settings,
        store: Store,
        redactor: Redactor,
    ) -> Result<Self, Error> {
        let client = settings.decision.as_ref().map(|settings| DecisionClient::with_timeout(settings, decision));
        Self::with_client(client.transpose()?, whole, data_dir, settings, store, redactor)
    }

    fn with_client(
        client: Option<DecisionClient>,
        limit: Duration,
        data_dir: &Path,
        settings: &Settings,
        store: Store,
        redactor: Redactor,
    ) -> Result<Self, Error> {
        let decision = settings.decision.as_ref().zip(client);
        Ok(Self {
            wordings: Wordings::load(data_dir)?,
            store,
            redactor,
            limit,
            decision: decision.map(|(settings, client)| Decision {
                client,
                model: settings.model.clone(),
                active: settings.active,
                evidence_chars: settings.context_chars,
                thresholds: settings.thresholds.clone(),
            }),
        })
    }

    /// Nothing without a decision model.
    pub async fn decision_model(&self) -> Result<Option<DecisionModel>, Error> {
        let Some(Decision { model, active, thresholds: configured, .. }) = &self.decision else { return Ok(None) };
        let mut thresholds = Vec::new();
        for question in Question::ALL {
            let threshold = match configured.get(question.as_str()) {
                Some(threshold) => Some(*threshold),
                None => self.store.threshold(model, question, self.wordings.hash(question)).await?,
            };
            thresholds.push((question, threshold));
        }
        Ok(Some(DecisionModel { model: model.clone(), active: *active, thresholds }))
    }

    /// The model whose word counts about this question now, if there is one. `language` are those that are asked for it.
    pub(crate) async fn asked_now(&self, question: Question, language: &Pool) -> Option<String> {
        if let Some(Decision { model, active: true, .. }) = &self.decision
            && !goes_to_the_other(&self.store, model, language, question.as_str(), self.wording(question)).await
        {
            return Some(model.clone());
        }
        (!language.is_empty()).then(|| language.primary().model.clone())
    }

    /// As [`Wordings::hash`].
    pub(crate) fn wording(&self, question: Question) -> &str {
        self.wordings.hash(question)
    }

    /// The host of the decision model, if there is one.
    pub fn decision_host(&self) -> Option<String> {
        self.decision.as_ref().map(|decision| decision.client.host())
    }

    /// What the language model alone says to one question, and which backend said it. For measuring it.
    pub async fn ask_language_alone(
        &self,
        evidence: &Evidence,
        question: Question,
        language: &Pool,
    ) -> Result<(CheckAnswer, Option<String>), PoolError> {
        let asked = tokio::time::timeout(self.limit, self.ask_language(evidence, &[question], language)).await;
        let Ok(mut spoken) = asked else {
            return Err(PoolError { error: LlmError::TimedOut, backend: String::new(), host: String::new() });
        };
        match spoken.failure {
            Some(failure) => Err(failure),
            None => {
                let answer = spoken.answers.remove(&question).map_or(CheckAnswer::Unknown, |(answer, _)| answer);
                Ok((answer, spoken.backend))
            }
        }
    }

    /// The probabilities that the decision model alone gives for one question, by answer. Nothing if it gives none that
    /// can be used, or if there is no such model. For measuring it.
    pub async fn ask_decision_alone(
        &self,
        evidence: &Evidence,
        question: Question,
    ) -> Result<Option<BTreeMap<String, f64>>, LlmError> {
        let Some(decision) = &self.decision else { return Ok(None) };
        let (mut probabilities, _) = self.request(decision, evidence, &[question]).await?;
        Ok(probabilities.remove(question.as_str()))
    }

    /// Whether a decision model answers before the language model.
    pub fn has_active_decision(&self) -> bool {
        self.decision.as_ref().is_some_and(|decision| decision.active)
    }

    /// Asks about an evidence. Never fails: a question without a usable answer is unknown. `language` are
    /// the backends that judge.
    pub async fn judge(&self, evidence: &Evidence, questions: &[Question], language: &Pool) -> Judgement {
        self.judge_beside(evidence, questions, &[], language).await
    }

    /// As [`Self::judge`], with more questions that only an active decision model is asked, in the same request. What it
    /// leaves open of these is unknown. Their checks come last.
    pub async fn judge_beside(
        &self,
        evidence: &Evidence,
        questions: &[Question],
        beside: &[Question],
        language: &Pool,
    ) -> Judgement {
        let all = [questions, beside].concat();
        if all.is_empty() {
            return Judgement::default();
        }
        let judged = tokio::time::timeout(self.limit, self.ask_all(evidence, &all, questions, language)).await;
        judged.unwrap_or_else(|_| {
            tracing::warn!(seconds = self.limit.as_secs(), "a check took too long and was given up");
            let shown = evidence.text(EVIDENCE_CHARS);
            let checks = all.iter().map(|question| self.unknown(*question, &shown)).collect();
            Judgement { checks, failure: Some(LlmError::TimedOut), ..Judgement::default() }
        })
    }

    fn unknown(&self, question: Question, evidence: &str) -> NewCheck {
        NewCheck {
            question,
            wording: self.wordings.hash(question).to_owned(),
            evidence: evidence.to_owned(),
            answer: CheckAnswer::Unknown,
            judge: None,
            backend: None,
            model: None,
            language_answer: None,
            reason: None,
            decision_model: None,
            probabilities: None,
        }
    }

    /// `to_language` are those of the questions that the language model is asked too.
    async fn ask_all(
        &self,
        evidence: &Evidence,
        questions: &[Question],
        to_language: &[Question],
        language: &Pool,
    ) -> Judgement {
        let ask = |questions: Vec<Question>| async move { self.ask_language(evidence, &questions, language).await };
        let mut decided = BTreeMap::new();
        let mut counted = Usage::default();
        let active = self.decision.as_ref().filter(|decision| decision.active);
        let (spoken, (probabilities, _)) = if let Some(decision) = active {
            let found = self.ask_decision(evidence, questions).await;
            counted = found.1;
            for question in questions {
                let Some(probabilities) = found.0.get(question.as_str()) else { continue };
                // It was asked all the same, because only so it can be measured that it has become better.
                let wording = self.wordings.hash(*question);
                if goes_to_the_other(&self.store, &decision.model, language, question.as_str(), wording).await {
                    continue;
                }
                let answer = match self.threshold(decision, *question).await {
                    Some(threshold) => decide(*question, probabilities, threshold),
                    None => likeliest(*question, probabilities),
                };
                decided.extend(answer.map(|answer| (*question, answer)));
            }
            let left: Vec<Question> = to_language.iter().copied().filter(|q| !decided.contains_key(q)).collect();
            (if left.is_empty() { Spoken::default() } else { ask(left).await }, found)
        } else {
            self.ask_both(evidence, to_language, ask(to_language.to_vec())).await
        };

        let model = self.decision.as_ref().map(|decision| &decision.model);
        let shown = spoken.evidence.clone().unwrap_or_else(|| evidence.text(EVIDENCE_CHARS));
        let check = |question: &Question| {
            let probabilities = probabilities.get(question.as_str()).cloned();
            let check = NewCheck {
                decision_model: model.filter(|_| probabilities.is_some()).cloned(),
                probabilities,
                ..self.unknown(*question, &shown)
            };
            if let Some(answer) = decided.get(question) {
                let chars = self.decision.as_ref().map_or(EVIDENCE_CHARS, |decision| decision.evidence_chars);
                let evidence = evidence.text(chars);
                return NewCheck { answer: *answer, judge: Some(Judged::Decision), evidence, ..check };
            }
            let (answer, reason) = spoken.answers.get(question).cloned().unwrap_or((CheckAnswer::Unknown, None));
            NewCheck {
                answer,
                judge: (answer != CheckAnswer::Unknown).then_some(Judged::Language),
                backend: spoken.backend.clone(),
                model: spoken.model.clone(),
                language_answer: spoken.evidence.is_some().then_some(answer),
                reason,
                ..check
            }
        };
        Judgement {
            checks: questions.iter().map(check).collect(),
            usage: Usage {
                input: spoken.usage.input.saturating_add(counted.input),
                output: spoken.usage.output.saturating_add(counted.output),
            },
            backend: spoken.backend,
            failure: spoken.failure.map(|failure| failure.error),
        }
    }

    async fn threshold(&self, decision: &Decision, question: Question) -> Option<f64> {
        if let Some(threshold) = decision.thresholds.get(question.as_str()) {
            return Some(*threshold);
        }
        let threshold = self.store.threshold(&decision.model, question, self.wordings.hash(question)).await;
        threshold
            .inspect_err(|error| tracing::error!(%error, "a threshold cannot be read, so the likeliest answer counts"))
            .unwrap_or_default()
    }

    /// The language model answers, and the decision model beside it as far as that costs little time.
    async fn ask_both(
        &self,
        evidence: &Evidence,
        questions: &[Question],
        language: impl Future<Output = Spoken>,
    ) -> (Spoken, (Probabilities, Usage)) {
        let mut language = pin!(language);
        let mut decision = pin!(self.ask_decision(evidence, questions));
        tokio::select! {
            found = &mut decision => (language.await, found),
            spoken = &mut language => {
                let found = tokio::time::timeout(GRACE, decision).await;
                let found = found.inspect_err(|_| tracing::warn!("the decision model took too long to be compared"));
                (spoken, found.unwrap_or_default())
            }
        }
    }

    /// Nothing when there is no decision model or when it does not answer.
    async fn ask_decision(&self, evidence: &Evidence, questions: &[Question]) -> (Probabilities, Usage) {
        let Some(decision) = &self.decision else { return Default::default() };
        let answered = self.request(decision, evidence, questions).await;
        answered.inspect_err(|error| tracing::warn!(%error, "the decision model gave no answer")).unwrap_or_default()
    }

    async fn request(
        &self,
        decision: &Decision,
        evidence: &Evidence,
        questions: &[Question],
    ) -> Result<(Probabilities, Usage), LlmError> {
        let asked = |question: &Question| DecisionQuestion {
            name: question.to_string(),
            instructions: self.wordings.instructions(*question).to_owned(),
            asked: match self.wordings.choices(*question) {
                [] => Asked::YesNo,
                choices => Asked::Choice(choices.to_vec()),
            },
        };
        let questions: Vec<DecisionQuestion> = questions.iter().map(asked).collect();
        decision.client.ask(&evidence.text(decision.evidence_chars), &questions).await
    }

    async fn ask_language(&self, evidence: &Evidence, questions: &[Question], language: &Pool) -> Spoken {
        if language.is_empty() {
            return Spoken::default();
        }
        let system = self.wordings.system(questions);
        let schema = schema(questions);
        let max_tokens = language.longest_answer(MAX_TOKENS);
        // Last, because a small model has forgotten the form after a long evidence.
        let end = format!("\n\n{}\nNow answer the questions with JSON only.", labelled("the end"));
        let taken = [&system, &end, &schema.to_string()].iter().map(|text| estimate(text)).sum::<u32>() + FRAME;
        let evidence = &fitted(evidence, language, taken, max_tokens);
        let content = format!("{evidence}{end}");
        let messages = [Message {
            id: 0,
            thread_id: 0,
            run_id: 0,
            role: Role::User,
            content,
            tool_calls: Vec::new(),
            call_id: None,
            hidden: false,
            outside: false,
            correction: false,
            images: Vec::new(),
            created_at: OffsetDateTime::now_utc(),
        }];
        let request = Request { system: &system, messages: &messages, tools: &[], max_tokens, schema: Some(&schema) };
        let (completion, backend) = match language.call(&request, &mut |_| {}).await {
            Ok(answered) => answered,
            // The pool has logged why.
            Err(error) => {
                let backend = Some(error.backend.clone()).filter(|name| !name.is_empty());
                return Spoken { evidence: Some(evidence.clone()), backend, failure: Some(error), ..Spoken::default() };
            }
        };
        let text = self.redactor.clean(&completion.content);
        // One that was cut off can lack an answer, however complete it looks.
        let given = object_in(&text).filter(|_| completion.finish != Finish::Length);
        if given.is_none() {
            tracing::warn!(%backend, "the answer of the judge cannot be used");
        }
        let given = given.unwrap_or_default();
        let answer = |question: &Question| {
            (*question, read(*question, &given[question.as_str()], judged(evidence), &self.redactor))
        };
        Spoken {
            evidence: Some(evidence.clone()),
            answers: questions.iter().map(answer).collect(),
            usage: completion.usage,
            model: language.model(&backend).map(str::to_owned),
            backend: Some(backend),
            failure: None,
        }
    }
}

/// Whether the decision model is wrong so often about this question that the language model decides it, unless that one is
/// no better.
async fn goes_to_the_other(
    store: &Store,
    decision_model: &str,
    language: &Pool,
    question: &str,
    wording: &str,
) -> bool {
    !language.is_empty()
        && is_poor(store, decision_model, question, wording).await
        && !is_poor(store, &language.primary().model, question, wording).await
}

pub(crate) async fn is_poor(store: &Store, judge: &str, question: &str, wording: &str) -> bool {
    let is_poor = store.is_poor(judge, question, wording).await;
    is_poor
        .inspect_err(|error| tracing::error!(%error, "how good a judge is cannot be read, so it is asked"))
        .unwrap_or_default()
}

/// As much of the evidence as each of the backends has room for, beside the `taken` tokens and its answer.
pub(crate) fn fitted(evidence: &Evidence, language: &Pool, taken: u32, max_tokens: u32) -> String {
    let bytes = bytes_left(language, taken, max_tokens);
    let mut chars = EVIDENCE_CHARS.min(bytes).max(FEWEST_CHARS);
    loop {
        let text = evidence.text(chars);
        if text.len() <= bytes || chars == FEWEST_CHARS {
            return text;
        }
        chars = (chars * bytes / text.len()).max(FEWEST_CHARS);
    }
}

/// Beside the `taken` tokens and the answer, whichever backend it goes to.
pub(super) fn bytes_left(language: &Pool, taken: u32, max_tokens: u32) -> usize {
    let room = |config: &BackendConfig| {
        config.context_size.saturating_sub(max_tokens.min(config.max_tokens)).saturating_sub(taken)
    };
    // The reverse of `estimate`.
    language.configs().map(room).min().unwrap_or_default() as usize * 3
}

fn schema(questions: &[Question]) -> Value {
    let object = |properties: Map<String, Value>| {
        let required: Vec<&String> = properties.keys().collect();
        json!({"type": "object", "required": required, "additionalProperties": false, "properties": properties})
    };
    let of = |question: &Question| {
        let verdicts: Vec<&str> = question.answers().iter().map(|answer| answer.as_str()).collect();
        let mut entry = Map::new();
        entry.insert(explanation(*question).to_owned(), json!({"type": "string"}));
        entry.insert(VERDICT.to_owned(), json!({"type": "string", "enum": verdicts}));
        (question.to_string(), object(entry))
    };
    object(questions.iter().map(of).collect())
}

fn explanation(question: Question) -> &'static str {
    if matches!(question, Question::Objective | Question::Answered | Question::FollowUp) { REASON } else { QUOTE }
}

/// The verdict of a language model on one question, with its reason or quote.
fn read(question: Question, given: &Value, answer: &str, redactor: &Redactor) -> (CheckAnswer, Option<String>) {
    // Reading the JSON can have uncovered one that was written with escapes.
    let text = redactor.clean(given[explanation(question)].as_str().unwrap_or_default());
    let reason = Some(short(&text)).filter(|text| !text.is_empty());
    let verdict = given[VERDICT].as_str().and_then(|word| word.trim().to_lowercase().parse::<CheckAnswer>().ok());
    let verdict = verdict.filter(|verdict| question.answers().contains(verdict));
    // A judge that makes a quote up has not found the claim either.
    let needs_quote = |verdict: &CheckAnswer| *verdict == CheckAnswer::Yes && explanation(question) == QUOTE;
    let verdict = verdict.filter(|verdict| !needs_quote(verdict) || is_quoted(&text, answer));
    (verdict.unwrap_or(CheckAnswer::Unknown), reason)
}

fn is_quoted(quote: &str, answer: &str) -> bool {
    let (quote, answer) = (plain(quote), plain(answer));
    let is_ideograph =
        |c: char| matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{20000}'..='\u{3ffff}');
    let letters = |c: char| if is_ideograph(c) { 2 } else { usize::from(c.is_alphabetic()) };
    let says_enough = quote.chars().map(letters).sum::<usize>() >= QUOTE_LETTERS;
    !quote.is_empty() && (quote == answer || says_enough && answer.contains(&quote))
}

/// The letters and digits, which is what is left without case, whitespace and markup.
fn plain(text: &str) -> String {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
    static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\]\([^()\s]*\)").expect("the pattern is valid"));
    // Where a link is shown, its address is not.
    let text = ADDRESS.replace_all(text, "]");
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// One line with nothing in it that could pass for something else where it is shown to a model again.
fn short(text: &str) -> String {
    let text = without_headings(&without_marks(&flat(text)));
    if text.chars().count() <= EXPLANATION_CHARS {
        return text;
    }
    text.chars().take(EXPLANATION_CHARS - 1).chain(['…']).collect()
}

/// The answer of a decision model without a threshold, as the view `judged_checks` finds it too.
pub fn likeliest(question: Question, probabilities: &BTreeMap<String, f64>) -> Option<CheckAnswer> {
    match question {
        Question::Objective => most_likely(probabilities)?.parse().ok(),
        Question::FollowUp => {
            // A wrong verdict is worse than none.
            let most = *probabilities.get(most_likely(probabilities)?)?;
            let is_tie = probabilities.values().filter(|probability| **probability == most).count() > 1;
            if is_tie { Some(CheckAnswer::Other) } else { most_likely(probabilities)?.parse().ok() }
        }
        _ => decide(question, probabilities, 0.5),
    }
}

/// Of equal ones the first.
pub(super) fn most_likely(probabilities: &BTreeMap<String, f64>) -> Option<&str> {
    let first = probabilities.iter().rev().max_by(|(_, one), (_, other)| one.total_cmp(other))?;
    Some(first.0)
}

/// Nothing when a probability is missing. What the owner's next message says has no threshold.
pub(crate) fn decide(question: Question, probabilities: &BTreeMap<String, f64>, threshold: f64) -> Option<CheckAnswer> {
    if question == Question::FollowUp {
        return likeliest(question, probabilities);
    }
    let of = |answer: CheckAnswer| probabilities.get(answer.as_str()).copied();
    if question != Question::Objective {
        let yes = of(CheckAnswer::Yes)? >= threshold;
        return Some(if yes { CheckAnswer::Yes } else { CheckAnswer::No });
    }
    let (met, not_met, blocked) = (of(CheckAnswer::Met)?, of(CheckAnswer::NotMet)?, of(CheckAnswer::Blocked)?);
    Some(match met >= threshold {
        true => CheckAnswer::Met,
        false if blocked > not_met => CheckAnswer::Blocked,
        false => CheckAnswer::NotMet,
    })
}
