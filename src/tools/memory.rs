//! The tool `append_memory`: what it saves, and what of that has to wait for the owner.
//!
//! With content from outside in view, the model may only repeat what that wants it to save. So nothing it writes then
//! is used without the owner's yes, and only what code has found in the owner's own message is.

use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::memory::valid;
use crate::store::memories::{Added, Asked, Memory, MemoryState, NewMemory, Source};
use crate::tools::path::{readable, without_marks};
use crate::tools::{Caller, Refusal, ToolOutput, Toolbox, text_arg};

const UNFIT_QUOTE: &str = "The owner's words around this quote are too short or not fit to be a memory by themselves; \
call append_memory again without quote, and entry waits for the owner's approval.";
const NOT_POSSIBLE: &str = "The memories cannot be reached because of an internal error; try again later.";

impl Toolbox {
    pub(super) async fn append_memory(&self, args: &Map<String, Value>, caller: Caller<'_>) -> ToolOutput {
        self.save_memory(args, caller).await.unwrap_or_else(|refusal| refusal.told(caller.run, NOT_POSSIBLE))
    }

    async fn save_memory(&self, args: &Map<String, Value>, caller: Caller<'_>) -> Result<ToolOutput, Refusal> {
        // A worker does not see the conversation, so what it takes for a quotation is what somebody told it.
        let is_worker = caller.scope.worker.is_some();
        let quote = if is_worker { None } else { self.own_words(text_arg(args, "quote"), caller.run).await? };
        let content = match &quote {
            Some(quote) if caller.outside => valid::memory(quote).map_err(|_| UNFIT_QUOTE)?,
            _ => valid::memory(&self.redactor.clean(text_arg(args, "entry")))?,
        };
        let memory = NewMemory {
            source: if is_worker { Source::Worker } else { Source::Chat },
            stated: quote.is_some(),
            outside: caller.outside,
            quote: if caller.outside { quote.map(|_| content.clone()) } else { quote },
            content,
            asked: Some(Asked { run: caller.run, message: caller.message, call: caller.call.to_owned() }),
        };
        Ok(ToolOutput::done(match self.store.add_memory(memory, OffsetDateTime::now_utc()).await? {
            Added::New(memory) => saved(&memory),
            Added::Known(Memory { id, state: MemoryState::Waiting, .. }) => {
                format!("Memory {id} says that already and waits for the owner's approval.")
            }
            Added::Known(Memory { id, .. }) => format!("Memory {id} says that already."),
        }))
    }

    /// What the user has typed around the quoted words in the conversation that the run belongs to, the last time that
    /// they did.
    async fn own_words(&self, quote: &str, run: i64) -> Result<Option<String>, Refusal> {
        if quote.trim().is_empty() {
            return Ok(None);
        }
        let run = self.store.run(run).await?;
        let mut messages = self.store.context(&run).await?.messages;
        // Those of the run too that are archived by now.
        messages.retain(|message| message.run_id != run.id);
        messages.extend(self.store.run_messages(&run).await?);
        messages.reverse();
        Ok(valid::quoted_in(quote, &messages).map(|words| self.redactor.clean(&words)))
    }
}

/// The answer to a call that has saved this memory, also when it is made again.
pub(super) fn saved(memory: &Memory) -> String {
    let Memory { id, content, .. } = memory;
    match memory.state {
        MemoryState::Waiting => {
            format!(
                "Memory {id} waits for the owner's approval on the page Memories, because outside content is in view."
            )
        }
        MemoryState::Active if memory.outside && memory.stated && memory.quote.as_ref() == Some(content) => {
            format!(
                "Saved as memory {id} in the owner's own words, because outside content is in view: \"{}\"",
                without_marks(&readable(content))
            )
        }
        MemoryState::Active => format!("Saved as memory {id}."),
        MemoryState::Replaced | MemoryState::Rejected | MemoryState::Deleted => {
            format!("Memory {id} was saved, but is no longer used.")
        }
    }
}
