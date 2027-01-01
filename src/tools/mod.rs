pub mod args;
pub mod defs;
pub(crate) mod effect;
mod files;
mod html;
pub mod invented;
pub mod memory;
pub mod path;
pub(crate) mod planted;
pub mod redact;
pub mod rescue;
mod send_file;
mod shell;
pub mod skills;
pub mod tasks;
pub mod translate;
mod web;
pub mod workers;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use oc_kit::OcError;
use regex::Regex;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::checks::Decider;
use crate::config::{Permission, Settings};
use crate::engine::prompt::WorkerTexts;
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::files::Files;
use crate::memory::search::Search;
use crate::sandbox::Sandbox;
use crate::store::origins::Read;
use crate::store::{Made, NewFile, Store};
use crate::tools::defs::{APPEND_MEMORY, RECALL, SEND_FILE, SKILL, TASK, ToolDef, WORKER_DELEGATION};
use crate::tools::redact::Redactor;
use crate::tools::web::{Fetched, Web};

pub(crate) use files::{in_workspace, read_whole, sha256};
pub use web::is_public;

const MAX_CHARS: usize = 30_000;
const CANCELLED: &str = "This call was cancelled.";

const TAKEN_BACK: &str = "The user has taken back what was learned from a page or a file that you have read, so nothing of this \
conversation is saved. Go on without saving it.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub ok: bool,
    /// The text holds content that did not come from the user or from the agent itself.
    pub outside: bool,
    /// Its bytes are kept, but only the end of the step gives it to the user.
    pub file: Option<NewFile>,
}

pub struct Toolbox {
    store: Store,
    /// Asks the backends of the role `checks`.
    decider: Arc<Decider>,
    /// How long runs that go on have waited for judges.
    waited: Mutex<HashMap<i64, Duration>>,
    search: Arc<Search>,
    sandbox: Sandbox,
    files: Files,
    web: Option<Web>,
    defs: Vec<ToolDef>,
    /// Applied before a text is shortened, because a secret cut in two is no longer recognised.
    redactor: Redactor,
    /// The definition of `worker_delegation` for workers, who have fewer profiles to choose from.
    delegation_of_workers: Option<ToolDef>,
    timezone: String,
    texts: WorkerTexts,
    /// The time of a worker that is given none.
    worker_seconds: u32,
}

/// What a tool has to know about the call and the run that makes it.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub scope: &'a Scope,
    /// The run has seen outside content, which then may be in what it writes.
    pub outside: bool,
    /// The owner was asked about this very call, and has said yes.
    pub is_approved: bool,
    /// When the call was made or, if the owner was asked, what he was shown. Its times count from here.
    pub said_at: OffsetDateTime,
    pub run: i64,
    /// The one of the assistant that holds the call.
    pub message: i64,
    /// The id of the call as it is saved.
    pub call: &'a str,
    /// That of the model which is asked first in the run.
    pub context_size: u32,
}

impl Toolbox {
    pub(crate) fn files(&self) -> &Files {
        &self.files
    }

