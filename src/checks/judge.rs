//! Who answers the questions: a language model whose answer is bound to a schema, a decision model that gives
//! probabilities, or both beside each other.

use std::collections::BTreeMap;
use std::path::Path;
use std::pin::pin;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

use crate::checks::evidence::{judged, labelled};
use crate::checks::questions::Wordings;
use crate::config::Settings;
use crate::error::Error;
use crate::llm::{Asked, DecisionClient, DecisionQuestion, Finish, Pool, Request, object_in};
use crate::store::{CheckAnswer, Judged, Message, NewCheck, Question, Role, Store, Usage};
use crate::tools::path::{flat, without_headings, without_marks};
use crate::tools::redact::Redactor;

/// More than a quote and a word for each question take. A reasoning model thinks first, which can take far more.
const MAX_TOKENS: u32 = 1024;
/// How long the decision model may take after the language model has answered, when it only answers beside it.
const GRACE: Duration = Duration::from_secs(2);
const REASON_CHARS: usize = 300;
/// A shorter quote is in any answer.
const QUOTE_LETTERS: usize = 3;
/// Without a decision model. With one, its settings say it.
const EVIDENCE_CHARS: usize = 24_000;

// The keys of a schema are sent in the order of the alphabet, and a server has its model write them in the order in
// which they come. The verdict has to be last, so that the model has looked before it judges.
const QUOTE: &str = "quote";
const REASON: &str = "reason";
const VERDICT: &str = "verdict";

type Probabilities = BTreeMap<String, BTreeMap<String, f64>>;

pub struct Judges {
    wordings: Wordings,
    store: Store,
    redactor: Redactor,
    decision: Option<Decision>,
    evidence_chars: usize,
}

struct Decision {
    client: DecisionClient,
    model: String,
    active: bool,
}

/// What came of the questions, ready for `Store::end_check`.
#[derive(Debug, Clone, Default)]
pub struct Judgement {
    /// One for each question, in the same order. One that nobody has answered is unknown.
    pub checks: Vec<NewCheck>,
    /// Of all judges together.
    pub usage: Usage,
    /// The language model that was asked, if one was.
    pub backend: Option<String>,
}

/// What the language model has said.
#[derive(Default)]
struct Spoken {
    answers: BTreeMap<Question, (CheckAnswer, Option<String>)>,
    usage: Usage,
    backend: Option<String>,
}

impl Judges {
    pub fn new(data_dir: &Path, settings: &Settings, store: Store, redactor: Redactor) -> Result<Self, Error> {
        let client = settings.decision.as_ref().map(DecisionClient::new).transpose()?;
        Self::with_client(client, data_dir, settings, store, redactor)
    }

    /// For tests, which cannot wait as long for a decision model.
    pub fn with_timeout(
        limit: Duration,
        data_dir: &Path,
        settings: &Settings,
        store: Store,
        redactor: Redactor,
    ) -> Result<Self, Error> {
        let client = settings.decision.as_ref().map(|decision| DecisionClient::with_timeout(decision, limit));
        Self::with_client(client.transpose()?, data_dir, settings, store, redactor)
    }

