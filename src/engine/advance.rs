//! One step of a run at a time, decided from what is saved, so that a restart is just another call.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use time::OffsetDateTime;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

use crate::checks::{DecisionModel, Judges};
use crate::config::{self, BackendConfig, Checks, ContextSettings, Limits, Workers};
use crate::engine::answer::{CONTINUE, TEXT_CUT_OFF, asks_to_go_on};
use crate::engine::prompt::{MemoryList, Prompts, TaskList, WorkerTexts, is_report};
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::llm::{NamedBackend, Pool, Request, estimate_input};
use crate::memory::search::Search;
use crate::memory::valid::typed;
use crate::store::memories::{Memory, MemoryFilter, MemoryState};
use crate::store::{
    Conversation, Message, Notice, Question, Role, Run, RunKind, RunStatus, Step, StepStatus, Store, Summary,
    TaskFilter, TaskStatus, ToolCall, Worker,
};
use crate::tools::Toolbox;
use crate::tools::defs::{TASK, ToolDef};
use crate::tools::path::{Envelope, Event, Events, Outcome, ToolPath};
use crate::tools::redact::Redactor;

const EMPTY_ANSWERS: usize = 3;
const NOTHING: &str = "The model returned nothing three times. Try again or use another model.";
pub(super) const CANCELLED: &str = "The answer was cancelled.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    /// There is more to do. After a cancellation, the caller ends the run instead of asking again.
    Again,
    /// A call needs the owner's decision, or a worker the report of those it started. Whoever saves that must then ask
    /// for the next step.
    Waiting,
    Ended(RunStatus),
}

pub struct EngineParts {
    pub store: Store,
    pub base: Pool,
    /// Empty means the same as `base`.
    pub compaction: Pool,
    /// Empty means the same as `base`.
    pub translation: Pool,
    /// Who checks answers. Empty means the same as `base`.
    pub judging: Pool,
    pub judges: Judges,
    pub checks: Checks,
    /// Every configured one, for threads that have one of their own.
    pub backends: Vec<Arc<NamedBackend>>,
    pub plain_calls: bool,
    pub path: ToolPath,
    pub prompts: Prompts,
    pub limits: Limits,
    pub workers: Workers,
    pub context: ContextSettings,
    pub memory: config::Memory,
    pub search: Arc<Search>,
    pub events: Events,
    /// The same one that `path` and its tools have, or saved calls no longer match their results.
    pub redactor: Redactor,
    pub timezone: String,
}

pub struct Engine {
    pub(super) parts: EngineParts,
    /// What the model has written so far, by run, for those who come in the middle of an answer.
    drafts: Mutex<HashMap<i64, Draft>>,
    /// The tasks that the last run of each chat thread was told of.
    listed: Mutex<HashMap<i64, Listed>>,
}

struct Listed {
    run: i64,
    /// The last step in which the run has changed a task.
    changed: i64,
    tasks: Option<TaskList>,
}

impl Engine {
    pub fn new(parts: EngineParts) -> Self {
        Self { parts, drafts: Mutex::default(), listed: Mutex::default() }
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
        self.parts.path.tools()
    }

    fn texts(&self) -> WorkerTexts {
        WorkerTexts::new(&self.parts.checks)
    }

