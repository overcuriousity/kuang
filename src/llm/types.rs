use std::time::Duration;

use crate::store::{Message, ToolCall, Usage};
use crate::tools::defs::ToolDef;

#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolDef],
    pub max_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub content: String,
    pub reasoning: Option<String>,
    pub calls: Vec<ToolCall>,
    pub finish: Finish,
    pub usage: Usage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finish {
    Stop,
    Length,
    ToolCalls,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LlmError {
    #[error("The model server is busy. Try again in a moment.")]
    RateLimited { retry_after: Option<Duration> },
    #[error("This conversation no longer fits the model. Use /compact or /new.")]
    ContextTooLarge,
    #[error("The model server took too long to answer. Try again.")]
    TimedOut,
    #[error("The model server refused the key. Check api_key.")]
    Unauthorized,
    #[error("The model server answered with status {0}. Check its log.")]
    Status(u16),
    #[error("The model server cannot be reached. Check that it is running.")]
    Unreachable,
    #[error("The model server's answer could not be read ({0}). Try again.")]
    BadResponse(String),
}

pub type OnDelta<'a> = &'a mut (dyn FnMut(&str) + Send);

/// A rough token count for servers that report none; three bytes per token errs on the high side.
pub fn estimate(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(3)).unwrap_or(u32::MAX)
}
