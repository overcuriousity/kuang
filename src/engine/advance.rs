//! One step of a run at a time, decided from what is saved, so that a restart is just another call.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use serde_json::json;
use time::OffsetDateTime;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::config::{ContextSettings, Limits};
use crate::engine::context::fit;
use crate::engine::prompt::Prompts;
use crate::error::Error;
use crate::llm::{Completion, Finish, LlmError, Pool, PoolError, Progress, Request, estimate_input};
use crate::store::{
    Conversation, Message, NewMessage, Role, Run, RunStatus, Step, StepEnd, StepKind, StepStatus, Store, ToolCall,
    Usage,
};
use crate::tools::defs::ToolDef;
use crate::tools::path::{Envelope, Event, Events, Outcome, ToolPath};
use crate::tools::redact::{RedactStream, Redactor};
use crate::tools::rescue::{Outside, Rescued, rescue_with_source, without_calls};

const CONTINUE: &str = "Continue.";
const EMPTY_ANSWERS: usize = 3;
const NOTHING: &str = "The model returned nothing three times. Try again or use another model.";
pub(super) const CANCELLED: &str = "The answer was cancelled.";
const CALL_CUT_OFF: &str = "Your previous response was cut off (output token limit reached) while generating tool call \
arguments. Please retry — if the content is very large, split it into smaller parts using multiple sequential tool \
calls.";
/// Also names tool calls, because one that was written as text is not recognised once its end is missing.
pub(crate) const TEXT_CUT_OFF: &str = "Your previous response was cut off (output token limit reached). Continue where it \
stopped. If it was a tool call, make the whole call again and split very large content into smaller parts using \
multiple sequential tool calls.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// There is more to do. After a cancellation, the caller ends the run instead of asking again.
    Again,
    /// A call needs the owner's decision. Whoever saves it must then ask for the next step.
    Waiting,
    Ended(RunStatus),
}

pub struct EngineParts {
    pub store: Store,
    pub base: Pool,
    /// Empty means the same as `base`.
    pub compaction: Pool,
    pub path: ToolPath,
    pub prompts: Prompts,
    pub limits: Limits,
    pub context: ContextSettings,
    pub events: Events,
    /// The same one that `path` and its tools have, or saved calls no longer match their results.
    pub redactor: Redactor,
    pub timezone: String,
}

pub struct Engine {
    pub(super) parts: EngineParts,
    tools: Vec<ToolDef>,
    /// For threads of anyone but the owner.
    guest_tools: Vec<ToolDef>,
    /// What the model has written so far, by run, for those who come in the middle of an answer.
    drafts: Mutex<HashMap<i64, Draft>>,
}

impl Engine {
    pub fn new(mut parts: EngineParts) -> Self {
        if parts.compaction.is_empty() {
            parts.compaction = parts.base.clone();
        }
        let tools = parts.path.defs(true).cloned().collect();
        let guest_tools = parts.path.defs(false).cloned().collect();
        Self { parts, tools, guest_tools, drafts: Mutex::default() }
    }

