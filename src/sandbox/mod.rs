pub mod child;
mod domain;
pub mod policy;
mod run;
pub mod sound;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::Error;

/// Whether a program is where the sandbox looks for it.
pub(crate) fn is_installed(program: &str) -> bool {
    PATH.split(':').any(|folder| std::path::Path::new(folder).join(program).is_file())
}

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
    /// Puts the same content into a new file in this folder of the workspace, which must be a real one, and prints its
    /// name. Where that is taken by something else, the name gets a number.
    Add {
        folder: String,
        name: String,
    },
    /// Runs a program that needs nothing but its input, which is what `Sandbox::run` gets as `stdin`. It finds that as
    /// [`INPUT`], can write nothing except its output, and reaches neither the workspace nor the network, whatever the
    /// settings allow to commands.
    Filter {
        program: String,
        args: Vec<String>,
        /// What the program puts out beyond this is dropped.
        max_bytes: u64,
    },
}

/// A real file, in which a program can go back.
pub(crate) const INPUT: &str = "/proc/self/fd/0";
/// Where commands and the programs of Kuang are looked for, unless something else is set.
pub(crate) const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The code of a program that is not there, as of a shell.
pub(crate) const NOT_FOUND: u8 = 127;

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
    failure: Option<Failure>,
}

#[derive(Serialize, Deserialize)]
struct Failure {
    sentence: String,
    /// False only if the operation has certainly not begun.
    started: bool,
}

impl Failure {
    fn started(sentence: impl Into<String>) -> Self {
        Self { sentence: sentence.into(), started: true }
    }
}

impl From<String> for Failure {
    fn from(sentence: String) -> Self {
        Self { sentence, started: false }
    }
}

impl From<Failure> for Error {
    fn from(Failure { sentence, started }: Failure) -> Self {
        Self::Sandbox { sentence, started }
    }
}
