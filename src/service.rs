//! What every interface calls. It checks who may do what.

pub mod channels;
pub mod dreams;
pub mod learned;
pub mod loops;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use oc_kit::OcError;
use oc_kit::identity::users::User;
use oc_kit::trash::TRASH_RETENTION;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use crate::background::keeper::{Keeper, KeeperParts};
use crate::channels::{Channel, ChannelName, State};
use crate::checks::{Decider, DecisionModel};
use crate::commands::{self, Command, Input, TaskAction};
use crate::config::{Checks, Settings};
use crate::engine::prompt::{Prompts, WorkerTexts};
use crate::engine::{Compacted, Engine, Runner, recover, to_the_end};
use crate::error::Error;
use crate::evolution::night::{self, NightReport, Nights};
use crate::files::Files;
use crate::llm::transcribe::Transcriber;
use crate::llm::{NamedBackend, Pool};
use crate::memory::embed::Embedder;
use crate::memory::librarian::{self, Librarian, LibrarianParts};
use crate::store::counted;
use crate::store::index::IndexStatus;
use crate::store::{
    Answer, Asker, Check, CheckAnswer, CheckCount, CheckFilter, Flag, Found, KeptFile, Known, Message, NOTHING_TO_STOP,
    NewMessage, Origin, Rating, Received, Role, Run, RunStatus, Setting, SettingName, Step, StepStatus, Stopping,
    Store, Task, TaskFilter, TaskStatus, Thread, ThreadSettings, Turn, Verdict, Which, Worker, Workflow, answer,
    final_answer, first_answer_stands,
};
use crate::tools::path::{DECLINED, Envelope, marked};
use crate::tools::redact::Redactor;
use crate::tools::tasks::{self, Act, By};
use crate::tools::workers;

pub(crate) use self::channels::{MOST_STRANGERS, Why};

const ATTACHMENT_CHARS: usize = 200_000;
const NAME_CHARS: usize = 100;
/// How many messages or runs one request for a thread gives.
pub const MESSAGE_PAGE: u32 = 200;
const TURN_PAGE: u32 = 50;
/// How many checks one request gives.
pub const CHECK_PAGE: u32 = 20;
/// Of the workers in a list.
const LAST_ENDED: u32 = 20;
const OWNER_ONLY: &str = "This command is for the owner only.";
const NO_ATTACHMENT: &str = "A command takes no attachment, so send the two one after the other.";
const RESTARTS: &str = "Kuang restarts now and is back in a moment.";
const NO_SYSTEMD: &str = "Kuang does not run under systemd here, so restart it yourself.";
/// Kept as the reason of a task that a person has completed.
const COMPLETED: &str = "The user has completed it.";
const NO_NIGHTS: &str = "Kuang does not clean up here.";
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
    pub checks: Checks,
    /// Of the thread asked for, in tokens; zero without one.
    pub context_used: u32,
    pub context_size: u32,
    /// In all threads of the user.
    pub open_runs: u32,
    /// Nothing for a guest, and when memory and skills are off.
    pub memory: Option<IndexStatus>,
    /// Those that are configured. None for a guest.
    pub messengers: Vec<(ChannelName, State)>,
}

#[derive(Debug, Clone)]
pub struct RunDetail {
    pub run: Run,
    pub steps: Vec<Step>,
    /// Most of its steps were deleted, because it ended so long ago.
    pub is_emptied: bool,
    /// Those of its messages and those that it has sent.
    pub files: Vec<KeptFile>,
    /// Why a worker has its verdict, as in [`Service::worker`].
    pub reason: Option<String>,
    /// The answer of the run, as far as the model has given it. Nothing while it is being corrected.
    pub reply: Option<Answer>,
    /// What checks say of that answer.
    pub flags: Vec<Flag>,
}

#[derive(Debug, Clone)]
pub struct WorkerDetail {
    pub worker: Worker,
    /// The step that waits for the owner. There is one at most.
    pub approval: Option<Step>,
}

pub struct ServiceParts {
    pub store: Store,
    pub files: Files,
    pub engine: Arc<Engine>,
    pub runner: Runner,
    pub settings: Arc<Settings>,
    pub prompts: Prompts,
    /// Every configured one, whether a role uses it or not.
    pub backends: Vec<Arc<NamedBackend>>,
    /// Nothing when none is configured.
    pub embedder: Option<Arc<Embedder>>,
    /// Nothing when none is configured.
    pub transcriber: Option<Transcriber>,
    /// Those that the librarian asks: the ones of the role `memory`, or of `base` if that has none.
    pub remembering: Pool,
    /// Asks the same ones.
    pub decider: Arc<Decider>,
    pub redactor: Redactor,
    pub shell: Result<(), String>,
    pub nights: Nights,
    /// Something starts the server again when it ends with a failure.
    pub supervised: bool,
}

