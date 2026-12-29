//! The client for decision models, which give probabilities for fixed questions instead of text.

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::header::HeaderMap;
use serde_json::{Map, Value, json};

use crate::config::{DecisionFormat, DecisionSettings};
use crate::error::Error;
use crate::llm::http::{Http, Timeouts, bad, bearer, endpoint};
use crate::llm::types::{LlmError, estimate};
use crate::store::Usage;

/// All that one request may take. A run waits for it, and the language model can answer instead.
const LIMIT: Duration = Duration::from_secs(10);
/// Far more than the probabilities of any questions take.
const ANSWER_BYTES: usize = 1024 * 1024;
/// Servers round what they send.
const SUM_TOLERANCE: f64 = 0.05;
/// The key of the one probability that a question for yes or no has.
const YES: &str = "yes";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    YesNo,
    /// Each value with its description.
    Choice(Vec<(String, String)>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionQuestion {
    /// Unique in a request.
    pub name: String,
    pub instructions: String,
    pub asked: Asked,
}

pub struct DecisionClient {
    http: Http,
    format: DecisionFormat,
    model: String,
}

impl DecisionClient {
    pub fn new(settings: &DecisionSettings) -> Result<Self, Error> {
        Self::with_timeout(settings, LIMIT)
    }

    /// For tests, which cannot wait as long.
    pub fn with_timeout(settings: &DecisionSettings, limit: Duration) -> Result<Self, Error> {
        const NAME: &str = "app.decision";
        let path = match settings.format {
            DecisionFormat::Systemone => "systemone",
            DecisionFormat::Decisions => "decisions",
        };
        let url = endpoint(NAME, Some(settings.base_url.clone()), &["v1", path])?;
        let timeouts = Timeouts { connect: limit, idle: limit, total: limit };
        let http =
            Http::new(NAME, settings.api_key.as_ref(), url, HeaderMap::new(), bearer, timeouts)?.without_reasons();
        Ok(Self { http, format: settings.format, model: settings.model.clone() })
    }

    /// The host and port, as a person would name the server.
    pub fn host(&self) -> String {
        self.http.host()
    }

    /// Probabilities by question name; one without a usable answer is missing. A question for yes or no has only that
    /// of `yes`, a choice has that of each value.
    pub async fn ask(
        &self,
        evidence: &str,
        questions: &[DecisionQuestion],
    ) -> Result<(BTreeMap<String, BTreeMap<String, f64>>, Usage), LlmError> {
        let mut reading = self.http.post(&self.body(evidence, questions)).await?;
        let mut answer = Vec::new();
        while reading.read_into(&mut answer, false).await? {
            if answer.len() > ANSWER_BYTES {
                return Err(bad("it is too long"));
            }
        }
        let answer: Value = serde_json::from_slice(&answer).map_err(|_| bad("broken JSON"))?;
        let answers = &answer["answers"];
        let readable = match self.format {
            DecisionFormat::Systemone => answers.is_object(),
            DecisionFormat::Decisions => answers.is_array(),
        };
        if !readable {
            return Err(bad("no answers"));
        }
        let usable =
            |question: &DecisionQuestion| Some((question.name.clone(), self.probabilities(answers, question)?));
        let probabilities = questions.iter().filter_map(usable).collect();
        let count = |key: &str| answer["usage"][key].as_u64().and_then(|n| u32::try_from(n).ok());
        let input = count("input_tokens").unwrap_or_else(|| estimate_input(evidence, questions));
        Ok((probabilities, Usage { input, output: count("output_tokens").unwrap_or(0) }))
    }

    fn body(&self, evidence: &str, questions: &[DecisionQuestion]) -> Value {
        match self.format {
            DecisionFormat::Systemone => {
                let questions: Map<String, Value> =
                    questions.iter().map(|q| (q.name.clone(), system_one_question(q))).collect();
                json!({"model": self.model, "state": evidence, "questions": questions})
            }
            DecisionFormat::Decisions => {
                let questions: Vec<Value> = questions.iter().map(decisions_question).collect();
                json!({"model": self.model, "input": evidence, "questions": questions})
            }
        }
    }

    /// Nothing unless the answer to the question is whole and makes sense.
    fn probabilities(&self, answers: &Value, question: &DecisionQuestion) -> Option<BTreeMap<String, f64>> {
        let (answer, kind, yes) = match self.format {
            DecisionFormat::Systemone => (answers.get(&question.name)?, "noul", "noul"),
            DecisionFormat::Decisions => (only(answers, "name", &question.name)?, "predicate", "probability"),
        };
        let kind = if question.asked == Asked::YesNo { kind } else { "choice" };
        // A refusal has a type of its own.
        if answer["type"].as_str().is_some_and(|given| given != kind) {
            return None;
        }
        let Asked::Choice(options) = &question.asked else {
            return Some(BTreeMap::from([(YES.to_owned(), probability(&answer[yes])?)]));
        };
        let given = &answer["probabilities"];
        let of = |value: &str| match self.format {
            DecisionFormat::Systemone => probability(given.get(value)?),
            DecisionFormat::Decisions => probability(&only(given, "value", value)?["probability"]),
        };
        let found: BTreeMap<String, f64> =
            options.iter().map(|(value, _)| Some((value.clone(), of(value)?))).collect::<Option<_>>()?;
        // A little more, so that a sum exactly at the limit does not depend on how it is rounded.
        let near_one = (found.values().sum::<f64>() - 1.0).abs() <= SUM_TOLERANCE + 1e-9;
        near_one.then_some(found)
    }
}

fn system_one_question(question: &DecisionQuestion) -> Value {
    let instructions = &question.instructions;
    match &question.asked {
        Asked::YesNo => json!({"type": "noul", "instructions": instructions}),
        Asked::Choice(options) => {
            let criteria: Map<String, Value> =
                options.iter().map(|(value, description)| (value.clone(), description.as_str().into())).collect();
            json!({"type": "choice", "instructions": instructions, "criteria": criteria})
        }
    }
}

fn decisions_question(question: &DecisionQuestion) -> Value {
    let DecisionQuestion { name, instructions, asked } = question;
    match asked {
        Asked::YesNo => json!({"type": "predicate", "name": name, "instructions": instructions}),
        Asked::Choice(options) => {
            let choices: Vec<Value> = options
                .iter()
                .map(|(value, description)| json!({"value": value, "description": description}))
                .collect();
            json!({"type": "choice", "name": name, "instructions": instructions, "choices": choices})
        }
    }
}

/// The entry of a list whose `key` is `value`. With two of them nothing says which one counts.
fn only<'a>(list: &'a Value, key: &str, value: &str) -> Option<&'a Value> {
    let mut found = list.as_array()?.iter().filter(|entry| entry[key] == value);
    let entry = found.next()?;
    found.next().is_none().then_some(entry)
}

fn probability(value: &Value) -> Option<f64> {
    value.as_f64().filter(|p| (0.0..=1.0).contains(p))
}

fn estimate_input(evidence: &str, questions: &[DecisionQuestion]) -> u32 {
    let of_question = |question: &DecisionQuestion| {
        let options: &[(String, String)] = match &question.asked {
            Asked::YesNo => &[],
            Asked::Choice(options) => options,
        };
        let options = options.iter().map(|(value, description)| estimate(value).saturating_add(estimate(description)));
        options.fold(estimate(&question.instructions), u32::saturating_add)
    };
    questions.iter().map(of_question).fold(estimate(evidence), u32::saturating_add)
}
