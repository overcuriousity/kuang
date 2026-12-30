//! Asks the model for the next answer of a run, shows it while it is written, and saves it.

use std::time::Instant;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::engine::advance::{Advance, CANCELLED, Engine, Frame};
use crate::engine::check::without_unanswered;
use crate::engine::context::{MOST_IMAGES, fit};
use crate::error::Error;
use crate::llm::{Completion, Finish, LlmError, PoolError, Progress, Request, UNSEEN, estimate_input, without_images};
use crate::store::skills::SkillVersion;
use crate::store::{
    Conversation, NewMessage, Role, Run, RunKind, RunStatus, StepEnd, StepKind, StepStatus, ToolCall, Usage,
};
use crate::tools::defs::TOOL_NAMES;
use crate::tools::path::{Event, without_headings, without_marks};
use crate::tools::redact::RedactStream;
use crate::tools::rescue::{Outside, Rescued, rescue_with_source, without_calls};

pub(super) const CONTINUE: &str = "Continue.";
const CALL_CUT_OFF: &str = "Your previous response was cut off (output token limit reached) while generating tool call \
arguments. Please retry — if the content is very large, split it into smaller parts using multiple sequential tool \
calls.";
/// Also names tool calls, because one that was written as text is not recognised once its end is missing.
pub(crate) const TEXT_CUT_OFF: &str = "Your previous response was cut off (output token limit reached). Continue where it \
stopped. If it was a tool call, make the whole call again and split very large content into smaller parts using \
multiple sequential tool calls.";

/// Whether a hidden message only has the model go on with the answer it has begun.
pub(crate) fn asks_to_go_on(text: &str) -> bool {
    [CONTINUE, CALL_CUT_OFF, TEXT_CUT_OFF].contains(&text)
}

impl Engine {
    pub(super) async fn ask_model(
        &self,
        run: &Run,
        frame: &Frame<'_>,
        conversation: &Conversation,
        cancel: &CancellationToken,
    ) -> Result<Advance, Error> {
        let parts = &self.parts;
        let input = json!({"messages": conversation.messages.len()});
        let step = parts.store.begin_step(run.id, StepKind::Model, StepStatus::Started, "model", None, &input).await?;
        let began = Instant::now();
        let mut draft = Writing { engine: self, run, stream: parts.redactor.stream(), shown: false };
        let answered = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            answered = self.request(frame, conversation, &mut draft) => Some(answered),
        };

        let mut end = StepEnd {
            status: StepStatus::Failed,
            output: CANCELLED.to_owned(),
            backend: None,
            usage: Usage::default(),
            outside: false,
            elapsed: began.elapsed(),
        };
        let (completion, backend) = match answered {
            None => {
                draft.discard();
                parts.store.end_step(step.id, end, Vec::new()).await?;
                return self.standing(run.id).await;
            }
            Some(Err(error)) => {
                draft.discard();
                let sentence = parts.redactor.clean(&error.to_string());
                end.output.clone_from(&sentence);
                end.backend = Some(error.backend).filter(|name| !name.is_empty());
                parts.store.end_step(step.id, end, Vec::new()).await?;
                return self.end(run, RunStatus::Failed, Some(&sentence)).await;
            }
            Some(Ok(answered)) => answered,
        };

