use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::llm::http::bad;
use crate::store::{ImageRef, Message, Picture, ToolCall, Usage, View};
use crate::tools::defs::ToolDef;
use crate::tools::path::without_marks;

#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [ToolDef],
    pub max_tokens: u32,
    /// What the answer has to look like: every object in it needs `additionalProperties: false` and all of its fields
    /// in `required`. A server that takes no schemas answers without, so the answer may still look different.
    pub schema: Option<&'a Value>,
}

/// What several attempts at the same request share.
#[derive(Debug, Default)]
pub(super) struct Tries {
    /// The server has refused its schema or its images.
    pub refused: bool,
    /// Another server that sees images can still be asked.
    pub others_see: bool,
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
    /// The whole sentence for the user.
    #[error("{0}")]
    BadResponse(String),
}

pub type OnDelta<'a> = &'a mut (dyn FnMut(&str) + Send);

/// A rough token count for servers that report none; three bytes per token errs on the high side.
pub fn estimate(text: &str) -> u32 {
    u32::try_from(text.len().div_ceil(3)).unwrap_or(u32::MAX)
}

/// About what one takes that is as large as [`crate::files::scaled`] leaves it.
const IMAGE_TOKENS: u32 = 1600;

/// Of an image that a model without eyes is asked about.
pub(crate) const UNSEEN: &str = "this model cannot see images";

/// What the user has written, and the names of the images that came with it. `sees` is false for a model that is given
/// only this.
pub(crate) fn text_of(message: &Message, sees: bool) -> Cow<'_, str> {
    if message.images.is_empty() {
        return Cow::Borrowed(&message.content);
    }
    let names = message.images.iter().map(|image| named(image, sees)).collect::<Vec<_>>().join("\n");
    let text = message.content.trim_end();
    Cow::Owned(if text.is_empty() { names } else { format!("{text}\n\n{names}") })
}

fn named(image: &ImageRef, sees: bool) -> String {
    let path = image.workspace_path.as_ref().map(|path| format!(", saved as {path}")).unwrap_or_default();
    let note = match &image.view {
        View::Left(reason) => format!("; {reason}"),
        View::Unread | View::Picture(_) if !sees => format!("; {UNSEEN}"),
        View::Unread | View::Picture(_) => String::new(),
    };
    without_marks(&format!("[image {}{path}{note}]", image.name))
}

/// Leaves of the images only their names, with the reason. Those that have one already keep it.
pub(crate) fn without_images(messages: &mut [Message], reason: &'static str) {
    for image in messages.iter_mut().flat_map(|message| &mut message.images) {
        if !matches!(image.view, View::Left(_)) {
            image.view = View::Left(reason.into());
        }
    }
}

pub(super) fn has_pictures(messages: &[Message]) -> bool {
    messages.iter().any(|message| pictures(message).next().is_some())
}

pub(super) fn pictures(message: &Message) -> impl Iterator<Item = &Picture> {
    message.images.iter().filter_map(|image| match &image.view {
        View::Picture(picture) => Some(picture.as_ref()),
        View::Unread | View::Left(_) => None,
    })
}

pub(crate) fn estimate_message(message: &Message) -> u32 {
    let images = message.images.iter().filter(|image| !matches!(image.view, View::Left(_))).count();
    let images = u32::try_from(images).unwrap_or(u32::MAX).saturating_mul(IMAGE_TOKENS);
    let calls = message.tool_calls.iter().map(|c| estimate(&c.name).saturating_add(estimate(&c.arguments)));
    calls.fold(estimate(&text_of(message, true)).saturating_add(images), u32::saturating_add)
}

/// Everything a request takes; also for servers that report no usage.
pub(crate) fn estimate_input(req: &Request<'_>) -> u32 {
    let messages = req.messages.iter().map(estimate_message);
    let tools =
        req.tools.iter().map(|t| estimate(&t.name) + estimate(&t.description) + estimate(&t.parameters.to_string()));
    let schema = req.schema.map(|schema| estimate(&schema.to_string()));
    messages.chain(tools).chain(schema).fold(estimate(req.system), u32::saturating_add)
}

/// Puts together what was read of an answer. A call without an id, or with one already taken, gets one.
pub(super) fn completion(
    content: String,
    reasoning: String,
    mut calls: Vec<ToolCall>,
    ending: Finish,
    usage: Usage,
) -> Result<Completion, LlmError> {
    for position in 0..calls.len() {
        let (before, rest) = calls.split_at_mut(position);
        let call = &mut rest[0];
        if call.name.is_empty() {
            return Err(bad("a tool call without a name"));
        }
        if call.id.is_empty() || before.iter().any(|c| c.id == call.id) {
            call.id = new_call_id();
        }
    }
    let finish = match ending {
        Finish::Length => Finish::Length,
        _ if !calls.is_empty() => Finish::ToolCalls,
        _ => Finish::Stop,
    };
    Ok(Completion { content, reasoning: Some(reasoning).filter(|r| !r.is_empty()), calls, finish, usage })
}

/// Unique across restarts, because results are matched to calls by id.
fn new_call_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!("call_{time:x}_{:x}", NEXT.fetch_add(1, Ordering::Relaxed))
}
