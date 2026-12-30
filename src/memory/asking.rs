//! One question to the model of the role `memory` that is answered with a JSON object, and whether it was the fault of
//! the text when it is not.

use std::time::Duration;

use serde_json::Value;

use crate::engine::question;
use crate::error::Error;
use crate::llm::{Finish, LlmError, Pool, PoolError, Request, object_in};
use crate::memory::valid::sameness;
use crate::store::Usage;
use crate::tools::redact::Redactor;

pub(super) const NO_ANSWER: &str = "The model gave no answer that can be used.";

/// For judges that the librarian asks: as long as any other request of it may take, because nobody waits.
pub(super) const LONGEST: Duration = Duration::from_secs(5 * 60);

pub(super) struct Asker<'a> {
    pub(super) backends: &'a Pool,
    pub(super) redactor: &'a Redactor,
    /// In place of the sentence of the error itself, which is about a chat.
    pub(super) too_long: &'static str,
}

pub(super) struct Question<'a> {
    pub(super) system: &'a str,
    pub(super) text: String,
    pub(super) schema: &'a Value,
    pub(super) max_tokens: u32,
    /// A request with this text has failed before.
    pub(super) tried: bool,
}

pub(super) struct Answer {
    /// Without secrets. Nothing if there was none, or if the answer was cut off, because it can then end within a text.
    pub(super) object: Option<Value>,
    pub(super) backend: String,
    pub(super) usage: Usage,
}

/// To be saved before [`Asker::is_about_the_text`], which can end in the middle: then it is known the next time that this
/// text has failed.
pub(super) struct Failure {
    pub(super) error: LlmError,
    pub(super) sentence: String,
    pub(super) backend: Option<String>,
}

impl Asker<'_> {
    /// An error when the text was tried before and the model is not there now, which says nothing about the text.
    pub(super) async fn ask(&self, asked: Question<'_>) -> Result<Result<Answer, Failure>, Error> {
        let Question { system, text, schema, max_tokens, tried } = asked;
        // Before the text, because that may end the server, and then nobody could say whose fault it was.
        if tried {
            self.is_there().await?;
        }
        let messages = [question(text)];
        let request = Request { system, messages: &messages, tools: &[], max_tokens, schema: Some(schema) };
        Ok(match self.backends.call(&request, &mut |_| {}).await {
            Ok((completion, backend)) => {
                let object = object_in(&self.redactor.clean(&completion.content));
                let object = object.filter(|_| completion.finish != Finish::Length);
                Ok(Answer { object, backend, usage: completion.usage })
            }
            Err(error) => Err(Failure {
                sentence: self.sentence(&error),
                backend: Some(error.backend).filter(|name| !name.is_empty()),
                error: error.error,
            }),
        })
    }

    fn sentence(&self, error: &PoolError) -> String {
        match error.error {
            LlmError::ContextTooLarge => self.too_long.to_owned(),
            _ => self.redactor.clean(&error.to_string()),
        }
    }

    /// An error if the model does not even answer a small request.
    pub(super) async fn is_there(&self) -> Result<(), Error> {
        self.probe().await.map_err(|error| Error::Endpoint(self.sentence(&error)))
    }

    /// A small request that every model can answer.
    async fn probe(&self) -> Result<(), PoolError> {
        let messages = [question("Answer with the word yes.".to_owned())];
        let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 16, schema: None };
        self.backends.call(&request, &mut |_| {}).await.map(|_| ())
    }

    /// Whether the model would have answered to something else, so that this counts as a try of a text that has not
    /// failed before. One that is away or takes nothing says nothing about the text, which would otherwise be passed over.
    pub(super) async fn is_about_the_text(&self, failure: &Failure) -> bool {
        match failure.error {
            LlmError::ContextTooLarge => true,
            LlmError::Unreachable | LlmError::Unauthorized | LlmError::RateLimited { .. } => false,
            LlmError::TimedOut | LlmError::BadResponse(_) | LlmError::Status(_) => self.probe().await.is_ok(),
        }
    }
}

/// A small model repeats the examples of its prompt when it finds nothing else to say.
pub(super) fn is_an_example(prompt: &str, text: &str) -> bool {
    let (prompt, text) = (sameness(prompt), sameness(text));
    ["", "."].iter().any(|end| prompt.contains(&format!("\"{text}{end}\"")))
}