        end.status = StepStatus::Done;
        end.backend = Some(backend);
        end.usage = completion.usage;
        let answer = self.saved_form(completion, frame, conversation).await?;
        end.output = answer.text;
        let shown = |m: &NewMessage| m.role == Role::Assistant && !m.content.is_empty();
        // An answer has one assistant message at most, and it comes first.
        let reply = answer.messages.first().filter(|m| shown(m)).map(|m| m.content.clone());
        let saved = parts.store.end_step_with_ids(step.id, end, answer.messages).await;
        let reply = reply.zip(saved.as_ref().ok().and_then(|ids| ids.as_ref()?.first().copied()));
        if answer.rescued || reply.is_none() {
            draft.discard();
        }
        saved?;
        if let Some((markdown, message)) = reply {
            self.send(run, Event::Reply { message, markdown });
        }
        self.standing(run.id).await
    }

    async fn request(
        &self,
        frame: &Frame<'_>,
        conversation: &Conversation,
        draft: &mut Writing<'_>,
    ) -> Result<(Completion, String), PoolError> {
        let model = frame.base.primary();
        let system = self.system(frame, conversation.summary.as_ref());
        let request = self.request_without_messages(frame, &system);
        let fixed = estimate_input(&request);
        let mut budget = model.context_size.saturating_sub(fixed).saturating_sub(model.max_tokens);
        let mut retried = false;
        let mut messages = without_unanswered(&conversation.messages, draft.run.id);
        if model.images {
            self.toolbox().files().show(&mut messages, MOST_IMAGES).await;
        } else {
            without_images(&mut messages, UNSEEN);
        }
        loop {
            let messages = fit(messages.clone(), budget);
            let request = Request { messages: &messages, ..request };
            match frame.base.call(&request, &mut |progress| draft.take(progress)).await {
                // The estimate was too low, or the server has less room than its settings say.
                Err(PoolError { error: LlmError::ContextTooLarge, .. }) if !retried => {
                    retried = true;
                    // Half of what was sent, as that may have been far below the budget.
                    budget = budget.min(estimate_input(&request).saturating_sub(fixed)) / 2;
                }
                Err(error) => return Err(error),
                Ok(answered) => {
                    // What is held back at a cut can be the first part of a secret.
                    if answered.0.finish != Finish::Length {
                        draft.show_rest();
                    }
                    return Ok(answered);
                }
            }
        }
    }

    async fn saved_form(
        &self,
        completion: Completion,
        frame: &Frame<'_>,
        conversation: &Conversation,
    ) -> Result<Answer, Error> {
        let redactor = &self.parts.redactor;
        let cut_off = completion.finish == Finish::Length;
        let text = if cut_off {
            // The same text that was shown, so without the first part of a secret at its end.
            redactor.stream().push(&completion.content)
        } else {
            redactor.clean(&completion.content)
        };
        let mut content = text.clone();
        let mut calls = completion.calls;
        let (found, quotes) =
            if calls.is_empty() { self.written_calls(&text, frame, conversation).await? } else { (Vec::new(), false) };
        let rescued = !found.is_empty();
        if rescued {
            content = without_calls(&text, &found, quotes);
            calls = found.into_iter().map(|found| found.call).collect();
        }
        if content.trim().is_empty() {
            content.clear();
        }
        let calls: Vec<ToolCall> = calls
            .into_iter()
            .map(|call| ToolCall {
                id: redactor.clean(&call.id),
                name: redactor.clean(&call.name),
                arguments: redactor.clean(&call.arguments),
            })
            .collect();

        let messages = match (content.is_empty(), calls.is_empty()) {
            (true, true) => vec![hidden(CONTINUE)],
            (true, false) if cut_off => vec![hidden(CALL_CUT_OFF)],
            (false, false) if cut_off => vec![assistant(content, Vec::new()), hidden(CALL_CUT_OFF)],
            (false, true) if cut_off => vec![assistant(content, Vec::new()), hidden(TEXT_CUT_OFF)],
            _ => vec![assistant(content, calls)],
        };
        Ok(Answer { text, messages, rescued })
    }

    /// The calls the model wrote into its text, without those it only quotes from outside content, and whether
    /// there are such quotes.
    async fn written_calls(
        &self,
        text: &str,
        frame: &Frame<'_>,
        conversation: &Conversation,
    ) -> Result<(Vec<Rescued>, bool), Error> {
        let known: Vec<&str> = frame.tools.iter().map(|tool| tool.name.as_str()).collect();
        let others: Vec<&str> = match frame.scope.kind {
            // Its text is its result, so a call that it may not make has to be refused and not passed on.
            RunKind::Worker => TOOL_NAMES.into_iter().filter(|name| !known.contains(name)).collect(),
            RunKind::Chat | RunKind::Notice | RunKind::Nightly => Vec::new(),
        };
        let found = rescue_with_source(text, &known, &others);
        if found.is_empty() {
            return Ok((found, false));
        }
        let Conversation { summary, messages, .. } = conversation;
        // What the model said itself after it had read something from outside is not from there.
        let messages = messages.iter().filter(|m| m.outside && m.role != Role::Assistant).map(|m| m.content.as_str());
        let summary = summary.iter().filter(|s| s.outside).map(|s| s.content.as_str());
        let tasks = frame.lists.tasks.iter().flat_map(|tasks| &tasks.outside).map(String::as_str);
        let memories = frame.lists.memories.iter().flat_map(|memories| &memories.outside).map(String::as_str);
        // One can have been read in an earlier run of the conversation, so not only those of this run.
        let skills: Vec<String> = self.parts.store.versions_from_outside().await?.iter().flat_map(given).collect();
        let skills = skills.iter().map(String::as_str);
        // Those that are cleared are given without a mark, to the worker of a task and by `task` and `recall`.
        let marked = self.parts.store.marked_texts().await?;
        let marked: Vec<String> =
            marked.into_iter().flat_map(|text| [without_headings(&without_marks(&text)), text]).collect();
        let marked = marked.iter().map(String::as_str);
        let texts = summary.chain(messages).chain(memories).chain(tasks).chain(marked).chain(skills);
        let (own, quoted) = Outside::new(texts).split(found);
        let names = |calls: &[Rescued]| calls.iter().map(|c| c.call.name.clone()).collect::<Vec<_>>();
        if !own.is_empty() {
            tracing::info!(names = ?names(&own), "tool calls were taken from the text of a reply");
        }
        if !quoted.is_empty() {
            tracing::debug!(names = ?names(&quoted), "tool calls in a reply were left, because they are quotes");
        }
        Ok((own, !quoted.is_empty()))
    }
}