    fn frame<'a>(
        &self,
        scope: &'a Scope,
        memories: Option<MemoryList>,
        tasks: Option<TaskList>,
        time: OffsetDateTime,
    ) -> Frame<'a> {
        Frame { scope, base: self.base(scope), tools: self.parts.path.shown(scope), memories, tasks, time }
    }

    /// The backends that answer in a run. One that is no longer configured is left out.
    fn base(&self, scope: &Scope) -> Pool {
        let EngineParts { base, backends, .. } = &self.parts;
        let own = scope.backend.as_ref().and_then(|name| backends.iter().find(|named| named.config.name == *name));
        own.map_or_else(|| base.clone(), |own| base.led_by(own))
    }

    /// The backends of another role, which are those that answer unless it has some of its own.
    pub(super) fn role(&self, role: &Pool, scope: &Scope) -> Pool {
        if role.is_empty() { self.base(scope) } else { role.clone() }
    }

    /// As the next run of a chat thread would have it.
    pub(super) async fn chat_frame<'a>(&self, scope: &'a Scope, thread: i64) -> Result<Frame<'a>, Error> {
        let memories = self.expected_memories(scope, thread).await?;
        Ok(self.frame(scope, memories, self.active_tasks(scope, thread).await?, OffsetDateTime::now_utc()))
    }

    /// They are the owner's, and a worker is told what it needs. One that reads pages is better off without the rest.
    fn lists_memories(&self, scope: &Scope) -> bool {
        self.parts.memory.enabled && scope.owner && scope.kind != RunKind::Worker
    }

    /// The memories that the prompt of the run was given at its start. One that is no longer active is gone at once.
    async fn memories_of(&self, run: &Run, scope: &Scope) -> Result<Option<MemoryList>, Error> {
        if !self.lists_memories(scope) {
            return Ok(None);
        }
        let store = &self.parts.store;
        if !store.has_looked_up(run.id).await? {
            store.look_up(run.id, &self.memories_about(run).await?, &[]).await?;
        }
        Ok(MemoryList::new(&store.shown_memories(run.id).await?))
    }

    /// The numbers of all active memories if there is room for them, otherwise of those that have to do with what the
    /// user wrote last. Places that are left go to the newest that the owner has stated.
    async fn memories_about(&self, run: &Run) -> Result<Vec<i64>, Error> {
        let EngineParts { store, memory, search, .. } = &self.parts;
        if let Some(all) = self.all_memories().await? {
            return Ok(all.iter().map(|memory| memory.id).collect());
        }
        // In a run that a report has begun, this is the message before it.
        let said = store.last_said(run.thread_id, run.id).await?;
        let said = said.as_ref().map(|message| typed(&message.content)).unwrap_or_default();
        let most = memory.shown as usize;
        let mut chosen: Vec<i64> = match search.memories(said, most).await {
            Ok(found) => found.into_iter().map(|found| found.item).collect(),
            Err(error) => {
                tracing::error!(run = run.id, ?error, "the memories for a prompt could not be searched");
                Vec::new()
            }
        };
        for stated in store.newest_stated(memory.shown).await? {
            if chosen.len() < most && !chosen.contains(&stated) {
                chosen.push(stated);
            }
        }
        Ok(chosen)
    }

    /// The oldest first, so that a new one leaves the text before it as it was. Nothing if there are more than a prompt
    /// has room for.
    async fn all_memories(&self) -> Result<Option<Vec<Memory>>, Error> {
        let most = self.parts.memory.shown;
        if most == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut active = self.newest_memories(most.saturating_add(1)).await?;
        active.reverse();
        Ok(Some(active).filter(|active| active.len() <= most as usize))
    }

    async fn newest_memories(&self, limit: u32) -> Result<Vec<Memory>, Error> {
        let filter = MemoryFilter { state: Some(MemoryState::Active), source: None, before: None, limit };
        self.parts.store.memories(&filter).await
    }

    /// For an estimate of what the next request of a chat thread takes. Which ones it will be given depends on what the
    /// user writes, so those of the last run stand in for them, or else the newest.
    async fn expected_memories(&self, scope: &Scope, thread: i64) -> Result<Option<MemoryList>, Error> {
        if !self.lists_memories(scope) {
            return Ok(None);
        }
        if let Some(all) = self.all_memories().await? {
            return Ok(MemoryList::new(&all));
        }
        let store = &self.parts.store;
        let mut expected = match store.last_looked_up(thread).await? {
            Some(run) => store.shown_memories(run).await?,
            None => Vec::new(),
        };
        if expected.is_empty() {
            expected = self.newest_memories(self.parts.memory.shown).await?;
        }
        Ok(MemoryList::new(&expected))
    }

    fn lists_tasks(&self, scope: &Scope) -> bool {
        scope.kind != RunKind::Worker && self.parts.path.may_use(scope, TASK)
    }

    async fn active_tasks(&self, scope: &Scope, thread: i64) -> Result<Option<TaskList>, Error> {
        if !self.lists_tasks(scope) {
            return Ok(None);
        }
        let tasks = self.parts.store.tasks_in(thread, TaskFilter::Only(TaskStatus::Active)).await?;
        Ok(TaskList::new(&tasks, &self.parts.timezone))
    }

    /// The tasks as they were when the run began or last changed one itself. Whatever else happens to them meanwhile
    /// must not change its system prompt.
    async fn tasks_of(&self, run: &Run, scope: &Scope) -> Result<Option<TaskList>, Error> {
        if !self.lists_tasks(scope) {
            return Ok(None);
        }
        let changed = self.parts.store.last_task_step(run.id, TASK).await?;
        {
            let listed = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(known) = listed.get(&run.thread_id).filter(|l| l.run == run.id && l.changed == changed) {
                return Ok(known.tasks.clone());
            }
        }
        let tasks = self.active_tasks(scope, run.thread_id).await?;
        if tasks.as_ref().is_some_and(|tasks| !tasks.outside.is_empty()) {
            self.parts.store.mark_outside(run.id).await?;
        }
        let listed = Listed { run: run.id, changed, tasks: tasks.clone() };
        self.listed.lock().unwrap_or_else(PoisonError::into_inner).insert(run.thread_id, listed);
        Ok(tasks)
    }

    /// Of a chat thread, whichever run of it is next.
    pub(super) async fn chat_scope(&self, thread: i64, conversation: &Conversation) -> Result<Scope, Error> {
        self.scope_of_chats(thread, self.parts.path.is_owner(&conversation.user)).await
    }

    /// False when the step no longer waits for a decision. The caller then has to wake its thread.
    pub async fn decide(&self, step: i64, allow: bool) -> Result<bool, Error> {
        self.parts.path.decide(step, allow).await
    }

    /// The tokens that a request with the conversation of a chat thread takes, by the estimate that `advance` goes by.
    pub async fn context_used(&self, thread: i64, conversation: &Conversation) -> Result<u32, Error> {
        let scope = self.chat_scope(thread, conversation).await?;
        Ok(self.used(&self.chat_frame(&scope, thread).await?, conversation))
    }

    pub(super) fn used(&self, frame: &Frame<'_>, conversation: &Conversation) -> u32 {
        let system = self.system(frame, conversation.summary.as_ref());
        estimate_input(&Request { messages: &conversation.messages, ..self.request_without_messages(frame, &system) })
    }

    pub fn context_size(&self) -> u32 {
        self.parts.base.primary().context_size
    }

    /// The backend that is asked first in a chat thread of the owner or of a guest.
    pub async fn primary_in(&self, thread: i64, owner: bool) -> Result<BackendConfig, Error> {
        let scope = self.scope_of_chats(thread, owner).await?;
        Ok(self.base(&scope).primary().clone())
    }

    pub(crate) fn toolbox(&self) -> &Toolbox {
        self.parts.path.toolbox()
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
        if run.status.has_ended() {
            return Ok(Advance::Ended(run.status));
        }
        if run.status == RunStatus::Held {
            return Err(Error::Impossible);
        }
        if cancel.is_cancelled() {
            return Ok(Advance::Again);
        }
        let scope = self.scope(&run).await?;
        let conversation = store.context(&run).await?;
        let own = || conversation.messages.iter().filter(|message| message.run_id == run.id);
        // Before the limits, because nothing is missing from an answer that uses up the last of one.
        let answer = own().next_back().filter(|m| m.role == Role::Assistant && m.tool_calls.is_empty());
        // One that has nothing to say while its workers are open is not asked again before their report, or it would
        // soon fail and they would be stopped with it.
        let silent = own().next_back().is_some_and(|m| m.hidden && m.content == CONTINUE);
        if (answer.is_some() || silent) && scope.waits_for_workers() && store.open_children(run.id).await? {
            return self.wait_for_workers(&run).await;
        }
        if let Some(answer) = answer {
            return self.finish(&run, &scope, &conversation, answer.id, cancel).await;
        }
        // Without its tools a worker could only make its result up.
        if let Some(profile) = scope.profile.as_deref().filter(|name| !self.parts.path.has_profile(name)) {
            let sentence = format!("There is no profile {profile} any more; add it under app.profiles.");
            return self.end(&run, RunStatus::Failed, Some(&sentence)).await;
        }
        // What its workers have found would be lost if it could not even answer their report.
        let reported =
            own().rev().take_while(|m| m.hidden && !asks_to_go_on(&m.content)).any(|m| is_report(&m.content));
        if let Some(sentence) = self.limit_reached(&run, &scope).filter(|_| !reported) {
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

        if let Some((message, call)) = first_open_call(own()) {
            if let Some((tool, description)) = self.parts.path.described(&scope, call) {
                return self.translate(&run, &scope, message, call, tool, &description, cancel).await;
            }
            return match self.parts.path.execute(&run, &scope, message.id, call, cancel).await? {
                Outcome::Done => Ok(Advance::Again),
                Outcome::NeedsApproval => self.wait(&run).await,
                Outcome::Cancelled => self.standing(run.id).await,
            };
        }
        // No call is open here. A text that was cut off is finished first, or its two parts would no longer be one.
        if !is_cut_off(own())
            && (scope.waits_for_workers() && store.take_reports(run.id, &self.texts()).await?
                || self.extend(&run, &scope).await?)
        {
            return self.standing(run.id).await;
        }
        if own().rev().take_while(|message| message.hidden && message.content == CONTINUE).count() >= EMPTY_ANSWERS {
            return self.end(&run, RunStatus::Failed, Some(NOTHING)).await;
        }
        // Not the time of this round: a changed system prompt makes a model server read the whole conversation again. A
        // worker may have been held for days, so for one it is the time when it was given its message.
        let opening = own().next().filter(|_| scope.kind == RunKind::Worker);
        // The search can ask an embeddings model, and nothing is lost if it is not waited for.
        let memories = tokio::select! {
            biased;
            () = cancel.cancelled() => return Ok(Advance::Again),
            memories = self.memories_of(&run, &scope) => memories?,
        };
        let tasks = self.tasks_of(&run, &scope).await?;
        let frame = self.frame(&scope, memories, tasks, opening.map_or(run.created_at, |message| message.created_at));
        if let Some(part) = self.to_summarise(&run, &frame, &conversation).await? {
            return self.shorten(&run, &scope, &conversation, part, cancel).await;
        }
        if scope.may_have_started_workers() {
            store.hand_over(run.id).await?;
        }
        self.ask_model(&run, &frame, &conversation, cancel).await
    }

    pub(super) fn limit_reached(&self, run: &Run, scope: &Scope) -> Option<String> {
        if let Some(worker) = &scope.worker {
            let extensions = self.most_extensions(worker);
            if extensions_needed(run, worker) > extensions {
                let seconds = u64::from(worker.seconds) * (u64::from(extensions) + 1);
                let included = match extensions {
                    0 => String::new(),
                    1 => ", 1 extension included".to_owned(),
                    count => format!(", {count} extensions included"),
                };
                return Some(format!("Stopped after {seconds} seconds{included}."));
            }
        }
        let limits = &scope.limits;
        let used = [
            (u64::from(run.rounds), u64::from(limits.rounds), "round"),
            (run.active_ms / 60_000, u64::from(limits.minutes), "minute"),
            (run.tokens, limits.tokens, "token"),
        ];
        let (_, limit, unit) = used.into_iter().find(|(used, limit, _)| used >= limit)?;
        let plural = if limit == 1 { "" } else { "s" };
        // Nobody can write to a worker.
        let advice = if scope.worker.is_some() { "" } else { " Send \"continue\" to go on." };
        Some(format!("Stopped after {limit} {unit}{plural}.{advice}"))
    }

    /// Whether a worker can only go on if it is given more time.
    pub(super) fn needs_extension(run: &Run, scope: &Scope) -> bool {
        scope.worker.as_ref().is_some_and(|worker| extensions_needed(run, worker) > worker.extensions)
    }

    /// One that has had more than the settings now allow keeps them.
    fn most_extensions(&self, worker: &Worker) -> u32 {
        self.parts.workers.extensions.max(worker.extensions)
    }

    /// Gives a worker whose time is up more of it, if there is some left. A step that took very long can use up several
    /// extensions, which are then given at once.
    async fn extend(&self, run: &Run, scope: &Scope) -> Result<bool, Error> {
        let Some(worker) = &scope.worker else { return Ok(false) };
        let needed = extensions_needed(run, worker);
        let most = self.most_extensions(worker);
        if needed <= worker.extensions || needed > most {
            return Ok(false);
        }
        let left = most - needed;
        self.parts.store.extend(run.id, needed, self.texts().extended(left)).await
    }

    /// For a worker that has answered while workers it started are still open or their report is still to be taken.
    async fn wait_for_workers(&self, run: &Run) -> Result<Advance, Error> {
        let store = &self.parts.store;
        store.hand_over(run.id).await?;
        store.set_status(run.id, RunStatus::Waiting).await?;
        // The last of them may have ended before the run was set to wait, and then nobody would wake it again. In this
        // order, because their report can become due between the two.
        if store.open_children(run.id).await? && !store.take_reports(run.id, &self.texts()).await? {
            return Ok(Advance::Waiting);
        }
        store.set_status(run.id, RunStatus::Running).await?;
        self.standing(run.id).await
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

    pub(super) fn system(&self, frame: &Frame<'_>, summary: Option<&Summary>) -> String {
        let EngineParts { prompts, timezone, .. } = &self.parts;
        match frame.scope.kind {
            RunKind::Worker => prompts.worker(&frame.tools, frame.time, timezone, summary),
            RunKind::Chat | RunKind::Notice | RunKind::Nightly => {
                let (memories, tasks) = (frame.memories.as_ref(), frame.tasks.as_ref());
                prompts.system(&frame.tools, frame.time, timezone, summary, memories, tasks)
            }
        }
    }

    pub(super) fn request_without_messages<'a>(&self, frame: &'a Frame<'_>, system: &'a str) -> Request<'a> {
        let max_tokens = frame.base.primary().max_tokens;
        Request { system, messages: &[], tools: &frame.tools, max_tokens, schema: None }
    }

    pub(super) async fn end(&self, run: &Run, status: RunStatus, error: Option<&str>) -> Result<Advance, Error> {
        self.end_run(run, status, error).await?;
        self.standing(run.id).await
    }

    /// Ends the run and says so, unless someone else has ended it, who then says it. One whose answer was corrected does
    /// not fail as long as its first answer stands.
    pub(super) async fn end_run(&self, run: &Run, status: RunStatus, error: Option<&str>) -> Result<(), Error> {
        let (status, error) = if status == RunStatus::Failed && self.parts.store.first_answer_stands(run.id).await? {
            tracing::warn!(run = run.id, reason = error, "a correction led to no answer, so the first one stands");
            (RunStatus::Done, None)
        } else {
            (status, error)
        };
        if self.parts.store.end_run(run.id, status, error).await? {
            self.send_ended(run, status, error);
        }
        Ok(())
    }

    /// To be called once the run is saved and before its thread is woken.
    pub(crate) fn send_queued(&self, run: &Run) {
        self.send(run, Event::Queued);
    }

    /// To be called once the notice is saved.
    pub(crate) fn send_notice(&self, Notice { run, message, text }: &Notice) {
        self.send(run, Event::Reply { message: *message, markdown: text.clone() });
        self.send_ended(run, run.status, None);
    }

    /// Says that the workers or tasks of the chat thread have changed.
    pub(crate) fn send_background(&self, thread: i64) {
        self.parts.events.send(Envelope { thread, run: 0, event: Event::Background });
    }

    /// For what has changed about an answer that may be long finished.
    pub(crate) fn send_marked(&self, run: &Run, message: i64, questions: Vec<Question>) {
        self.send(run, Event::Marked { message, questions });
    }

    /// Nothing when none is configured.
    pub(crate) async fn decision_model(&self) -> Result<Option<DecisionModel>, Error> {
        self.parts.judges.decision_model().await
    }

    pub(super) fn send_ended(&self, run: &Run, status: RunStatus, error: Option<&str>) {
        self.send(run, Event::Ended { status, error: error.map(str::to_owned) });
    }

    /// Where the run stands now, which someone else may have ended.
    pub(super) async fn standing(&self, run: i64) -> Result<Advance, Error> {
        let status = self.parts.store.run(run).await?.status;
        Ok(if status.has_ended() { Advance::Ended(status) } else { Advance::Again })
    }

    pub(super) fn send(&self, run: &Run, event: Event) {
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
            | Event::ApprovalNeeded { .. }
            | Event::Checking { .. }
            | Event::Checked { .. }
            | Event::Marked { .. }
            | Event::Background => {}
        }
        self.parts.events.send(Envelope { thread: run.thread_id, run: run.id, event });
    }
}