    /// Everything that happens in any thread from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<Envelope> {
        self.parts.events.subscribe()
    }

    /// As [`Engine::subscribe`], with the drafts that are under way in the thread, by run. Their pieces are either in
    /// the drafts or still to come as events, never both.
    pub fn follow(&self, thread: i64) -> (broadcast::Receiver<Envelope>, HashMap<i64, String>) {
        let drafts = self.drafts.lock().unwrap_or_else(PoisonError::into_inner);
        let of_thread = drafts.iter().filter(|(_, draft)| draft.thread == thread);
        (self.parts.events.subscribe(), of_thread.map(|(run, draft)| (*run, draft.text.clone())).collect())
    }

    pub(super) fn store(&self) -> &Store {
        &self.parts.store
    }

    /// Every tool that a run can have used.
    pub fn tools(&self) -> &[ToolDef] {
        &self.tools
    }

    /// The tools the model is told about in this conversation.
    fn tools_in(&self, conversation: &Conversation) -> &[ToolDef] {
        if self.parts.path.is_owner(&conversation.user) { &self.tools } else { &self.guest_tools }
    }

    /// False when the step no longer waits for a decision. The caller then has to wake its thread.
    pub async fn decide(&self, step: i64, allow: bool) -> Result<bool, Error> {
        self.parts.path.decide(step, allow).await
    }

    /// The tokens that a request with this conversation takes, by the estimate that `advance` goes by.
    pub fn context_used(&self, conversation: &Conversation) -> u32 {
        let system = self.system(conversation, OffsetDateTime::now_utc());
        estimate_input(&Request {
            messages: &conversation.messages,
            ..self.request_without_messages(conversation, &system)
        })
    }

    pub fn context_size(&self) -> u32 {
        self.parts.base.primary().context_size
    }

    /// The model that is asked first.
    pub fn model(&self) -> &str {
        &self.parts.base.primary().model
    }

    /// Does the next step of the run and saves it. The caller makes sure that no other call for this run is under
    /// way, and ends the run after an error instead of trying again.
    pub async fn advance(&self, run: i64, cancel: &CancellationToken) -> Result<Advance, Error> {
        match self.step(run, cancel).await {
            Err(Error::RunEnded) => self.standing(run).await,
            done => done,
        }
    }

    async fn step(&self, run: i64, cancel: &CancellationToken) -> Result<Advance, Error> {
        let store = &self.parts.store;
        let run = store.run(run).await?;
        if has_ended(run.status) {
            return Ok(Advance::Ended(run.status));
        }
        if cancel.is_cancelled() {
            return Ok(Advance::Again);
        }
        let conversation = store.context(&run).await?;
        let own = || conversation.messages.iter().filter(|message| message.run_id == run.id);
        // Before the limits, because nothing is missing from an answer that uses up the last of one.
        if own().next_back().is_some_and(|m| m.role == Role::Assistant && m.tool_calls.is_empty()) {
            return self.end(&run, RunStatus::Done, None).await;
        }
        if let Some(sentence) = self.limit_reached(&run) {
            return self.end(&run, RunStatus::Failed, Some(&sentence)).await;
        }
        let open = store.open_steps(run.id).await?;
        // It may still be running elsewhere, or `recover` has not decided yet what became of it.
        if open.iter().any(|step| step.status == StepStatus::Started) {
            return Err(Error::Impossible);
        }
        if open.iter().any(is_waiting) {
            return self.wait(&run).await;
        }
        // False also for a run that was already running when the server stopped.
        if store.set_status(run.id, RunStatus::Running).await? && run.status == RunStatus::Queued {
            self.send(&run, Event::Started);
        }

        if let Some(call) = first_open_call(own()) {
            return match self.parts.path.execute(&run, call, cancel).await? {
                Outcome::Done => Ok(Advance::Again),
                Outcome::NeedsApproval => self.wait(&run).await,
                Outcome::Cancelled => self.standing(run.id).await,
            };
        }
        if own().rev().take_while(|message| message.hidden && message.content == CONTINUE).count() >= EMPTY_ANSWERS {
            return self.end(&run, RunStatus::Failed, Some(NOTHING)).await;
        }
        if let Some(part) = self.to_summarise(&run, &conversation).await? {
            return self.shorten(&run, &conversation, part, cancel).await;
        }
        self.ask_model(&run, &conversation, cancel).await
    }

    fn limit_reached(&self, run: &Run) -> Option<String> {
        let limits = &self.parts.limits;
        let used = [
            (u64::from(run.rounds), u64::from(limits.rounds), "round"),
            (run.active_ms / 60_000, u64::from(limits.minutes), "minute"),
            (run.tokens, limits.tokens, "token"),
        ];
        let (_, limit, unit) = used.into_iter().find(|(used, limit, _)| used >= limit)?;
        let plural = if limit == 1 { "" } else { "s" };
        Some(format!("Stopped after {limit} {unit}{plural}. Send \"continue\" to go on."))
    }

    async fn wait(&self, run: &Run) -> Result<Advance, Error> {
        let store = &self.parts.store;
        store.set_status(run.id, RunStatus::Waiting).await?;
        // The owner may have decided before the run was set to wait, and then nobody would wake it again.
        if store.open_steps(run.id).await?.iter().any(is_waiting) {
            return Ok(Advance::Waiting);
        }
        store.set_status(run.id, RunStatus::Running).await?;
        self.standing(run.id).await
    }

    async fn ask_model(
        &self,
        run: &Run,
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
            answered = self.request(run, conversation, &mut draft) => Some(answered),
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
        let answer = self.saved_form(completion, conversation);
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

    fn system(&self, conversation: &Conversation, now: OffsetDateTime) -> String {
        let parts = &self.parts;
        parts.prompts.system(self.tools_in(conversation), now, &parts.timezone, conversation.summary.as_ref())
    }

    fn request_without_messages<'a>(&'a self, conversation: &Conversation, system: &'a str) -> Request<'a> {
        let max_tokens = self.parts.base.primary().max_tokens;
        Request { system, messages: &[], tools: self.tools_in(conversation), max_tokens }
    }

    async fn request(
        &self,
        run: &Run,
        conversation: &Conversation,
        draft: &mut Writing<'_>,
    ) -> Result<(Completion, String), PoolError> {
        let parts = &self.parts;
        let model = parts.base.primary();
        // Not the time of this round: a changed system prompt makes a model server read the whole conversation again.
        let system = self.system(conversation, run.created_at);
        let request = self.request_without_messages(conversation, &system);
        let fixed = estimate_input(&request);
        let mut budget = model.context_size.saturating_sub(fixed).saturating_sub(model.max_tokens);
        let mut retried = false;
        loop {
            let messages = fit(conversation.messages.clone(), budget);
            let request = Request { messages: &messages, ..request };
            match parts.base.call(&request, &mut |progress| draft.take(progress)).await {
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

    fn saved_form(&self, completion: Completion, conversation: &Conversation) -> Answer {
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
            if calls.is_empty() { self.written_calls(&text, conversation) } else { (Vec::new(), false) };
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
        Answer { text, messages, rescued }
    }

    /// The calls the model wrote into its text, without those it only quotes from outside content, and whether
    /// there are such quotes.
    fn written_calls(&self, text: &str, conversation: &Conversation) -> (Vec<Rescued>, bool) {
        let known: Vec<&str> = self.tools_in(conversation).iter().map(|tool| tool.name.as_str()).collect();
        let mut found = rescue_with_source(text, &known);
        let all = found.len();
        if !found.is_empty() {
            let Conversation { summary, messages, .. } = conversation;
            let messages = messages.iter().filter(|m| m.outside).map(|m| m.content.as_str());
            let summary = summary.iter().filter(|s| s.outside).map(|s| s.content.as_str());
            let outside: Vec<&str> = summary.chain(messages).collect();
            let outside = Outside::new(&outside.join("\n"));
            found.retain(|found| !outside.quotes(&found.source));
        }
        let quotes = found.len() < all;
        (found, quotes)
    }

    async fn end(&self, run: &Run, status: RunStatus, error: Option<&str>) -> Result<Advance, Error> {
        self.end_run(run, status, error).await?;
        self.standing(run.id).await
    }

    /// Ends the run and says so, unless someone else has ended it, who then says it.
    pub(super) async fn end_run(&self, run: &Run, status: RunStatus, error: Option<&str>) -> Result<(), Error> {
        if self.parts.store.end_run(run.id, status, error).await? {
            self.send_ended(run, status, error);
        }
        Ok(())
    }

    /// To be called once the run is saved and before its thread is woken.
    pub(crate) fn send_queued(&self, run: &Run) {
        self.send(run, Event::Queued);
    }

    pub(super) fn send_ended(&self, run: &Run, status: RunStatus, error: Option<&str>) {
        self.send(run, Event::Ended { status, error: error.map(str::to_owned) });
    }

    /// Where the run stands now, which someone else may have ended.
    pub(super) async fn standing(&self, run: i64) -> Result<Advance, Error> {
        let status = self.parts.store.run(run).await?.status;
        Ok(if has_ended(status) { Advance::Ended(status) } else { Advance::Again })
    }

    fn send(&self, run: &Run, event: Event) {
        // Held until the event is out, or a follower could miss it or have it twice.
        let mut drafts = self.drafts.lock().unwrap_or_else(PoisonError::into_inner);
        match &event {
            Event::Delta(text) => {
                let draft =
                    drafts.entry(run.id).or_insert_with(|| Draft { thread: run.thread_id, text: String::new() });
                draft.text.push_str(text);
            }
            Event::DraftDropped | Event::Reply { .. } | Event::Ended { .. } => drop(drafts.remove(&run.id)),
            Event::Queued
            | Event::Started
            | Event::ToolStarted { .. }
            | Event::ToolEnded { .. }
            | Event::ApprovalNeeded { .. } => {}
        }
        self.parts.events.send(Envelope { thread: run.thread_id, run: run.id, event });
    }
}

struct Draft {
    thread: i64,
    text: String,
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

fn has_ended(status: RunStatus) -> bool {
    matches!(status, RunStatus::Done | RunStatus::Failed | RunStatus::Cancelled)
}

fn is_waiting(step: &Step) -> bool {
    step.status == StepStatus::Waiting
}

/// Matched in order, because some servers repeat ids between answers.
fn first_open_call<'a>(messages: impl Iterator<Item = &'a Message>) -> Option<&'a ToolCall> {
    let mut open: Vec<&ToolCall> = Vec::new();
    for message in messages {
        open.extend(&message.tool_calls);
        if let Some(at) = message.call_id.as_ref().and_then(|id| open.iter().position(|call| call.id == *id)) {
            open.remove(at);
        }
    }
    open.into_iter().next()
}

fn assistant(content: String, tool_calls: Vec<ToolCall>) -> NewMessage {
    NewMessage { role: Role::Assistant, content, tool_calls, call_id: None, hidden: false, outside: false }
}

fn hidden(text: &str) -> NewMessage {
    NewMessage {
        role: Role::User,
        content: text.to_owned(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: true,
        outside: false,
    }
}