/// The texts of a version as they were saved, and as a model is given them.
fn given(version: &SkillVersion) -> [String; 4] {
    let given = |text: &str| without_headings(&without_marks(text));
    let SkillVersion { summary, documentation, .. } = version;
    [given(summary), given(documentation), summary.clone(), documentation.clone()]
}

struct Answer {
    /// All the model wrote, with the calls that were taken out of it.
    text: String,
    messages: Vec<NewMessage>,
    rescued: bool,
}

/// The text of an answer as it is shown before it is saved.
struct Writing<'a> {
    engine: &'a Engine,
    run: &'a Run,
    stream: RedactStream,
    shown: bool,
}

impl Writing<'_> {
    fn take(&mut self, progress: Progress<'_>) {
        match progress {
            Progress::Delta(text) => {
                let text = self.stream.push(text);
                self.show(text);
            }
            Progress::Restarted => {
                self.stream = self.engine.parts.redactor.stream();
                self.shown = false;
                self.engine.send(self.run, Event::DraftDropped);
            }
        }
    }

    fn show_rest(&mut self) {
        let rest = std::mem::replace(&mut self.stream, self.engine.parts.redactor.stream()).finish();
        self.show(rest);
    }

    fn show(&mut self, text: String) {
        if !text.is_empty() {
            self.shown = true;
            self.engine.send(self.run, Event::Delta(text));
        }
    }

    fn discard(&mut self) {
        if std::mem::take(&mut self.shown) {
            self.engine.send(self.run, Event::DraftDropped);
        }
    }
}

fn assistant(content: String, tool_calls: Vec<ToolCall>) -> NewMessage {
    NewMessage { role: Role::Assistant, content, tool_calls, call_id: None, hidden: false, outside: false }
}

pub(super) fn hidden(text: &str) -> NewMessage {
    NewMessage {
        role: Role::User,
        content: text.to_owned(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: true,
        outside: false,
    }
}
