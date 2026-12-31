//! The backends of one role, asked in order until one answers.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use crate::config::BackendConfig;
use crate::error::Error;
use crate::llm::Backend;
use crate::llm::types::{Completion, LlmError, Request, Tries, has_pictures};

const RATE_LIMIT_WAITS: u32 = 5;
const FIRST_WAIT: Duration = Duration::from_secs(2);
const SHORTEST_WAIT: Duration = Duration::from_secs(1);
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// A configured backend and the connection to it. Roles that name the same backend share one.
pub struct NamedBackend {
    pub config: BackendConfig,
    pub backend: Backend,
}

impl NamedBackend {
    pub fn new(config: &BackendConfig) -> Result<Self, Error> {
        Ok(Self { config: config.clone(), backend: Backend::new(config)? })
    }
}

pub enum Progress<'a> {
    Delta(&'a str),
    /// The attempt that sent the text so far has failed: drop that text.
    Restarted,
}

/// Why no answer came, and from which backend the last reason was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolError {
    pub error: LlmError,
    pub backend: String,
    pub host: String,
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { error, backend, host } = self;
        match error {
            LlmError::Unauthorized => {
                write!(f, "The model server refused the key for backend {backend}. Check api_key.")
            }
            LlmError::Unreachable => {
                write!(f, "The model server at {host} cannot be reached. Check that it is running.")
            }
            other => other.fmt(f),
        }
    }
}

impl std::error::Error for PoolError {}

#[derive(Clone)]
pub struct Pool {
    backends: Vec<Arc<NamedBackend>>,
}

impl Pool {
    /// Only the pool of a role that may be left unset can be empty.
    pub fn new(backends: Vec<Arc<NamedBackend>>) -> Self {
        Self { backends }
    }

    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }

    /// The same backends after this one.
    pub fn led_by(&self, first: &Arc<NamedBackend>) -> Self {
        let others = self.backends.iter().filter(|other| other.config.name != first.config.name);
        Self { backends: std::iter::once(first).chain(others).cloned().collect() }
    }

    /// Only the first backend that has this model.
    pub(crate) fn only(&self, model: &str) -> Self {
        Self { backends: self.backends.iter().filter(|named| named.config.model == model).take(1).cloned().collect() }
    }

    /// Those with one of these models.
    pub(crate) fn of(&self, models: &BTreeSet<&str>) -> Self {
        let is_of = |named: &&Arc<NamedBackend>| models.contains(named.config.model.as_str());
        Self { backends: self.backends.iter().filter(is_of).cloned().collect() }
    }

    /// Those whose model sees images first. The others only follow because an answer without the image is better than
    /// none.
    pub fn seeing(&self) -> Self {
        let (seeing, others): (Vec<_>, Vec<_>) = self.backends.iter().cloned().partition(|named| named.config.images);
        Self { backends: [seeing, others].concat() }
    }

    pub fn configs(&self) -> impl Iterator<Item = &BackendConfig> {
        self.backends.iter().map(|named| &named.config)
    }

    /// The one behind the backend of this name.
    pub fn model(&self, backend: &str) -> Option<&str> {
        self.configs().find(|config| config.name == backend).map(|config| config.model.as_str())
    }

    /// The name and the host of each backend.
    pub fn hosts(&self) -> impl Iterator<Item = (&str, String)> {
        self.backends.iter().map(|named| (named.config.name.as_str(), named.backend.host()))
    }

    /// How many tokens an answer may take for which `enough` are enough. A reasoning model needs all it has, also when it
    /// only takes over from another one.
    pub fn longest_answer(&self, enough: u32) -> u32 {
        let reasoning = self.configs().filter(|config| config.reasoning).map(|config| config.max_tokens);
        reasoning.max().map_or(enough, |most| most.max(enough))
    }

    /// In bytes, how much text a request has room for beside the `taken` tokens and an answer of `max_tokens`, whichever
    /// of the backends it goes to. Never more than half of a context, because an estimate can be wrong.
    pub fn room(&self, taken: u32, max_tokens: u32) -> usize {
        let tokens = self.configs().map(|config| {
            let left = config.context_size.saturating_sub(max_tokens.min(config.max_tokens)).saturating_sub(taken);
            left.min(config.context_size / 2)
        });
        // The reverse of `estimate`.
        tokens.min().unwrap_or_default() as usize * 3
    }

    /// Must not be called on an empty pool.
    pub fn primary(&self) -> &BackendConfig {
        &self.backends[0].config
    }

    /// The answer and the name of the backend that gave it.
    pub async fn call(
        &self,
        req: &Request<'_>,
        on: &mut (dyn FnMut(Progress<'_>) + Send),
    ) -> Result<(Completion, String), PoolError> {
        let mut failure = PoolError {
            error: LlmError::BadResponse("No model server is set. Set app.roles.base to a backend.".into()),
            backend: String::new(),
            host: String::new(),
        };
        let ordered = if has_pictures(req.messages) { self.seeing() } else { self.clone() };
        for (position, named) in ordered.backends.iter().enumerate() {
            let name = &named.config.name;
            let others = &ordered.backends[position + 1..];
            let (has_next, others_see) = (!others.is_empty(), others.iter().any(|other| other.config.images));
            match ask(named, req, has_next, others_see, on).await {
                Ok(completion) => return Ok((completion, name.clone())),
                Err(error) => {
                    tracing::warn!(backend = %name, %error, "the backend failed");
                    failure = PoolError { error, backend: name.clone(), host: named.backend.host() };
                }
            }
            // Another backend would only hide that the conversation has to be shortened.
            if failure.error == LlmError::ContextTooLarge {
                break;
            }
        }
        Err(failure)
    }
}

/// Asks one backend, waiting while it says that it is busy.
async fn ask(
    named: &NamedBackend,
    req: &Request<'_>,
    has_next: bool,
    others_see: bool,
    on: &mut (dyn FnMut(Progress<'_>) + Send),
) -> Result<Completion, LlmError> {
    let req = Request { max_tokens: req.max_tokens.min(named.config.max_tokens), ..*req };
    let mut backoff = FIRST_WAIT;
    let mut waits = 0;
    let mut tries = Tries { others_see, ..Tries::default() };
    loop {
        let mut shown = false;
        let result = named
            .backend
            .attempt(&req, &mut tries, &mut |text: &str| {
                shown = true;
                on(Progress::Delta(text));
            })
            .await;
        if result.is_err() && shown {
            on(Progress::Restarted);
        }
        let Err(LlmError::RateLimited { retry_after }) = result else {
            return result;
        };
        let wait = retry_after.unwrap_or(backoff);
        // A long wait is not worth it while another backend can answer now.
        if waits == RATE_LIMIT_WAITS || (has_next && wait > LONGEST_WAIT) {
            return result;
        }
        // A server may answer `retry-after: 0`, which would be asked again at once.
        let pause = wait.clamp(SHORTEST_WAIT, LONGEST_WAIT);
        tracing::info!(backend = %named.config.name, wait_ms = pause.as_millis(), "the backend is busy; waiting");
        tokio::time::sleep(pause).await;
        waits += 1;
        backoff = (backoff * 2).min(LONGEST_WAIT);
    }
}