/// What a request holds besides the conversation.
pub(super) struct Frame<'a> {
    pub(super) scope: &'a Scope,
    pub(super) base: Pool,
    pub(super) tools: Vec<ToolDef>,
    pub(super) memories: Option<MemoryList>,
    pub(super) tasks: Option<TaskList>,
    /// What the model is told the time is.
    time: OffsetDateTime,
}

impl Frame<'_> {
    pub(super) fn rounds(&self) -> u32 {
        self.scope.limits.rounds
    }
}

struct Draft {
    thread: i64,
    text: String,
}

/// How many extensions the time that a worker has spent calls for.
fn extensions_needed(run: &Run, worker: &Worker) -> u32 {
    let period = u64::from(worker.seconds.max(1)) * 1000;
    u32::try_from(run.active_ms / period).unwrap_or(u32::MAX)
}

/// Whether the model is to go on in the middle of a text.
fn is_cut_off<'a>(messages: impl DoubleEndedIterator<Item = &'a Message>) -> bool {
    let last = messages.rev().find(|message| !(message.hidden && message.content == CONTINUE));
    last.is_some_and(|message| message.hidden && message.content == TEXT_CUT_OFF)
}

fn is_waiting(step: &Step) -> bool {
    step.status == StepStatus::Waiting
}

/// With the message that holds it. Matched in order, because some servers repeat ids between answers.
fn first_open_call<'a>(messages: impl Iterator<Item = &'a Message>) -> Option<(&'a Message, &'a ToolCall)> {
    let mut open: Vec<(&Message, &ToolCall)> = Vec::new();
    for message in messages {
        open.extend(message.tool_calls.iter().map(|call| (message, call)));
        if let Some(at) = message.call_id.as_ref().and_then(|id| open.iter().position(|(_, call)| call.id == *id)) {
            open.remove(at);
        }
    }
    open.into_iter().next()
}
