pub mod args;
pub mod defs;
mod files;
mod html;
pub mod path;
pub mod redact;
pub mod rescue;
mod shell;
mod web;
pub mod workers;

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::config::{Permission, Settings};
use crate::engine::scope::Scope;
use crate::sandbox::Sandbox;
use crate::store::Store;
use crate::tools::defs::{ToolDef, WORKER_DELEGATION};
use crate::tools::redact::Redactor;
use crate::tools::web::Web;

pub use web::is_public;

const MAX_CHARS: usize = 30_000;
const CANCELLED: &str = "This call was cancelled.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub ok: bool,
    /// The text holds content that did not come from the user or from the agent itself.
    pub outside: bool,
}

pub struct Toolbox {
    store: Store,
    sandbox: Sandbox,
    web: Option<Web>,
    defs: Vec<ToolDef>,
    /// Applied before a text is shortened, because a secret cut in two is no longer recognised.
    redactor: Redactor,
    /// The definition of `worker_delegation` for workers, who have fewer profiles to choose from.
    delegation_of_workers: Option<ToolDef>,
    timezone: String,
    /// The time of a worker that is given none.
    worker_seconds: u32,
}

/// What a tool has to know about the call and the run that makes it.
#[derive(Debug, Clone, Copy)]
pub struct Caller<'a> {
    pub scope: &'a Scope,
    /// The run has seen outside content, which then may be in what it writes.
    pub outside: bool,
    pub run: i64,
    /// The one of the assistant that holds the call.
    pub message: i64,
    /// The id of the call as it is saved.
    pub call: &'a str,
}

impl Toolbox {
    pub fn new(store: Store, sandbox: Sandbox, settings: &Settings, redactor: Redactor) -> Self {
        let web = Web::new(settings, redactor.clone())
            .inspect_err(|error| tracing::error!(%error, "the web tools are off because no connection can be set up"))
            .ok();
        let shell = sandbox
            .shell_available()
            .inspect_err(|reason| tracing::warn!(%reason, "not every tool is available"))
            .is_ok();
        // A tool that always fails would confuse small models.
        let files = sandbox.files_available().is_ok();
        let mut defs = defs::defs();
        defs.retain(|def| {
            let usable = match def.name.as_str() {
                "execute_shell" => shell,
                "read_file" | "write_file" => files,
                "search_web" => web.as_ref().is_some_and(Web::can_search),
                "fetch_url" => web.is_some(),
                _ => true,
            };
            usable && settings.tools.get(&def.name) != Some(&Permission::Deny)
        });
        let delegation_of_workers = workers::name_profiles(&mut defs, settings);
        let (timezone, worker_seconds) = (settings.timezone.clone(), settings.workers.seconds);
        Self { store, sandbox, web, defs, redactor, delegation_of_workers, timezone, worker_seconds }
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
            ("read_file", _) => self.read_file(&args, cancel).await,
            ("write_file", _) => self.write_file(&args, caller.outside, cancel).await,
            ("search_web", Some(web)) => web.search_web(&args, caller.scope.owner, cancel).await,
            ("fetch_url", Some(web)) => web.fetch_url(&args, caller.scope.owner, cancel).await,
            (WORKER_DELEGATION, _) => self.worker_delegation(&args, caller).await,
            _ => ToolOutput::failed(format!("The tool {name} cannot be used; choose another one.")),
        }
    }
}

impl ToolOutput {
    fn done(text: impl Into<String>) -> Self {
        Self { text: text.into(), ok: true, outside: false }
    }

    fn failed(sentence: impl Into<String>) -> Self {
        Self { text: sentence.into(), ok: false, outside: false }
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