    pub(crate) fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }

    /// To be called once the run has ended.
    pub(crate) fn forget(&self, run: i64) {
        self.waited.lock().unwrap_or_else(PoisonError::into_inner).remove(&run);
    }

    pub fn new(
        store: Store,
        search: Arc<Search>,
        sandbox: Sandbox,
        files: Files,
        settings: &Settings,
        redactor: Redactor,
        decider: Arc<Decider>,
    ) -> Self {
        let web = Web::new(settings, redactor.clone())
            .inspect_err(|error| tracing::error!(%error, "the web tools are off because no connection can be set up"))
            .ok();
        let shell = sandbox
            .shell_available()
            .inspect_err(|reason| tracing::warn!(%reason, "not every tool is available"))
            .is_ok();
        // A tool that always fails would confuse small models.
        let confined = sandbox.files_available().is_ok();
        let mut defs = defs::defs();
        defs.retain(|def| {
            let usable = match def.name.as_str() {
                "execute_shell" => shell,
                "read_file" | "write_file" | SEND_FILE => confined,
                "search_web" => web.as_ref().is_some_and(Web::can_search),
                "fetch_url" => web.is_some(),
                APPEND_MEMORY | RECALL => settings.memory.enabled,
                SKILL => settings.skills.enabled,
                _ => true,
            };
            usable && settings.tools.get(&def.name) != Some(&Permission::Deny)
        });
        let delegation_of_workers = workers::name_profiles(&mut defs, settings);
        // After it, because it can take a tool away.
        tasks::name_profiles(&mut defs, settings);
        let texts = WorkerTexts::new(&settings.checks);
        let (timezone, worker_seconds) = (settings.timezone.clone(), settings.workers.seconds);
        Self {
            store,
            decider,
            waited: Mutex::default(),
            search,
            sandbox,
            files,
            web,
            defs,
            redactor,
            delegation_of_workers,
            timezone,
            texts,
            worker_seconds,
        }
    }

    pub fn defs(&self) -> &[ToolDef] {
        &self.defs
    }

    /// As they are for a run with this many levels of workers above it.
    pub(crate) fn defs_at(&self, depth: u8) -> impl Iterator<Item = &ToolDef> {
        let of_workers = self.delegation_of_workers.as_ref().filter(|_| depth > 0);
        self.defs.iter().map(move |def| of_workers.filter(|other| other.name == def.name).unwrap_or(def))
    }

    pub async fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        caller: Caller<'_>,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let Some(def) = self.defs_at(caller.scope.depth).find(|def| def.name == name) else {
            let names: Vec<&str> = self.defs.iter().map(|def| def.name.as_str()).collect();
            return ToolOutput::failed(format!("There is no tool named {name}; use one of {}.", names.join(", ")));
        };
        if let Err(sentence) = args::check_args(def, args) {
            return ToolOutput::failed(sentence);
        }
        let args = args::coerce_args(def, args);
        match (name, &self.web) {
            ("execute_shell", _) => self.execute_shell(&args, cancel).await,
            ("read_file", _) => self.read_file(&args, caller.run, cancel).await,
            ("write_file", _) => self.write_file(&args, caller.outside, cancel).await,
            ("search_web", Some(web)) => web.search_web(&args, caller.scope.owner, cancel).await,
            ("fetch_url", Some(web)) => {
                let (output, fetched) = web.fetch_url(&args, caller.scope.owner, cancel).await;
                let Some(Fetched { addresses, sha256 }) = fetched else { return output };
                self.noted(output, caller.run, Read::Page, &addresses, &sha256).await
            }
            (SEND_FILE, _) => self.send_file(&args, cancel).await,
            (WORKER_DELEGATION, _) => self.worker_delegation(&args, caller).await,
            // Each of these can ask a model.
            (TASK, _) => tokio::select! {
                biased;
                () = cancel.cancelled() => ToolOutput::failed(CANCELLED),
                output = self.task(&args, caller) => output,
            },
            (APPEND_MEMORY, _) => tokio::select! {
                biased;
                () = cancel.cancelled() => ToolOutput::failed(CANCELLED),
                output = self.append_memory(&args, caller) => output,
            },
            (SKILL, _) => tokio::select! {
                biased;
                () = cancel.cancelled() => ToolOutput::failed(CANCELLED),
                output = self.skill(&args, caller) => output,
            },
            (RECALL, _) => tokio::select! {
                biased;
                () = cancel.cancelled() => ToolOutput::failed(CANCELLED),
                output = self.recall(&args, caller) => output,
            },
            _ => ToolOutput::failed(format!("The tool {name} cannot be used; choose another one.")),
        }
    }

    pub(crate) fn workspace(&self) -> &std::path::Path {
        self.sandbox.workspace()
    }

    /// What was read, once it is saved where that came from. Otherwise it could not be taken back.
    async fn noted(&self, output: ToolOutput, run: i64, kind: Read, addresses: &[String], sha256: &str) -> ToolOutput {
        match self.store.note_reading(run, kind, addresses, sha256).await {
            Ok(()) => output,
            Err(error) => {
                tracing::error!(run, %error, "where a text came from could not be saved");
                ToolOutput::failed("This could not be read because of an error of Kuang; try again.")
            }
        }
    }

    /// Refuses to learn from what the owner has taken everything back from, unless they have allowed this call.
    async fn check_not_taken_back(&self, caller: Caller<'_>) -> Result<(), Refusal> {
        if caller.outside && !caller.is_approved && self.store.is_taken_back(caller.run).await? {
            return Err(TAKEN_BACK.into());
        }
        Ok(())
    }

    /// The answer to a call that has made this before.
    async fn answer_for(&self, made: Made) -> Result<ToolOutput, Error> {
        match made {
            Made::Worker(worker) => Ok(ToolOutput::done(workers::started(worker))),
            Made::Task(task) => self.added(task).await,
            Made::Memory(memory) => Ok(ToolOutput::done(memory::saved(&memory))),
            Made::Skill(version) => Ok(ToolOutput::done(skills::saved(&version))),
        }
    }

    /// The arguments without secrets, also without those that have characters in them that nobody sees.
    fn cleaned(&self, args: &Map<String, Value>) -> Map<String, Value> {
        let mut args = args.clone();
        for value in args.values_mut() {
            if let Value::String(text) = value {
                *text = self.redactor.clean_hidden(text);
            }
        }
        args
    }

    /// Where the workers and tasks of the caller belong.
    async fn chat_thread(&self, caller: Caller<'_>) -> Result<i64, Error> {
        match &caller.scope.worker {
            Some(worker) => Ok(worker.thread),
            None => Ok(self.store.run(caller.run).await?.thread_id),
        }
    }
}

