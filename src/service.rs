//! What every interface calls. It checks who may do what.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use oc_kit::OcError;
use oc_kit::identity::users::User;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::commands::{self, Command, Input};
use crate::config::Settings;
use crate::engine::prompt::Prompts;
use crate::engine::{Compacted, Engine, Runner, TEXT_CUT_OFF, recover, to_the_end};
use crate::error::Error;
use crate::llm::NamedBackend;
use crate::store::{Message, NewMessage, Origin, Role, Run, RunStatus, Step, Store, Thread, Turn, Verdict};
use crate::tools::path::{Envelope, marked};

const ATTACHMENT_CHARS: usize = 200_000;
const NAME_CHARS: usize = 100;
/// How many messages one request for a thread gives.
pub const MESSAGE_PAGE: u32 = 200;
const TURN_PAGE: u32 = 50;
const STILL_STOPPING: &str = "The last answer is still being stopped; send /new again in a moment.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sent {
    /// The run that answers the message.
    Run(i64),
    /// The answer to a command, which is not saved.
    Reply(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendStatus {
    pub name: String,
    pub model: String,
    pub reachable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub version: String,
    pub backends: Vec<BackendStatus>,
    /// Why commands are off, if they are.
    pub shell: Result<(), String>,
    /// Of the thread asked for, in tokens; zero without one.
    pub context_used: u32,
    pub context_size: u32,
    /// In all threads of the user.
    pub open_runs: u32,
}

#[derive(Debug, Clone)]
pub struct RunDetail {
    pub run: Run,
    pub steps: Vec<Step>,
    /// The answer of the run, as far as the model has given it.
    pub reply: Option<Answer>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The last of the messages that the text is made of.
    pub message: i64,
    pub text: String,
    /// The text was cut off, and the next message goes on in the middle of it.
    pub continues: bool,
}

pub struct ServiceParts {
    pub store: Store,
    pub engine: Arc<Engine>,
    pub runner: Runner,
    pub settings: Arc<Settings>,
    pub prompts: Prompts,
    /// Every configured one, whether a role uses it or not.
    pub backends: Vec<Arc<NamedBackend>>,
    pub shell: Result<(), String>,
}

#[derive(Clone)]
pub struct Service {
    parts: Arc<ServiceParts>,
    /// Cancelled once nothing more will happen.
    closing: CancellationToken,
}

impl Service {
    pub fn new(parts: ServiceParts) -> Self {
        Self { parts: Arc::new(parts), closing: CancellationToken::new() }
    }

    pub fn is_owner(&self, user: &User) -> bool {
        self.parts.settings.is_owner(&user.username)
    }

    /// The one used last comes first.
    pub async fn threads(&self, user: &User) -> Result<Vec<Thread>, Error> {
        self.parts.store.threads(user.id).await
    }

    /// Opens the thread of this name or creates it. Without a name the thread is always new.
    pub async fn open_thread(&self, user: &User, name: Option<&str>, origin: Origin) -> Result<Thread, Error> {
        let name = name.map(str::trim);
        if name.is_some_and(|name| name.is_empty() || name.chars().count() > NAME_CHARS) {
            return Err(unprocessable(format!(
                "Give the thread a name of up to {NAME_CHARS} characters, or leave the name out."
            )));
        }
        self.parts.store.thread(user.id, name, origin).await
    }

    pub async fn latest_thread(&self, user: &User, origin: Origin) -> Result<Thread, Error> {
        self.parts.store.latest_thread(user.id, origin).await?.ok_or(Error::Kit(OcError::NotFound))
    }

    pub async fn thread(&self, user: &User, id: i64) -> Result<Thread, Error> {
        self.parts.store.owned_thread(user.id, id).await
    }

    /// At most [`MESSAGE_PAGE`] of the messages after the message `after`, the oldest first.
    pub async fn messages(&self, user: &User, thread: i64, after: i64) -> Result<Vec<Message>, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        self.parts.store.visible_messages(thread, after, MESSAGE_PAGE).await
    }

    /// What happens from now on. The receiver gets the events of every thread, so the caller has to leave out those of
    /// other threads than this one, which alone is checked to be the user's.
    pub async fn events(&self, user: &User, thread: i64) -> Result<broadcast::Receiver<Envelope>, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        Ok(self.parts.engine.subscribe())
    }

    /// The newest turns of a thread before the run `before`, the oldest first, and whether there are any before those.
    pub async fn turns(&self, user: &User, thread: i64, before: i64) -> Result<(Vec<Turn>, bool), Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        let mut turns = self.parts.store.turns_before(thread, before, TURN_PAGE + 1).await?;
        let earlier = turns.len() > TURN_PAGE as usize;
        if earlier {
            turns.remove(0);
        }
        Ok((turns, earlier))
    }

    pub async fn turn(&self, user: &User, run: i64) -> Result<Turn, Error> {
        self.parts.store.owned_run(user.id, run).await?;
        self.parts.store.turn(run).await
    }

    /// The run that the thread is at, unless every one has ended.
    pub async fn open_run(&self, user: &User, thread: i64) -> Result<Option<i64>, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        Ok(self.parts.store.next_run(thread).await?.map(|run| run.id))
    }

    /// As [`Service::events`], with the text that the model has written so far of answers that are not saved yet,
    /// by run.
    pub async fn follow(
        &self,
        user: &User,
        thread: i64,
    ) -> Result<(broadcast::Receiver<Envelope>, HashMap<i64, String>), Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        Ok(self.parts.engine.follow(thread))
    }

    /// How much of the context the thread fills, in percent. Unlike [`Service::status`], it asks no model server.
    pub async fn context_percent(&self, user: &User, thread: i64) -> Result<u64, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        let used = self.parts.engine.context_used(&self.parts.store.thread_context(thread).await?);
        Ok(u64::from(used) * 100 / u64::from(self.parts.engine.context_size().max(1)))
    }

    /// The model that is asked first.
    pub fn model(&self) -> &str {
        self.parts.engine.model()
    }

    /// Resolves when the server stops. A stream that ends then may lack the last events of a run.
    pub fn closed(&self) -> WaitForCancellationFutureOwned {
        self.closing.clone().cancelled_owned()
    }

    pub async fn run(&self, user: &User, run: i64) -> Result<RunDetail, Error> {
        let store = &self.parts.store;
        // The run first: an answer is saved before its run ends, so a run that is done is never without it.
        let run = store.owned_run(user.id, run).await?;
        let steps = store.steps(run.id).await?;
        let reply = answer(store.run_messages(&run).await?);
        Ok(RunDetail { run, steps, reply })
    }

    /// Queues a message, or carries out a command.
    pub async fn send(&self, user: &User, thread: i64, text: &str, attachment: Option<&str>) -> Result<Sent, Error> {
        let parts = &self.parts;
        parts.store.owned_thread(user.id, thread).await?;
        let attachment = attachment.filter(|attachment| !attachment.trim().is_empty());
        match commands::parse(text) {
            Input::Refused(sentence) => return Ok(Sent::Reply(sentence)),
            Input::Command(_) if attachment.is_some() => {
                return Ok(Sent::Reply("A command takes no attachment, so send the two one after the other.".into()));
            }
            Input::Command(command) => return self.command(user, thread, command).await,
            Input::Message => {}
        }
        let mut content = text.trim().to_owned();
        if let Some(attachment) = attachment {
            let chars = attachment.chars().count();
            if chars > ATTACHMENT_CHARS {
                return Err(unprocessable(format!(
                    "The attachment has {chars} characters; send at most {ATTACHMENT_CHARS} at a time."
                )));
            }
            if !content.is_empty() {
                content.push_str("\n\n");
            }
            content.push_str(&marked("attachment", attachment));
        }
        if content.is_empty() {
            return Err(unprocessable("Write a message first.".to_owned()));
        }
        let (parts, first) = (parts.clone(), message(content, false, attachment.is_some()));
        to_the_end(async move {
            let run = parts.store.enqueue(thread, first).await?;
            parts.engine.send_queued(&run);
            parts.runner.wake(thread);
            Ok(Sent::Run(run.id))
        })
        .await
    }

    /// Changes nothing when the run has already ended.
    pub async fn cancel(&self, user: &User, run: i64) -> Result<(), Error> {
        self.parts.store.owned_run(user.id, run).await?;
        self.parts.runner.cancel(run).await
    }

    /// Answers a call that waits for the owner.
    pub async fn decide(&self, user: &User, step: i64, allow: bool) -> Result<(), Error> {
        let parts = &self.parts;
        let run = parts.store.run_of_step(user.id, step).await?;
        if !parts.settings.is_owner(&user.username) {
            return Err(OcError::Forbidden.into());
        }
        let parts = parts.clone();
        to_the_end(async move {
            let decided = parts.engine.decide(step, allow).await?;
            // Also after an earlier decision, in case nobody has woken the thread for that one.
            parts.runner.wake(run.thread_id);
            if decided {
                return Ok(());
            }
            Err(match parts.store.run(run.id).await?.status {
                RunStatus::Done | RunStatus::Failed | RunStatus::Cancelled => Error::RunEnded,
                _ => OcError::Conflict("This call has already been decided.".into()).into(),
            })
        })
        .await
    }

    pub async fn status(&self, user: &User, thread: Option<i64>) -> Result<Status, Error> {
        let parts = &self.parts;
        let context_used = match thread {
            Some(thread) => {
                parts.store.owned_thread(user.id, thread).await?;
                parts.engine.context_used(&parts.store.thread_context(thread).await?)
            }
            None => 0,
        };
        let probes: Vec<(&NamedBackend, JoinHandle<bool>)> = parts
            .backends
            .iter()
            .map(|named| {
                let probed = named.clone();
                (&**named, tokio::spawn(async move { probed.backend.reachable().await }))
            })
            .collect();
        let mut backends = Vec::with_capacity(probes.len());
        for (named, probe) in probes {
            backends.push(BackendStatus {
                name: named.config.name.clone(),
                model: named.config.model.clone(),
                reachable: probe.await.unwrap_or(false),
            });
        }
        Ok(Status {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            backends,
            shell: if parts.settings.is_owner(&user.username) {
                parts.shell.clone()
            } else {
                Err("Commands are for the owner only.".into())
            },
            context_used,
            context_size: parts.engine.context_size(),
            open_runs: parts.store.open_run_count(user.id).await?,
        })
    }

    /// Goes on with what the last stop of the server left. To be called once, before anything else, and only while no
    /// other server uses the same data.
    pub async fn resume(&self) -> Result<(), Error> {
        for thread in recover(&self.parts.store, self.parts.engine.tools()).await? {
            self.parts.runner.wake(thread);
        }
        Ok(())
    }

    /// To be called before the process ends.
    pub async fn shutdown(&self) {
        self.parts.runner.shutdown().await;
        self.closing.cancel();
    }

    async fn command(&self, user: &User, thread: i64, command: Command) -> Result<Sent, Error> {
        let reply = match command {
            Command::New => {
                let service = self.clone();
                return to_the_end(async move { service.start_over(thread).await }).await;
            }
            Command::Compact => {
                let service = self.clone();
                // It takes as long as the model does, and a client may give up before that.
                to_the_end(async move { service.compact(thread).await }).await?
            }
            Command::Status => self.status(user, Some(thread)).await?.to_string(),
            Command::Good => self.rate(thread, Verdict::Met).await?.to_owned(),
            Command::Bad => self.rate(thread, Verdict::NotMet).await?.to_owned(),
            Command::Commands => commands::LIST.to_owned(),
        };
        Ok(Sent::Reply(reply))
    }

    async fn start_over(&self, thread: i64) -> Result<Sent, Error> {
        let parts = &self.parts;
        // The newest first, so that none of those behind a cancelled run starts.
        for run in parts.store.open_runs_in(thread).await?.into_iter().rev() {
            if !parts.runner.stop(run).await? {
                return Err(OcError::Conflict(STILL_STOPPING.into()).into());
            }
        }
        let seed = message(parts.prompts.seed(&parts.settings.language).to_owned(), true, false);
        let Some(run) = parts.store.start_over(thread, seed).await? else {
            return Err(OcError::Conflict("Another message came in just now; send /new again.".into()).into());
        };
        parts.engine.send_queued(&run);
        parts.runner.wake(thread);
        Ok(Sent::Run(run.id))
    }

    async fn compact(&self, thread: i64) -> Result<String, Error> {
        let parts = &self.parts;
        if parts.store.next_run(thread).await?.is_some() {
            return Ok("An answer is still under way; wait for it or stop it, then send /compact again.".into());
        }
        Ok(match parts.engine.compact(thread).await? {
            Compacted::Done { from, to } => format!("Shortened the context from {from} to {to} tokens."),
            Compacted::NothingToCut => {
                "There is nothing to shorten, because the newest messages are always kept; /new starts empty.".into()
            }
            Compacted::Failed(sentence) => sentence,
        })
    }

    async fn rate(&self, thread: i64, verdict: Verdict) -> Result<&'static str, Error> {
        if !self.parts.store.rate_last_run(thread, verdict).await? {
            return Ok("There is no finished answer to rate yet.");
        }
        Ok(if verdict == Verdict::Met {
            "Noted: the last answer was right."
        } else {
            "Noted: the last answer was wrong."
        })
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Version: {}", self.version)?;
        for BackendStatus { name, model, reachable } in &self.backends {
            writeln!(f, "Backend {name}: {model}, {}", if *reachable { "reachable" } else { "not reachable" })?;
        }
        writeln!(f, "Shell: {}", self.shell.as_ref().map_or_else(String::as_str, |()| "available"))?;
        writeln!(f, "Context: {} of {} tokens", self.context_used, self.context_size)?;
        write!(f, "Open runs: {}", self.open_runs)
    }
}

/// What the model has said since it last had a tool result or a message of the user. An answer that was cut off and
/// continued is several messages, with hidden requests to go on between them.
fn answer(messages: Vec<Message>) -> Option<Answer> {
    let start = messages.iter().rposition(|message| match message.role {
        Role::Assistant => !message.tool_calls.is_empty(),
        Role::User => !message.hidden,
        Role::Tool => true,
    });
    let mut answer: Option<Answer> = None;
    let mut continued = false;
    for part in messages.into_iter().skip(start.map_or(0, |at| at + 1)) {
        if part.role == Role::User {
            continued |= part.content == TEXT_CUT_OFF;
            continue;
        }
        let answer = answer.get_or_insert_default();
        if !answer.text.is_empty() && !std::mem::take(&mut continued) {
            answer.text.push_str("\n\n");
        }
        answer.message = part.id;
        answer.text.push_str(&part.content);
    }
    if let Some(answer) = &mut answer {
        answer.continues = continued;
    }
    answer
}

fn message(content: String, hidden: bool, outside: bool) -> NewMessage {
    NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden, outside }
}

fn unprocessable(sentence: String) -> Error {
    OcError::Unprocessable(sentence).into()
}
