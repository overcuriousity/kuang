pub mod child;
mod domain;
pub mod policy;
mod run;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub use policy::{Policy, Unavailable, unavailable, unconfinable};
pub(crate) use run::KEEP;
pub use run::{Finished, Sandbox};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Op {
    Shell {
        command: String,
    },
    /// Relative paths start at the workspace.
    Read {
        path: PathBuf,
        max_bytes: u64,
    },
    /// The content is what `Sandbox::run` gets as `stdin`.
    Write {
        path: PathBuf,
    },
}

pub(crate) const LEFT_RUNNING: &str =
    "The command could not be stopped completely, so parts of it may still be running.";

/// Travels as one JSON line, followed by the content to write.
#[derive(Serialize, Deserialize)]
struct Request {
    policy: Policy,
    workspace: PathBuf,
    op: Op,
}

#[derive(Serialize, Deserialize)]
struct Report {
    /// None when a signal ended the operation.
    code: Option<i32>,
    /// Why there is no result.
    failure: Option<String>,
}
