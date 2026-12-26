//! Puts a summary in the place of the older part of a conversation.

use std::time::Instant;

use serde_json::json;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::engine::advance::{Advance, CANCELLED, Engine};
use crate::engine::context::{cut, history};
use crate::engine::recover::INTERRUPTED;
use crate::error::Error;
use crate::llm::{Finish, LlmError, PoolError, Request, estimate, estimate_message};
use crate::store::{Conversation, Message, Role, Run, StepEnd, StepKind, StepStatus, Summary, Usage};

const NO_SUMMARY: &str = "The model gave no usable summary; send /compact again, or /new to start empty.";
const CHANGED: &str = "The conversation changed in the meantime; send /compact again.";

/// What came of a wish to shorten a thread. The numbers are the tokens of a request, before and after.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Compacted {
    Done {
        from: u32,
        to: u32,
    },
    NothingToCut,
    /// The sentence for the user. The thread is as it was.
    Failed(String),
}

impl Engine {
    /// Shortens a thread in which no run is open.
    pub async fn compact(&self, thread: i64) -> Result<Compacted, Error> {
        let store = &self.parts.store;
        let before = store.thread_context(thread).await?;
        let count = cut(&before.messages, self.parts.context.keep_recent, None);
        let Some(last) = count.checked_sub(1).and_then(|last| before.messages.get(last)) else {
            return Ok(Compacted::NothingToCut);
        };
        let made = self.summarise(&before, count).await;
        tracing::info!(
            thread,
            backend = made.backend,
            input = made.usage.input,
            output = made.usage.output,
            "summarised"
        );
        let summary = match made.summary {
            Ok(summary) => summary,
            Err(sentence) => return Ok(Compacted::Failed(sentence)),
        };
        if !store.compact(None, last, count, &summary).await? {
            return Ok(Compacted::Failed(CHANGED.to_owned()));
        }
        let after = store.thread_context(thread).await?;
        Ok(Compacted::Done { from: self.context_used(&before), to: self.context_used(&after) })
    }

    /// How many messages to summarise before the model is asked, if it is needed and possible. One attempt in a run is
    /// enough: what is left after it are the newest messages, and `fit` makes those small enough.
    pub(super) async fn to_summarise(&self, run: &Run, conversation: &Conversation) -> Result<Option<usize>, Error> {
        // The summary takes a round, and the last one is for the answer.
        if run.rounds.saturating_add(1) >= self.parts.limits.rounds {
            return Ok(None);
        }
        let model = self.parts.base.primary();
        if self.context_used(conversation) <= model.context_size.saturating_sub(model.max_tokens) {
            return Ok(None);
        }
        let count = cut(&conversation.messages, self.parts.context.keep_recent, Some(run.id));
        if count == 0 || self.parts.store.has_compacted(run.id, INTERRUPTED).await? {
            return Ok(None);
        }
        Ok(Some(count))
    }

    /// The step that puts a summary in the place of the first `count` messages. The run goes on also when it fails.
    pub(super) async fn shorten(
        &self,
        run: &Run,
        conversation: &Conversation,
        count: usize,
        cancel: &CancellationToken,
    ) -> Result<Advance, Error> {
        let store = &self.parts.store;
        let last = count.checked_sub(1).and_then(|last| conversation.messages.get(last)).ok_or(Error::Impossible)?;
        let input = json!({"messages": count});
        let step =
            store.begin_step(run.id, StepKind::Compaction, StepStatus::Started, "compaction", None, &input).await?;
        let began = Instant::now();
        let made = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            made = self.summarise(conversation, count) => Some(made),
        };
        let mut end = StepEnd {
            status: StepStatus::Failed,
            output: CANCELLED.to_owned(),
            backend: None,
            usage: Usage::default(),
            outside: false,
            elapsed: began.elapsed(),
        };
        if let Some(made) = made {
            (end.backend, end.usage) = (made.backend, made.usage);
            end.output = match made.summary {
                Ok(summary) => {
                    let (output, outside) = (summary.content.clone(), summary.outside);
                    let done = StepEnd { status: StepStatus::Done, output, outside, ..end.clone() };
                    if store.compact(Some((step.id, done)), last, count, &summary).await? {
                        return self.standing(run.id).await;
                    }
                    CHANGED.to_owned()
                }
                Err(sentence) => sentence,
            };
            tracing::warn!(run = run.id, reason = %end.output, "the context was not summarised");
        }
        store.end_step(step.id, end, Vec::new()).await?;
        self.standing(run.id).await
    }

    /// A third of what the model that answers has room for, because `fit` cannot shorten what is in the system prompt.
    fn longest_summary(&self, conversation: &Conversation) -> u32 {
        let model = self.parts.base.primary();
        let fixed =
            self.context_used(&Conversation { user: conversation.user.clone(), summary: None, messages: Vec::new() });
        (model.context_size.saturating_sub(model.max_tokens).saturating_sub(fixed) / 3).max(1)
    }

    async fn summarise(&self, conversation: &Conversation, count: usize) -> Summarised {
        let Conversation { summary: prior, messages, .. } = conversation;
        let messages = messages.get(..count).unwrap_or(messages);
        let prompts = &self.parts.prompts;
        let model = self.parts.compaction.primary();
        let longest = self.longest_summary(conversation);
        let max_tokens = model.max_tokens.min(longest);
        let mut room = model.context_size.saturating_sub(max_tokens).saturating_sub(estimate(&prompts.compaction("")));
        let mut retried = false;
        let answered = loop {
            let history = history(prior.as_ref(), messages, room);
            let request =
                Request { system: "", messages: &[question(prompts.compaction(&history))], tools: &[], max_tokens };
            match self.parts.compaction.call(&request, &mut |_| {}).await {
                Err(PoolError { error: LlmError::ContextTooLarge, .. }) if !retried => {
                    retried = true;
                    room = room.min(estimate(&history)) / 2;
                }
                answered => break answered,
            }
        };
        let (completion, backend) = match answered {
            Ok(answered) => answered,
            Err(error) => {
                let sentence = match error.error {
                    // Its own sentence would send the user back to /compact.
                    LlmError::ContextTooLarge => NO_SUMMARY.to_owned(),
                    _ => self.parts.redactor.clean(&error.to_string()),
                };
                let backend = Some(error.backend).filter(|name| !name.is_empty());
                return Summarised { summary: Err(sentence), backend, usage: Usage::default() };
            }
        };
        let content = self.parts.redactor.clean(completion.content.trim());
        let replaced = messages.iter().map(estimate_message).fold(0, u32::saturating_add);
        let replaced = replaced.saturating_add(prior.as_ref().map_or(0, |s| estimate(&s.content)));
        // A part of a summary would lose the rest of what it replaces without a word.
        let usable = completion.finish != Finish::Length
            && !content.is_empty()
            && estimate(&content) < replaced
            && estimate(&content) <= longest;
        let outside = messages.iter().any(|m| m.outside) || prior.as_ref().is_some_and(|s| s.outside);
        let summary = if usable { Ok(Summary { content, outside }) } else { Err(NO_SUMMARY.to_owned()) };
        Summarised { summary, backend: Some(backend), usage: completion.usage }
    }
}

struct Summarised {
    /// The summary, or a sentence that says why there is none.
    summary: Result<Summary, String>,
    backend: Option<String>,
    usage: Usage,
}

/// A message of a request that belongs to no thread.
fn question(content: String) -> Message {
    Message {
        id: 0,
        thread_id: 0,
        run_id: 0,
        role: Role::User,
        content,
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}