#[derive(Clone)]
pub struct Service {
    parts: Arc<ServiceParts>,
    /// Empty until `resume`.
    keeper: Arc<OnceLock<Keeper>>,
    librarian: Arc<OnceLock<Librarian>>,
    /// Cancelled once nothing more will happen.
    closing: CancellationToken,
    /// Cancelled once somebody has asked for a restart.
    restarting: CancellationToken,
    /// Those that are in no list of a messenger and are in the log already.
    strangers: Arc<Mutex<HashSet<(ChannelName, String)>>>,
    /// Those that run. They have the service too, so they are let go of before it ends.
    channels: Arc<Mutex<Vec<Arc<dyn Channel>>>>,
    /// The received messages that something is being done with and that a `/stop` can drop.
    preparing: Arc<Mutex<HashMap<i64, CancellationToken>>>,
}

impl Service {
    pub fn new(parts: ServiceParts) -> Self {
        let (closing, restarting) = (CancellationToken::new(), CancellationToken::new());
        let (keeper, librarian) = (Arc::default(), Arc::default());
        let (strangers, channels, preparing) = (Arc::default(), Arc::default(), Arc::default());
        Self { parts: Arc::new(parts), keeper, librarian, closing, restarting, strangers, channels, preparing }
    }

    pub fn is_owner(&self, user: &User) -> bool {
        self.parts.settings.is_owner(&user.username)
    }

    fn check_owner(&self, user: &User) -> Result<(), Error> {
        if self.is_owner(user) { Ok(()) } else { Err(OcError::Forbidden.into()) }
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

    /// Those with something that the user has not seen.
    pub async fn unread_threads(&self, user: &User) -> Result<Vec<i64>, Error> {
        self.parts.store.unread_threads(user.id).await
    }

    /// The user has seen the thread up to this message.
    pub async fn see(&self, user: &User, thread: i64, message: i64) -> Result<(), Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        self.parts.store.see(thread, message).await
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
        let conversation = self.parts.store.thread_context(thread).await?;
        let (used, size) = self.parts.engine.context_of(thread, &conversation).await?;
        Ok(u64::from(used) * 100 / u64::from(size.max(1)))
    }

