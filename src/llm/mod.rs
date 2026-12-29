mod anthropic;
mod decision;
pub(crate) mod http;
mod object;
mod openai;
mod pool;
mod types;

pub use anthropic::Anthropic;
pub use decision::{Asked, DecisionClient, DecisionQuestion};
pub use http::Timeouts;
pub use object::object_in;
pub use openai::OpenAi;
pub use pool::{NamedBackend, Pool, PoolError, Progress};
pub use types::{Completion, Finish, LlmError, OnDelta, Request, estimate};
pub(crate) use types::{UNSEEN, estimate_input, estimate_message, text_of, without_images};

use crate::config::{BackendConfig, Provider};
use crate::error::Error;

pub enum Backend {
    OpenAi(OpenAi),
    Anthropic(Anthropic),
}

impl Backend {
    pub fn new(config: &BackendConfig) -> Result<Self, Error> {
        Ok(match config.provider {
            Provider::Openai => Self::OpenAi(OpenAi::new(config)?),
            Provider::Anthropic => Self::Anthropic(Anthropic::new(config)?),
        })
    }

    pub async fn complete(&self, req: &Request<'_>, on_delta: OnDelta<'_>) -> Result<Completion, LlmError> {
        self.attempt(req, &mut false, on_delta).await
    }

    /// One of several attempts at the same request, which share `refused`: whether its schema or its images were refused.
    async fn attempt(
        &self,
        req: &Request<'_>,
        refused: &mut bool,
        on_delta: OnDelta<'_>,
    ) -> Result<Completion, LlmError> {
        match self {
            Self::OpenAi(b) => b.attempt(req, refused, on_delta).await,
            Self::Anthropic(b) => b.attempt(req, refused, on_delta).await,
        }
    }

    /// Whether the server answers at all, asked in a way that costs no tokens.
    pub async fn reachable(&self) -> bool {
        match self {
            Self::OpenAi(b) => b.reachable().await,
            Self::Anthropic(b) => b.reachable().await,
        }
    }

    fn host(&self) -> String {
        match self {
            Self::OpenAi(b) => b.host(),
            Self::Anthropic(b) => b.host(),
        }
    }
}
