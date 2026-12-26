mod openai;
mod types;

pub use openai::{OpenAi, Timeouts};
pub use types::{Completion, Finish, LlmError, OnDelta, Request, estimate};

pub enum Backend {
    OpenAi(OpenAi),
}

impl Backend {
    pub async fn complete(&self, req: &Request<'_>, on_delta: OnDelta<'_>) -> Result<Completion, LlmError> {
        match self {
            Self::OpenAi(b) => b.complete(req, on_delta).await,
        }
    }
}
