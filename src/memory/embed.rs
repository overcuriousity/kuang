//! The client for the endpoint that turns texts into vectors.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::header::HeaderMap;
use serde_json::{Value, json};

use crate::config::Embeddings;
use crate::error::Error;
use crate::llm::http::{Http, bad, bearer, endpoint};
use crate::llm::{LlmError, Timeouts};
use crate::tools::redact::Redactor;

/// A search waits for it, and words alone find something too.
const QUERY: Duration = Duration::from_secs(3);
const DOCUMENTS: Duration = Duration::from_secs(60);
/// More than 8000 numbers take when each is written with all of its digits.
const ANSWER_BYTES_PER_TEXT: usize = 256 * 1024;

pub struct Embedder {
    queries: Http,
    documents: Http,
    settings: Embeddings,
    /// With the dimensions if they are set, because the same model gives other vectors with others.
    model: String,
    redactor: Redactor,
    /// Why a request has failed, the first time that one did.
    failure: OnceLock<String>,
}

impl Embedder {
    pub fn new(settings: &Embeddings, redactor: Redactor) -> Result<Self, Error> {
        Self::with_limit(settings, redactor, DOCUMENTS)
    }

    /// `limit` is for each request with documents.
    pub fn with_limit(settings: &Embeddings, redactor: Redactor, limit: Duration) -> Result<Self, Error> {
        const NAME: &str = "app.memory.embeddings";
        let http = |limit| {
            let url = endpoint(NAME, Some(settings.base_url.clone()), &["embeddings"])?;
            let timeouts = Timeouts { connect: limit, idle: limit, total: limit };
            Http::new(NAME, settings.api_key.as_ref(), url, HeaderMap::new(), bearer, timeouts).map(Http::silent)
        };
        let model = match settings.dimensions {
            Some(dimensions) => format!("{}@{dimensions}", settings.model),
            None => settings.model.clone(),
        };
        Ok(Self {
            queries: http(QUERY)?,
            documents: http(limit)?,
            settings: settings.clone(),
            model,
            redactor,
            failure: OnceLock::new(),
        })
    }

    /// What vectors are kept under. Those of two models cannot be compared.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// Why the first request that did has failed.
    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.get().map(String::as_str)
    }

    /// Where the texts go.
    pub(crate) fn host(&self) -> String {
        self.documents.host()
    }

    /// How many texts one request has at most.
    pub(super) fn batch(&self) -> usize {
        self.settings.batch.max(1)
    }

    pub(super) fn min_similarity(&self) -> f32 {
        self.settings.min_similarity
    }

    pub(super) fn merge_similarity(&self) -> f32 {
        self.settings.merge_similarity
    }

    /// One vector of length 1 for each text, in the same order. If one text is refused, there are none.
    pub async fn documents(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, LlmError> {
        let mut vectors = Vec::with_capacity(texts.len());
        for texts in texts.chunks(self.batch()) {
            let texts = texts.iter().map(|text| self.prepared(&self.settings.document_prefix, text)).collect();
            vectors.extend(self.ask(&self.documents, texts).await?);
        }
        same_length(&vectors)?;
        Ok(vectors)
    }

    /// The vector of what is searched for, of length 1.
    pub async fn query(&self, text: &str) -> Result<Vec<f32>, LlmError> {
        let text = self.prepared(&self.settings.query_prefix, text);
        self.ask(&self.queries, vec![text]).await?.pop().ok_or_else(|| bad("no vectors"))
    }

    fn prepared(&self, prefix: &str, text: &str) -> String {
        // Before the cut, which could leave a part of a secret that is not known as one.
        let text = self.redactor.clean(text);
        prefix.chars().chain(text.chars().take(self.settings.max_chars)).collect()
    }

    async fn ask(&self, http: &Http, texts: Vec<String>) -> Result<Vec<Vec<f32>>, LlmError> {
        let answer = self.send(http, texts).await;
        if let Err(error) = &answer {
            self.failure.get_or_init(|| sentence(error));
        }
        answer
    }

    async fn send(&self, http: &Http, texts: Vec<String>) -> Result<Vec<Vec<f32>>, LlmError> {
        let count = texts.len();
        let mut body = json!({"model": self.settings.model, "input": texts});
        if let Some(dimensions) = self.settings.dimensions {
            body["dimensions"] = dimensions.into();
        }
        let mut reading = http.post(&body).await?;
        let mut answer = Vec::new();
        while reading.read_into(&mut answer, false).await? {
            if answer.len() > ANSWER_BYTES_PER_TEXT.saturating_mul(count) {
                return Err(bad("it is too long"));
            }
        }
        let answer: Value = serde_json::from_slice(&answer).map_err(|_| bad("broken JSON"))?;
        let vectors = in_order(&answer, count)?;
        same_length(&vectors)?;
        let set = self.settings.dimensions.and_then(|dimensions| usize::try_from(dimensions).ok());
        if set.is_some_and(|set| vectors.iter().any(|vector| vector.len() != set)) {
            return Err(bad("its vectors do not have the dimensions that are set"));
        }
        Ok(vectors)
    }
}

/// The sentences of the client are about the model server, which is another one, and about conversations.
pub fn sentence(error: &LlmError) -> String {
    match error {
        LlmError::ContextTooLarge => {
            "The request is too large for the embeddings endpoint. Lower max_chars or batch in \
                                      app.memory.embeddings."
                .to_owned()
        }
        other => other.to_string().replace("The model server", "The embeddings endpoint"),
    }
}

/// Servers may answer in any order, and only the index says which text a vector is of.
fn in_order(answer: &Value, count: usize) -> Result<Vec<Vec<f32>>, LlmError> {
    let data = answer["data"].as_array().ok_or_else(|| bad("no vectors"))?;
    if data.len() != count {
        return Err(bad("another number of vectors than of texts"));
    }
    let mut places: Vec<Option<Vec<f32>>> = vec![None; count];
    for entry in data {
        let index = entry["index"].as_u64().and_then(|index| usize::try_from(index).ok());
        let place = index.and_then(|index| places.get_mut(index));
        let place = place.ok_or_else(|| bad("a vector without the index of a text"))?;
        if place.replace(unit(&entry["embedding"])?).is_some() {
            return Err(bad("two vectors with the same index"));
        }
    }
    places.into_iter().collect::<Option<_>>().ok_or_else(|| bad("no vectors"))
}

/// The vector brought to length 1, so that the product of two is their similarity.
fn unit(vector: &Value) -> Result<Vec<f32>, LlmError> {
    let numbers = vector.as_array().and_then(|list| list.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>());
    let numbers = numbers.ok_or_else(|| bad("a vector that is no list of numbers"))?;
    let length = numbers.iter().map(|number| number * number).sum::<f64>().sqrt();
    if !length.is_finite() {
        return Err(bad("a vector that is not finite"));
    }
    if length == 0.0 {
        return Err(bad("a vector of only zeros"));
    }
    Ok(numbers.iter().map(|number| (number / length) as f32).collect())
}

fn same_length(vectors: &[Vec<f32>]) -> Result<(), LlmError> {
    if vectors.windows(2).any(|pair| pair[0].len() != pair[1].len()) {
        return Err(bad("vectors of different lengths"));
    }
    Ok(())
}