    fn with_client(
        client: Option<DecisionClient>,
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
            evidence_chars: settings.decision.as_ref().map_or(EVIDENCE_CHARS, |decision| decision.context_chars),
            decision: decision.map(|(settings, client)| Decision {
                client,
                model: settings.model.clone(),
                active: settings.active,
            }),
        })
    }

    /// How long the evidence may be.
    pub fn evidence_chars(&self) -> usize {
        self.evidence_chars
    }

    /// Asks about an evidence as [`super::evidence`] gives it. Never fails: a question without a usable answer is
    /// unknown. `language` are the backends that judge.
    pub async fn judge(&self, evidence: &str, questions: &[Question], language: &Pool) -> Judgement {
        if questions.is_empty() {
            return Judgement::default();
        }
        let thresholds = self.thresholds(questions).await;
        let ask = |questions: Vec<Question>| async move { self.ask_language(evidence, &questions, language).await };
        let mut decided = BTreeMap::new();
        let (spoken, (probabilities, usage)) = if thresholds.is_empty() {
            self.ask_both(evidence, questions, ask(questions.to_vec())).await
        } else {
            let found = self.ask_decision(evidence, questions).await;
            for (question, threshold) in thresholds {
                let answer = found.0.get(question.as_str()).and_then(|of| decide(question, of, threshold));
                decided.extend(answer.map(|answer| (question, answer)));
            }
            let left: Vec<Question> = questions.iter().copied().filter(|q| !decided.contains_key(q)).collect();
            (if left.is_empty() { Spoken::default() } else { ask(left).await }, found)
        };

        let model = self.decision.as_ref().map(|decision| &decision.model);
        let check = |question: &Question| {
            let probabilities = probabilities.get(question.as_str()).cloned();
            let check = NewCheck {
                question: *question,
                wording: self.wordings.hash(*question).to_owned(),
                evidence: evidence.to_owned(),
                answer: CheckAnswer::Unknown,
                judge: None,
                backend: None,
                language_answer: None,
                reason: None,
                decision_model: model.filter(|_| probabilities.is_some()).cloned(),
                probabilities,
            };
            if let Some(answer) = decided.get(question) {
                return NewCheck { answer: *answer, judge: Some(Judged::Decision), ..check };
            }
            let (answer, reason) = spoken.answers.get(question).cloned().unwrap_or((CheckAnswer::Unknown, None));
            NewCheck {
                answer,
                judge: (answer != CheckAnswer::Unknown).then_some(Judged::Language),
                backend: spoken.backend.clone(),
                language_answer: Some(answer),
                reason,
                ..check
            }
        };
        Judgement {
            checks: questions.iter().map(check).collect(),
            usage: Usage {
                input: spoken.usage.input.saturating_add(usage.input),
                output: spoken.usage.output.saturating_add(usage.output),
            },
            backend: spoken.backend,
        }
    }

    /// Those of the questions that the decision model may answer.
    async fn thresholds(&self, questions: &[Question]) -> Vec<(Question, f64)> {
        let Some(decision) = self.decision.as_ref().filter(|decision| decision.active) else { return Vec::new() };
        let mut thresholds = Vec::new();
        for question in questions {
            match self.store.threshold(&decision.model, *question, self.wordings.hash(*question)).await {
                Ok(threshold) => thresholds.extend(threshold.map(|threshold| (*question, threshold))),
                Err(error) => tracing::error!(%error, "a threshold cannot be read, so the language model judges"),
            }
        }
        thresholds
    }

    /// The language model answers, and the decision model beside it as far as that costs little time.
    async fn ask_both(
        &self,
        evidence: &str,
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
    async fn ask_decision(&self, evidence: &str, questions: &[Question]) -> (Probabilities, Usage) {
        let Some(decision) = &self.decision else { return Default::default() };
        let asked = |question: &Question| DecisionQuestion {
            name: question.to_string(),
            instructions: self.wordings.instructions(*question).to_owned(),
            asked: match self.wordings.choices(*question) {
                [] => Asked::YesNo,
                choices => Asked::Choice(choices.to_vec()),
            },
        };
        let questions: Vec<DecisionQuestion> = questions.iter().map(asked).collect();
        let answered = decision.client.ask(evidence, &questions).await;
        answered.inspect_err(|error| tracing::warn!(%error, "the decision model gave no answer")).unwrap_or_default()
    }

    async fn ask_language(&self, evidence: &str, questions: &[Question], language: &Pool) -> Spoken {
        if language.is_empty() {
            return Spoken::default();
        }
        let system = self.wordings.system(questions);
        // Last, because a small model has forgotten the form after a long evidence.
        let content = format!("{evidence}\n\n{}\nNow answer the questions with JSON only.", labelled("the end"));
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
            created_at: OffsetDateTime::now_utc(),
        }];
        let primary = language.primary();
        let max_tokens = if primary.reasoning { primary.max_tokens } else { MAX_TOKENS };
        let schema = schema(questions);
        let request = Request { system: &system, messages: &messages, tools: &[], max_tokens, schema: Some(&schema) };
        let (completion, backend) = match language.call(&request, &mut |_| {}).await {
            Ok(answered) => answered,
            // The pool has logged why.
            Err(error) => {
                return Spoken { backend: Some(error.backend).filter(|name| !name.is_empty()), ..Spoken::default() };
            }
        };
        let text = self.redactor.clean(&completion.content);
        // One that was cut off can lack an answer, however complete it looks.
        let given = object_in(&text).filter(|_| completion.finish != Finish::Length);
        if given.is_none() {
            tracing::warn!(%backend, "the answer of the judge cannot be used");
        }
        let given = given.unwrap_or_default();
        let answer = |question: &Question| (*question, read(*question, &given[question.as_str()], judged(evidence)));
        Spoken { answers: questions.iter().map(answer).collect(), usage: completion.usage, backend: Some(backend) }
    }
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
    if question == Question::Objective { REASON } else { QUOTE }
}

/// The verdict of a language model on one question, with its reason or quote.
fn read(question: Question, given: &Value, answer: &str) -> (CheckAnswer, Option<String>) {
    let text = given[explanation(question)].as_str().unwrap_or_default();
    let reason = Some(short(text)).filter(|text| !text.is_empty());
    let verdict = given[VERDICT].as_str().and_then(|word| word.trim().to_lowercase().parse::<CheckAnswer>().ok());
    let verdict = verdict.filter(|verdict| question.answers().contains(verdict));
    // A judge that makes a quote up has not found the claim either.
    let verdict = verdict.filter(|verdict| *verdict != CheckAnswer::Yes || is_quoted(text, answer));
    (verdict.unwrap_or(CheckAnswer::Unknown), reason)
}

fn is_quoted(quote: &str, answer: &str) -> bool {
    let quote = plain(quote);
    quote.chars().filter(|c| c.is_alphabetic()).count() >= QUOTE_LETTERS && plain(answer).contains(&quote)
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
    if text.chars().count() <= REASON_CHARS {
        return text;
    }
    text.chars().take(REASON_CHARS - 1).chain(['…']).collect()
}

/// Nothing when a probability is missing.
fn decide(question: Question, probabilities: &BTreeMap<String, f64>, threshold: f64) -> Option<CheckAnswer> {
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