    /// The model that is asked first in this thread.
    pub async fn model(&self, user: &User, thread: i64) -> Result<String, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        Ok(self.parts.engine.primary_in(thread, self.is_owner(user)).await?.model)
    }

    /// Those that the user can change.
    pub async fn settings(&self, user: &User, thread: i64) -> Result<Vec<Setting>, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        let own = self.parts.store.settings(thread).await?;
        let names = self.setting_names(user).into_iter();
        Ok(names.map(|name| own.setting(name, &self.parts.settings)).collect())
    }

    /// Changes a setting of the thread, or without a value or with `default` takes it back. It counts from the next
    /// step of a run on.
    pub async fn set(&self, user: &User, thread: i64, name: &str, value: Option<&str>) -> Result<Setting, Error> {
        let ServiceParts { store, settings, .. } = &*self.parts;
        store.owned_thread(user.id, thread).await?;
        let change = self.possible_setting(user, name, value)?;
        let name = change.0;
        self.save_settings(thread, vec![change]).await?;
        Ok(store.settings(thread).await?.setting(name, settings))
    }

    /// As [`Service::set`], for several at once. Nothing is changed when one of them is not possible.
    pub async fn set_all(
        &self,
        user: &User,
        thread: i64,
        changes: &[(String, Option<String>)],
    ) -> Result<Vec<Setting>, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        let changes = changes.iter().map(|(name, value)| self.possible_setting(user, name, value.as_deref()));
        self.save_settings(thread, changes.collect::<Result<_, _>>()?).await?;
        self.settings(user, thread).await
    }

    async fn save_settings(&self, thread: i64, changes: Vec<(SettingName, Option<&str>)>) -> Result<(), Error> {
        let change = |settings: &mut ThreadSettings| {
            for (name, value) in changes {
                settings.put(name, value);
            }
        };
        self.parts.store.change_settings(thread, change).await
    }

    /// The setting and its value, if the user may give it that. No value takes it back.
    fn possible_setting<'a>(
        &self,
        user: &User,
        name: &str,
        value: Option<&'a str>,
    ) -> Result<(SettingName, Option<&'a str>), Error> {
        let value = value.filter(|value| !value.eq_ignore_ascii_case("default"));
        let Some(setting) = SettingName::ALL.into_iter().find(|known| known.as_str() == name.to_lowercase()) else {
            let names: Vec<&str> = self.setting_names(user).into_iter().map(SettingName::as_str).collect();
            return Err(unprocessable(format!("There is no setting {name}; use {}.", one_of(&names))));
        };
        if !setting.for_guests() {
            self.check_owner(user)?;
        }
        let names = self.setting_values(setting);
        let known = |value: &str| match setting {
            SettingName::Backend => names.contains(&value),
            SettingName::Language => names.contains(&value.to_lowercase().as_str()),
            SettingName::Lite | SettingName::InlineRounds | SettingName::PlainCalls => true,
        };
        if value.is_none_or(known) && ThreadSettings::default().put(setting, value) {
            return Ok((setting, value));
        }
        let possible = if setting == SettingName::InlineRounds {
            "a number of rounds such as 5, 0 for no limit, or default".to_owned()
        } else {
            one_of(&[&names[..], &["default"]].concat())
        };
        let name = setting.as_str();
        Err(unprocessable(match value.unwrap_or_default() {
            "" => format!("Give a value for {name}; use {possible}."),
            value => format!("{name} cannot be {value}; use {possible}."),
        }))
    }

    /// All that a setting can be, besides the default. Nothing where any number will do.
    pub fn setting_values(&self, setting: SettingName) -> Vec<&str> {
        let ServiceParts { settings, prompts, .. } = &*self.parts;
        match setting {
            SettingName::Backend => settings.backends.iter().map(|backend| backend.name.as_str()).collect(),
            SettingName::Language => prompts.languages(),
            SettingName::Lite | SettingName::PlainCalls => vec!["on", "off"],
            SettingName::InlineRounds => Vec::new(),
        }
    }

    /// What a setting is where the thread has none of its own.
    pub fn default_setting(&self, setting: SettingName) -> String {
        ThreadSettings::default().setting(setting, &self.parts.settings).value
    }

    fn setting_names(&self, user: &User) -> Vec<SettingName> {
        let owner = self.is_owner(user);
        SettingName::ALL.into_iter().filter(|name| owner || name.for_guests()).collect()
    }

    /// Of this thread, or of all threads of the user.
    pub async fn tasks(&self, user: &User, thread: Option<i64>, filter: TaskFilter) -> Result<Vec<Task>, Error> {
        self.check_owner(user)?;
        let Some(thread) = thread else { return self.parts.store.tasks_of(user.id, filter).await };
        self.parts.store.owned_thread(user.id, thread).await?;
        self.parts.store.tasks_in(thread, filter).await
    }

    /// The arguments are those of the tool `task`, and are checked and refused in the same way.
    pub async fn add_task(&self, user: &User, thread: i64, args: Map<String, Value>) -> Result<Task, Error> {
        self.check_owner(user)?;
        self.parts.store.owned_thread(user.id, thread).await?;
        let task = self.parts.engine.toolbox().add_for_user(thread, args).await?;
        self.parts.engine.send_background(thread);
        self.parts.store.owned_task(user.id, task).await
    }

    /// As [`Service::add_task`], for an update.
    pub async fn change_task(&self, user: &User, task: i64, args: Map<String, Value>) -> Result<Task, Error> {
        let task = self.task(user, task).await?;
        self.parts.engine.toolbox().change_for_user(&task, args).await?;
        self.parts.engine.send_background(task.thread_id);
        self.task(user, task.id).await
    }

    pub async fn task(&self, user: &User, task: i64) -> Result<Task, Error> {
        self.check_owner(user)?;
        self.parts.store.owned_task(user.id, task).await
    }

    /// The task if it is deleted, and can be brought back.
    pub async fn deleted_task(&self, user: &User, task: i64) -> Result<Task, Error> {
        self.check_owner(user)?;
        let task = self.parts.store.owned_or_deleted_task(user.id, task).await?;
        if task.status == TaskStatus::Deleted { Ok(task) } else { Err(OcError::NotFound.into()) }
    }

    /// As [`Service::completed_tasks`], for those that were deleted in the last 30 days.
    pub async fn deleted_tasks(&self, user: &User, skip: u32, most: u32) -> Result<(Vec<Task>, u32), Error> {
        self.check_owner(user)?;
        self.parts.store.deleted_tasks(user.id, OffsetDateTime::now_utc() - TRASH_RETENTION, skip, most).await
    }

    /// Changes nothing when it is not deleted.
    pub async fn restore_task(&self, user: &User, task: i64) -> Result<Task, Error> {
        self.check_owner(user)?;
        let task = self.parts.store.owned_or_deleted_task(user.id, task).await?;
        if self.parts.store.restore_task(task.id).await? {
            self.parts.engine.send_background(task.thread_id);
        }
        self.task(user, task.id).await
    }

    /// The one that ended last first, and how many there are in all.
    pub async fn completed_tasks(&self, user: &User, skip: u32, most: u32) -> Result<(Vec<Task>, u32), Error> {
        self.check_owner(user)?;
        self.parts.store.completed_tasks(user.id, skip, most).await
    }

    /// How many of [`Service::completed_tasks`] stand before this one.
    pub async fn completed_before(&self, user: &User, task: i64) -> Result<u32, Error> {
        self.check_owner(user)?;
        self.parts.store.completed_before(user.id, task).await
    }

    /// The time zone of every schedule.
    pub fn timezone(&self) -> &str {
        &self.parts.settings.timezone
    }

    /// The open workers that tasks of the user have started, each after its task.
    pub async fn open_workers_of_tasks(&self, user: &User) -> Result<Vec<(i64, i64)>, Error> {
        self.check_owner(user)?;
        self.parts.store.open_workers_of_tasks(user.id).await
    }

    /// Says what was done, which may be nothing when the task was in that state already.
    pub async fn task_action(&self, user: &User, task: i64, action: TaskAction) -> Result<String, Error> {
        let task = self.task(user, task).await?;
        let engine = &self.parts.engine;
        let act = match action {
            TaskAction::Pause => Act::Pause,
            TaskAction::Resume => Act::Resume,
            TaskAction::Complete => Act::Complete(COMPLETED.to_owned()),
            TaskAction::Delete => Act::Delete,
        };
        let done = engine.toolbox().apply(&task, act, By::Owner, None, None, OffsetDateTime::now_utc()).await?;
        engine.send_background(task.thread_id);
        Ok(done.text)
    }

    /// Those of the conversation and those of its tasks, without the ones that workers have started.
    pub async fn workers(&self, user: &User, thread: i64) -> Result<Vec<Known>, Error> {
        self.check_owner(user)?;
        self.parts.store.owned_thread(user.id, thread).await?;
        self.parts.store.known_workers(Asker::Chat(thread)).await
    }

    /// Asks for their end, which comes a moment later, and says so.
    pub async fn cancel_worker(&self, user: &User, thread: i64, which: Which) -> Result<String, Error> {
        let known = self.workers(user, thread).await?;
        Ok(self.parts.engine.toolbox().cancel(which, thread, &known).await?.text)
    }

    /// Those of every level that are under way and the last that have ended, each with the call that waits for the
    /// owner.
    pub async fn recent_workers(&self, user: &User, thread: i64) -> Result<Vec<WorkerDetail>, Error> {
        self.check_owner(user)?;
        self.parts.store.owned_thread(user.id, thread).await?;
        self.with_approvals(self.parts.store.recent_workers(thread, LAST_ENDED).await?).await
    }

    /// As [`Service::recent_workers`], without those that have ended.
    pub async fn open_workers(&self, user: &User, thread: i64) -> Result<Vec<WorkerDetail>, Error> {
        self.check_owner(user)?;
        self.parts.store.owned_thread(user.id, thread).await?;
        self.with_approvals(self.parts.store.recent_workers(thread, 0).await?).await
    }

    /// Nothing when the run is not one of a worker. The reason for its verdict is left out as [`Service::tells`] says.
    pub async fn worker(&self, user: &User, run: i64) -> Result<Option<Worker>, Error> {
        self.parts.store.owned_run(user.id, run).await?;
        Ok(self.parts.store.worker(run).await?.map(|worker| self.told(worker)))
    }

    /// Whether a verdict on the result of a worker, and the reason for it, say anything to the owner.
    pub fn tells(&self, status: RunStatus, verdict: Verdict) -> bool {
        status == RunStatus::Done && (verdict != Verdict::Unknown || self.parts.settings.checks.workers)
    }

    fn told(&self, worker: Worker) -> Worker {
        let tells = self.tells(worker.run.status, worker.run.verdict);
        Worker { reason: worker.reason.filter(|_| tells), ..worker }
    }

    /// What a worker that has ended has answered, or written last.
    pub async fn worker_text(&self, user: &User, run: i64) -> Result<Option<String>, Error> {
        self.parts.store.owned_run(user.id, run).await?;
        self.parts.store.worker_text(run).await
    }

    /// The run of a step.
    pub async fn run_of_step(&self, user: &User, step: i64) -> Result<Run, Error> {
        self.parts.store.run_of_step(user.id, step).await
    }

    pub async fn workflow(&self, user: &User, id: i64) -> Result<(Workflow, Vec<WorkerDetail>), Error> {
        self.check_owner(user)?;
        let mut workflow = self.parts.store.owned_workflow(user.id, id).await?;
        let workers = self.with_approvals(std::mem::take(&mut workflow.workers)).await?;
        Ok((workflow, workers))
    }

    async fn with_approvals(&self, workers: Vec<Worker>) -> Result<Vec<WorkerDetail>, Error> {
        let mut details = Vec::with_capacity(workers.len());
        for worker in workers {
            let mut steps = match worker.run.status {
                RunStatus::Running | RunStatus::Waiting => self.parts.store.open_steps(worker.run.id).await?,
                _ => Vec::new(),
            };
            steps.retain(|step| step.status == StepStatus::Waiting);
            details.push(WorkerDetail { worker: self.told(worker), approval: steps.pop() });
        }
        Ok(details)
    }

    /// As [`Service::cancel_worker`], for a worker of any level.
    pub async fn cancel_worker_run(&self, user: &User, run: i64) -> Result<(), Error> {
        self.check_owner(user)?;
        let store = &self.parts.store;
        let worker = store.worker(run).await?.ok_or(Error::Kit(OcError::NotFound))?;
        store.owned_thread(user.id, worker.thread).await?;
        if store.cancel_workers(worker.thread, Which::One(run)).await?.is_empty() {
            Err(Error::RunEnded)
        } else {
            Ok(())
        }
    }

    /// Asks for a restart and gives what to tell the user. Requests that are under way are still answered.
    pub fn restart(&self, user: &User) -> Result<String, Error> {
        let reply = self.may_restart(user, "")?;
        self.restarting.cancel();
        Ok(reply)
    }

    /// What to say when the restart is asked for. `rest` is what follows the command.
    fn may_restart(&self, user: &User, rest: &str) -> Result<String, Error> {
        self.check_owner(user)?;
        if !rest.is_empty() {
            return Err(unprocessable(commands::alone("restart")));
        }
        if !self.parts.supervised {
            return Err(unprocessable(NO_SYSTEMD.to_owned()));
        }
        Ok(RESTARTS.to_owned())
    }

    /// Resolves when somebody has asked for a restart.
    pub fn restarting(&self) -> WaitForCancellationFutureOwned {
        self.restarting.clone().cancelled_owned()
    }

    /// Resolves when the server stops. A stream that ends then may lack the last events of a run.
    pub fn closed(&self) -> WaitForCancellationFutureOwned {
        self.closing.clone().cancelled_owned()
    }

    /// At most [`MESSAGE_PAGE`] of the runs after the run `after`, the oldest first. Without it, those that have not
    /// ended and the newest.
    pub async fn runs(&self, user: &User, thread: i64, after: Option<i64>) -> Result<Vec<Run>, Error> {
        self.parts.store.owned_thread(user.id, thread).await?;
        match after {
            Some(after) => self.parts.store.runs_after(thread, after, MESSAGE_PAGE).await,
            None => self.parts.store.latest_runs(thread).await,
        }
    }

    pub async fn run(&self, user: &User, run: i64) -> Result<RunDetail, Error> {
        let store = &self.parts.store;
        // The run first: an answer is saved before its run ends, so a run that is done is never without it.
        let run = store.owned_run(user.id, run).await?;
        let steps = store.steps(run.id).await?;
        let files = store.files_of_run(&run).await?;
        let messages = store.run_messages(&run).await?;
        // Whoever follows a run relies on there being none while a second answer is written.
        let reply =
            if run.status.has_ended() { final_answer(messages, first_answer_stands(&steps)) } else { answer(messages) };
        let reason = store.worker(run.id).await?.and_then(|worker| self.told(worker).reason);
        let mut flags = store.flagged(&[run.id]).await?;
        flags.retain(|flag| reply.as_ref().is_some_and(|reply| reply.message == flag.message));
        let is_emptied = self.parts.store.is_emptied(run.id).await?;
        Ok(RunDetail { run, steps, is_emptied, files, reason, reply, flags })
    }

    /// A file in a thread of the user, without its content.
    pub async fn file(&self, user: &User, id: i64) -> Result<KeptFile, Error> {
        self.parts.store.file(user.id, id).await
    }

    pub async fn content(&self, file: &KeptFile) -> Result<Vec<u8>, Error> {
        self.parts.files.read(&file.sha256).await
    }

    /// At most [`CHECK_PAGE`] of the checks of the owner's own runs that are older than the check `before`, the newest
    /// first, and whether there are older ones.
    pub async fn checks(
        &self,
        user: &User,
        filter: &CheckFilter,
        before: Option<i64>,
    ) -> Result<(Vec<Check>, bool), Error> {
        self.check_owner(user)?;
        let mut checks = self.parts.store.checks(user.id, filter, before, CHECK_PAGE + 1).await?;
        let older = checks.len() > CHECK_PAGE as usize;
        checks.truncate(CHECK_PAGE as usize);
        Ok((checks, older))
    }

    pub async fn check(&self, user: &User, id: i64) -> Result<Check, Error> {
        self.check_owner(user)?;
        self.parts.store.check(user.id, id).await?.ok_or(Error::Kit(OcError::NotFound))
    }

    pub async fn check_counts(&self, user: &User) -> Result<Vec<CheckCount>, Error> {
        self.check_owner(user)?;
        self.parts.store.check_counts(user.id).await
    }

    /// Those of a run, which a guest has too, and the step that has led to a correction.
    pub async fn checks_in(&self, user: &User, run: i64) -> Result<(Vec<Found>, Option<i64>), Error> {
        self.parts.store.owned_run(user.id, run).await?;
        Ok((self.parts.store.checks_in(run).await?, self.parts.store.correcting_step(run).await?))
    }

    /// Nothing when none is configured.
    pub async fn decision_model(&self, user: &User) -> Result<Option<DecisionModel>, Error> {
        self.check_owner(user)?;
        self.parts.engine.decision_model().await
    }

    /// Says what the right answer to a check is, or takes that back, and tells the chat.
    pub async fn mark_check(&self, user: &User, id: i64, mark: Option<CheckAnswer>) -> Result<Check, Error> {
        let check = self.check(user, id).await?;
        let (parts, user) = (self.parts.clone(), user.id);
        to_the_end(async move {
            let ServiceParts { store, engine, .. } = &*parts;
            store.mark_check(user, id, mark).await?;
            let run = store.run(check.run_id).await?;
            match store.worker(run.id).await? {
                Some(worker) => engine.send_background(worker.thread),
                None => {
                    let flags = store.flagged(&[run.id]).await?;
                    let left = flags.iter().filter(|flag| flag.message == check.message_id);
                    engine.send_marked(&run, check.message_id, left.map(|flag| flag.question).collect());
                }
            }
            store.check(user, id).await?.ok_or(Error::Kit(OcError::NotFound))
        })
        .await
    }

    /// Queues a message, or carries out a command.
    pub async fn send(&self, user: &User, thread: i64, text: &str, attachment: Option<&str>) -> Result<Sent, Error> {
        let parts = &self.parts;
        parts.store.owned_thread(user.id, thread).await?;
        let attachment = attachment.filter(|attachment| !attachment.trim().is_empty());
        match commands::parse(text) {
            Input::Refused(sentence) => return Ok(Sent::Reply(sentence)),
            Input::Command(_) if attachment.is_some() => {
                return Ok(Sent::Reply(NO_ATTACHMENT.to_owned()));
            }
            Input::Command(command) => {
                return refusal_as_reply(self.command(user, thread, command, None).await);
            }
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
        self.queue(thread, content, attachment.is_some()).await.map(Sent::Run)
    }

    /// Queues a message as it is, also one that looks like a command, and gives its run.
    pub(crate) async fn queue(&self, thread: i64, content: String, outside: bool) -> Result<i64, Error> {
        let (parts, first) = (self.parts.clone(), message(content, false, outside));
        to_the_end(async move {
            let run = parts.store.enqueue(thread, first).await?;
            parts.engine.send_queued(&run);
            parts.runner.wake(thread);
            Ok(run.id)
        })
        .await
    }

    /// Changes nothing when the run has already ended. A worker ends a moment later, with those it has started.
    pub async fn cancel(&self, user: &User, run: i64) -> Result<(), Error> {
        if self.worker(user, run).await?.is_none() {
            return self.parts.runner.cancel(run).await;
        }
        match self.cancel_worker_run(user, run).await {
            Err(Error::RunEnded) => Ok(()),
            asked => asked,
        }
    }

    /// Answers a call that waits for the owner.
    pub async fn decide(&self, user: &User, step: i64, allow: bool) -> Result<(), Error> {
        let parts = &self.parts;
        let run = parts.store.run_of_step(user.id, step).await?;
        self.check_owner(user)?;
        let parts = parts.clone();
        to_the_end(async move {
            let decided = parts.engine.decide(step, allow).await?;
            // Also after an earlier decision, in case nobody has woken the thread for that one.
            parts.runner.wake(run.thread_id);
            if decided {
                return Ok(());
            }
            if parts.store.run(run.id).await?.status.has_ended() {
                return Err(Error::RunEnded);
            }
            Err(OcError::Conflict("This call has already been decided.".into()).into())
        })
        .await
    }

    pub async fn status(&self, user: &User, thread: Option<i64>) -> Result<Status, Error> {
        let parts = &self.parts;
        let (context_used, context_size) = match thread {
            Some(thread) => {
                parts.store.owned_thread(user.id, thread).await?;
                parts.engine.context_of(thread, &parts.store.thread_context(thread).await?).await?
            }
            None => (0, parts.engine.context_size()),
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
            shell: if self.is_owner(user) {
                parts.shell.clone()
            } else {
                Err("Commands are for the owner only.".into())
            },
            checks: parts.settings.checks.clone(),
            context_used,
            context_size,
            open_runs: parts.store.open_run_count(user.id).await?,
            memory: if self.is_owner(user) { self.index_status().await? } else { None },
            messengers: if self.is_owner(user) { self.running(user)? } else { Vec::new() },
        })
    }

    /// Goes on with what the last stop of the server left. To be called once, before anything else, and only while no
    /// other server uses the same data.
    pub async fn resume(&self) -> Result<(), Error> {
        let ServiceParts { store, engine, runner, settings, .. } = &*self.parts;
        store.look_back(settings.looks_back()).await?;
        store.evolve(settings.evolution.enabled).await?;
        store.measure_judges(settings.measures_judges()).await?;
        if settings.dreams() {
            store.add_first_recipes(OffsetDateTime::now_utc()).await?;
        }
        let open_threads = recover(store, engine.tools()).await?;
        self.librarian.get_or_init(|| {
            let channels = self.channels.clone();
            let is_behind = move |now| {
                let channels = channels.lock().unwrap_or_else(PoisonError::into_inner);
                channels.iter().any(|channel| channel.state().is_behind(now))
            };
            let jobs = librarian::jobs(&self.parts, Arc::new(is_behind));
            Librarian::start(LibrarianParts { store: store.clone(), jobs })
        });
        let (store, engine, runner) = (store.clone(), engine.clone(), runner.clone());
        let settings = settings.clone();
        self.keeper.get_or_init(|| Keeper::start(KeeperParts { store, engine, settings, runner, open_threads }));
        Ok(())
    }

    /// As [`Self::night_for`], without a key.
    pub async fn night(&self, user: &User) -> Result<NightReport, Error> {
        self.night_for(user, None).await
    }

    /// Has all done at once that is otherwise done in the night, and waits until nothing of it is due any more, but no
    /// longer than 2 hours. Who calls it while one goes on waits for the same night. It goes on without the caller, and
    /// gives way to runs as every night does.
    ///
    /// `key` is made up by the caller, who can ask with it again if the answer was lost.
    pub async fn night_for(&self, user: &User, key: Option<String>) -> Result<NightReport, Error> {
        self.check_owner(user)?;
        let ServiceParts { store, settings, nights, .. } = &*self.parts;
        if !settings.evolution.housekeeping || self.librarian.get().is_none() {
            return Err(OcError::Conflict(NO_NIGHTS.into()).into());
        }
        tokio::select! {
            report = nights.done(night::LONGEST, key, || store.nudge_librarian()) => Ok(report),
            () = self.closing.cancelled() => Ok(nights.so_far()),
        }
    }

    /// To be called before the process ends.
    pub async fn shutdown(&self) {
        // First, so that it starts nothing new.
        if let Some(keeper) = self.keeper.get() {
            keeper.shutdown().await;
        }
        if let Some(librarian) = self.librarian.get() {
            librarian.shutdown().await;
        }
        self.parts.runner.shutdown().await;
        self.closing.cancel();
    }

    /// `received` is the message with the command, if it has come from a messenger.
    async fn command(
        &self,
        user: &User,
        thread: i64,
        command: Command,
        received: Option<&Received>,
    ) -> Result<Sent, Error> {
        let reply = match command {
            Command::New => {
                let service = self.clone();
                return to_the_end(async move { service.start_over(thread, None).await }).await;
            }
            Command::Stop => self.stop_command(thread, received).await?,
            Command::Allow(rest) => self.decide_command(user, &rest, true, received.is_some()).await?,
            Command::Deny(rest) => self.decide_command(user, &rest, false, received.is_some()).await?,
            // Dropped with the message if a `/stop` comes.
            Command::Compact if received.is_some() => self.compact(thread).await?,
            Command::Compact => {
                let service = self.clone();
                // It takes as long as the model does, and a client may give up before that.
                to_the_end(async move { service.compact(thread).await }).await?
            }
            Command::Status => self.status(user, Some(thread)).await?.to_string(),
            Command::Good => self.rate(thread, Verdict::Met).await?.to_owned(),
            Command::Bad => self.rate(thread, Verdict::NotMet).await?.to_owned(),
            Command::Tasks(rest) => self.tasks_command(user, thread, &rest).await?,
            Command::Workers(rest) => {
                self.check_owner(user)?;
                match commands::workers_to_cancel(&rest).map_err(unprocessable)? {
                    Some(which) => self.cancel_worker(user, thread, which).await?,
                    None => {
                        let texts = WorkerTexts::new(&self.parts.settings.checks);
                        workers::status(&self.workers(user, thread).await?, OffsetDateTime::now_utc(), &texts).text
                    }
                }
            }
            Command::Set(rest) => self.set_command(user, thread, &rest).await?,
            Command::Memory(rest) => {
                self.check_owner(user)?;
                if !rest.is_empty() {
                    return Err(unprocessable(commands::alone("memory")));
                }
                self.memory_command().await?
            }
            Command::Loops(rest) => {
                self.check_owner(user)?;
                if !rest.is_empty() {
                    return Err(unprocessable(commands::alone("loops")));
                }
                self.loops_command(user).await?
            }
            Command::RebuildIndex(rest) => {
                self.check_owner(user)?;
                if !rest.is_empty() {
                    return Err(unprocessable(commands::alone("rebuild-index")));
                }
                let service = self.clone();
                to_the_end(async move { service.rebuild_index().await }).await?
            }
            Command::Restart(rest) => {
                let reply = self.may_restart(user, &rest)?;
                self.restarting.cancel();
                reply
            }
            Command::Commands => commands::list(self.is_owner(user)),
        };
        Ok(Sent::Reply(reply))
    }

    async fn stop_command(&self, thread: i64, received: Option<&Received>) -> Result<String, Error> {
        let ServiceParts { store, runner, .. } = &*self.parts;
        let run = match received {
            Some(received) => match store.to_stop_for(received, thread).await? {
                Stopping::Run(run) => run,
                Stopping::Told { reply, dropped } => {
                    if let Some(dropped) = dropped {
                        self.give_up(dropped);
                    }
                    return Ok(reply.to_owned());
                }
            },
            None => match store.next_run(thread).await? {
                Some(run) => run.id,
                None => return Ok(NOTHING_TO_STOP.to_owned()),
            },
        };
        let others = store.open_runs_in(thread).await?.into_iter().filter(|other| *other != run).count();
        runner.cancel(run).await?;
        Ok(match others {
            0 => "Stopped.".to_owned(),
            1 => "Stopped. One more answer is to come.".to_owned(),
            others => format!("Stopped. {others} more answers are to come."),
        })
    }

    /// With `may_repeat`, the same decision once more is answered as the first time, because a messenger's command is
    /// done again after a kill.
    async fn decide_command(&self, user: &User, rest: &str, allow: bool, may_repeat: bool) -> Result<String, Error> {
        self.check_owner(user)?;
        let (name, decided) = if allow { ("allow", "allowed") } else { ("deny", "declined") };
        let call = commands::call(name, rest).map_err(unprocessable)?;
        let mut done = self.decide(user, call, allow).await;
        if may_repeat
            && matches!(done, Err(Error::RunEnded | Error::Kit(OcError::Conflict(_))))
            && self.parts.store.decision(call, DECLINED).await? == Some(allow)
        {
            done = Ok(());
        }
        match done {
            Ok(()) => Ok(format!("Call {call} is {decided}.")),
            Err(Error::Kit(OcError::NotFound)) => Ok(format!("There is no call {call} that waits for you.")),
            Err(error @ (Error::RunEnded | Error::Kit(OcError::Conflict(_)))) => Ok(error.to_string()),
            Err(error) => Err(error),
        }
    }

    async fn tasks_command(&self, user: &User, thread: i64, rest: &str) -> Result<String, Error> {
        self.check_owner(user)?;
        let Some((action, task)) = commands::task_action(rest).map_err(unprocessable)? else {
            let mut tasks = self.tasks(user, Some(thread), TaskFilter::All).await?;
            tasks.retain(|task| matches!(task.status, TaskStatus::Active | TaskStatus::Paused));
            if tasks.is_empty() {
                return Ok("There are no active or paused tasks in this thread.".into());
            }
            let settings = &self.parts.settings;
            return Ok(
                tasks::list(tasks, TaskFilter::All, &settings.timezone, &WorkerTexts::new(&settings.checks)).text
            );
        };
        match self.task_action(user, task, action).await {
            Err(Error::Kit(OcError::NotFound)) => {
                Ok(format!("You have no task {task}; /tasks lists those of this thread."))
            }
            done => done,
        }
    }

    async fn set_command(&self, user: &User, thread: i64, rest: &str) -> Result<String, Error> {
        if rest.is_empty() {
            let settings = self.settings(user, thread).await?;
            return Ok(settings.iter().map(Setting::to_string).collect::<Vec<_>>().join("\n"));
        }
        let (name, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let Setting { name, value, source } = self.set(user, thread, name, Some(value.trim())).await?;
        let effect = if name == SettingName::Language { " /new greets in it." } else { "" };
        Ok(format!("{} is now {value} ({source}).{effect}", name.as_str()))
    }

    /// `received` is the message that asks for it, if it has come from a messenger.
    async fn start_over(&self, thread: i64, received: Option<i64>) -> Result<Sent, Error> {
        let parts = &self.parts;
        // The newest first, so that none of those behind a cancelled run starts.
        for run in parts.store.open_runs_in(thread).await?.into_iter().rev() {
            if !parts.runner.stop(run).await? {
                return Err(OcError::Conflict(STILL_STOPPING.into()).into());
            }
        }
        let language = parts.store.settings(thread).await?.language.unwrap_or_else(|| parts.settings.language.clone());
        let seed = message(parts.prompts.seed(&language).to_owned(), true, false);
        let run = match received {
            Some(received) => parts.store.start_over_for(received, seed).await?,
            None => parts.store.start_over(thread, seed).await?,
        };
        let Some(run) = run else {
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
        Ok(match self.parts.store.rate_last_run(thread, verdict).await? {
            Rating::Nothing => "There is no finished answer to rate yet.",
            Rating::Notice => {
                "The last message was no answer but a notice from the system, so there is nothing to rate."
            }
            Rating::Noted if verdict == Verdict::Met => "Noted: the last answer was right.",
            Rating::Noted => "Noted: the last answer was wrong.",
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
        writeln!(f, "Checks: {}", self.checks.in_words())?;
        writeln!(f, "Context: {} of {} tokens", self.context_used, self.context_size)?;
        write!(f, "Open runs: {}", self.open_runs)?;
        if let Some(memory) = &self.memory {
            write!(f, "\nMemory: {}", memory.in_words())?;
        }
        for (name, state) in &self.messengers {
            write!(f, "\n{}: {}", name.title(), state.in_words())?;
        }
        Ok(())
    }
}

/// What a command refuses is its answer.
fn refusal_as_reply(done: Result<Sent, Error>) -> Result<Sent, Error> {
    match done {
        Err(Error::Kit(OcError::Forbidden)) => Ok(Sent::Reply(OWNER_ONLY.to_owned())),
        Err(Error::Kit(OcError::Unprocessable(sentence)) | Error::TaskState(sentence)) => Ok(Sent::Reply(sentence)),
        done => done,
    }
}

fn message(content: String, hidden: bool, outside: bool) -> NewMessage {
    NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden, outside }
}

/// `a`, `one of a or b`, `one of a, b or c`
fn one_of(names: &[&str]) -> String {
    match names {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [first @ .., last] => format!("one of {} or {last}", first.join(", ")),
    }
}

fn unprocessable(sentence: String) -> Error {
    OcError::Unprocessable(sentence).into()
}
