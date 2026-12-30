use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use super::files::{TIMEOUT, failure, in_workspace};
use super::{ToolOutput, Toolbox, text_arg};
use crate::files::{MAX_FILE, safe_name, size, too_large};
use crate::sandbox::Op;
use crate::tools::defs::SEND_FILE;

const NOT_KEPT: &str = "The file could not be saved, so the user has not got it. Tell them so.";

impl Toolbox {
    /// The file as it is now, read by the sandbox and kept, so that later changes to it do not matter.
    pub(super) async fn send_file(&self, args: &Map<String, Value>, cancel: &CancellationToken) -> ToolOutput {
        let path = in_workspace(text_arg(args, "path"));
        let last = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        // Before the name is cut, because what is left of a secret then no longer looks like one.
        let name = safe_name(&self.redactor.clean_hidden(&last));
        let done = match self.sandbox.run(Op::Read { path, max_bytes: MAX_FILE }, b"", TIMEOUT, cancel).await {
            Ok(done) => done,
            Err(error) => return ToolOutput::failed(error.to_string()),
        };
        if done.code != Some(0) {
            return ToolOutput::failed(failure(&done, SEND_FILE, cancel));
        }
        if done.cut {
            return ToolOutput::failed(format!("{}; send a smaller one.", too_large(&name)));
        }
        match self.files.save(&name, done.stdout).await {
            Ok(saved) => {
                let text = format!("Sent {} ({}) to the user.", saved.name, size(saved.bytes));
                ToolOutput { file: Some(saved.at(None)), ..ToolOutput::done(text) }
            }
            Err(error) => {
                tracing::error!(?error, "a file could not be kept");
                ToolOutput::failed(NOT_KEPT)
            }
        }
    }
}
