pub mod args;
pub mod defs;
mod files;
mod html;
pub mod path;
pub mod redact;
pub mod rescue;
mod shell;
mod web;

use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use crate::config::{Permission, Settings};
use crate::sandbox::Sandbox;
use crate::store::Store;
use crate::tools::defs::ToolDef;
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
}

impl Toolbox {
    pub fn new(store: Store, sandbox: Sandbox, settings: &Settings, redactor: Redactor) -> Self {
        let web = Web::new(settings, redactor.clone())
            .inspect_err(|error| tracing::error!(%error, "the web tools are off because no connection can be set up"))
            .ok();
        let shell = sandbox
            .shell_available()
            .inspect_err(|reason| tracing::warn!(%reason, "the tool execute_shell is not available"))
            .is_ok();
        let mut defs = defs::defs();
        defs.retain(|def| {
            let usable = match def.name.as_str() {
                "execute_shell" => shell,
                "search_web" => web.as_ref().is_some_and(Web::can_search),
                "fetch_url" => web.is_some(),
                _ => true,
            };
            usable && settings.tools.get(&def.name) != Some(&Permission::Deny)
        });
        Self { store, sandbox, web, defs, redactor }
    }

    pub fn defs(&self) -> &[ToolDef] {
        &self.defs
    }

    /// `run_outside` says whether the run has seen outside content, which then may be in what it writes.
    pub async fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        run_outside: bool,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let Some(def) = self.defs.iter().find(|def| def.name == name) else {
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
            ("write_file", _) => self.write_file(&args, run_outside, cancel).await,
            ("search_web", Some(web)) => web.search_web(&args, cancel).await,
            ("fetch_url", Some(web)) => web.fetch_url(&args, cancel).await,
            _ => ToolOutput::failed(format!("The tool {name} cannot be used; choose another one.")),
        }
    }
}

impl ToolOutput {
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
    let left_out = count - max_chars;
    format!("{}\n[… {left_out} characters left out …]\n{}", &text[..at(max_chars - tail)], &text[at(count - tail)..])
}