/// Why a call about workers, tasks, memories or skills did nothing.
pub(crate) enum Refusal {
    Told(Cow<'static, str>),
    /// It could be done if the task were in another state.
    State(String),
    Failed(Error),
}

impl Refusal {
    /// `not_possible` is what the model is told of an error that is not its own.
    fn told(self, run: i64, not_possible: &'static str) -> ToolOutput {
        match self {
            Self::Told(sentence) => ToolOutput::failed(sentence),
            Self::State(sentence) => ToolOutput::failed(sentence),
            Self::Failed(error) => {
                if !matches!(error, Error::RunEnded) {
                    tracing::error!(run, %error, "a call about workers, tasks, memories or skills failed");
                }
                ToolOutput::failed(not_possible)
            }
        }
    }
}

/// For a person who has asked for it.
impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Told(sentence) => OcError::Unprocessable(sentence.into_owned()).into(),
            Refusal::State(sentence) => Self::TaskState(sentence),
            Refusal::Failed(error) => error,
        }
    }
}

impl From<&'static str> for Refusal {
    fn from(sentence: &'static str) -> Self {
        Self::Told(sentence.into())
    }
}

impl From<String> for Refusal {
    fn from(sentence: String) -> Self {
        Self::Told(sentence.into())
    }
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        match error {
            Error::Kit(OcError::Unprocessable(sentence)) => Self::Told(sentence.into()),
            error => Self::Failed(error),
        }
    }
}

/// `a`, `a and b`, `a, b and c`
fn and<T: AsRef<str>>(words: &[T]) -> String {
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    match &words[..] {
        [first @ .., last] if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        words => words.concat(),
    }
}

impl ToolOutput {
    fn done(text: impl Into<String>) -> Self {
        Self { text: text.into(), ok: true, outside: false, file: None }
    }

    fn failed(sentence: impl Into<String>) -> Self {
        Self { text: sentence.into(), ok: false, outside: false, file: None }
    }
}

/// These have passed `check_args`, so a value of another type does not occur.
fn text_arg<'a>(args: &'a Map<String, Value>, name: &str) -> &'a str {
    args.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn number_arg(args: &Map<String, Value>, name: &str, default: u64, max: u64) -> u64 {
    // A negative number is no u64.
    let given = args.get(name).map(|value| value.as_u64().unwrap_or(1));
    given.unwrap_or(default).clamp(1, max)
}

/// The first two thirds and the last third of a text that is too long, with a notice in between.
pub fn shorten(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    let at = |chars: usize| text.char_indices().nth(chars).map_or(text.len(), |(index, _)| index);
    let tail = max_chars / 3;
    let (mut start, mut end) = (at(max_chars - tail), at(count - tail));
    // A notice from an earlier cut goes whole or not at all, and what it counted is still left out.
    for notice in NOTICE.find_iter(text) {
        if notice.start() < end && notice.end() > start {
            (start, end) = (start.min(notice.start()), end.max(notice.end()));
        }
    }
    let left_out = original_length(&text[start..end]);
    format!("{}\n[… {left_out} characters left out …]\n{}", &text[..start], &text[end..])
}

/// In characters, with what an earlier cut has left out in the place of its notice.
pub(crate) fn original_length(text: &str) -> usize {
    NOTICE.captures_iter(text).fold(text.chars().count(), |length, found| {
        let left_out = found.get(1).and_then(|number| number.as_str().parse().ok()).unwrap_or(0_usize);
        length.saturating_sub(found.get_match().as_str().chars().count()).saturating_add(left_out)
    })
}

#[expect(clippy::expect_used, reason = "the pattern is a constant that the tests of `shorten` use")]
static NOTICE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\n\[… ([0-9]+) characters left out …\]\n").expect("a valid pattern"));
