use std::time::Duration;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{CANCELLED, MAX_CHARS, ToolOutput, Toolbox, shorten, text_arg};
use crate::sandbox::{Finished, Op, policy};

const MAX_READ: u64 = 8 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(30);

impl Toolbox {
    pub(super) async fn read_file(&self, args: &Map<String, Value>, cancel: &CancellationToken) -> ToolOutput {
        let path = text_arg(args, "path");
        let op = Op::Read { path: path.into(), max_bytes: MAX_READ };
        let done = match self.sandbox.run(op, b"", TIMEOUT, cancel).await {
            Ok(done) => done,
            Err(error) => return ToolOutput::failed(error.to_string()),
        };
        if done.code != Some(0) {
            return ToolOutput::failed(failure(&done, "read_file", cancel));
        }
        let whole = if done.cut { &done.stdout[..whole_characters(&done.stdout)] } else { &done.stdout };
        let Some(content) = std::str::from_utf8(whole).ok().filter(|text| !text.contains('\0')) else {
            let more = if done.cut { "more than " } else { "" };
            return ToolOutput::failed(format!("This is not a text file ({more}{} bytes).", done.stdout.len()));
        };
        // A file that was not read to its end cannot be compared, so it counts as outside content.
        let clean = !done.cut && self.is_clean(path, &done.stdout).await;
        let mut text = shorten(content, MAX_CHARS);
        if done.cut {
            text.push_str("\n[This file is larger than 8 MiB; what comes after that is not shown.]");
        }
        if text.is_empty() {
            text.push_str("[This file is empty.]");
        }
        ToolOutput { text, ok: true, outside: !clean }
    }

    pub(super) async fn write_file(
        &self,
        args: &Map<String, Value>,
        run_outside: bool,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let (path, content) = (text_arg(args, "path"), text_arg(args, "content"));
        let Some(resolved) = self.resolved(path) else {
            return ToolOutput::failed(format!(
                "The path {path} cannot be used; call write_file again with a path that has no links or \"..\"."
            ));
        };
        // Before writing, because this content could be the same as what the entry stands for.
        if run_outside && let Err(error) = self.store.unmark_clean(&resolved).await {
            return ToolOutput::failed(error.to_string());
        }
        let done = match self.sandbox.run(Op::Write { path: path.into() }, content.as_bytes(), TIMEOUT, cancel).await {
            Ok(done) => done,
            Err(error) => return ToolOutput::failed(error.to_string()),
        };
        if done.code != Some(0) {
            return ToolOutput::failed(failure(&done, "write_file", cancel));
        }
        if !run_outside && let Err(error) = self.store.mark_clean(&resolved, &sha256(content.as_bytes())).await {
            // The file is written all the same; it only counts as outside content from now on.
            tracing::warn!(%error, "a written file could not be recorded as the agent's own");
        }
        ToolOutput { text: format!("Wrote {} bytes to {path}.", content.len()), ok: true, outside: false }
    }

    async fn is_clean(&self, path: &str, content: &[u8]) -> bool {
        let Some(resolved) = self.resolved(path) else { return false };
        matches!(self.store.clean_hash(&resolved).await, Ok(Some(hash)) if hash == sha256(content))
    }

    /// The path without links, so that every spelling of a file has the same entry in `clean_files`.
    fn resolved(&self, path: &str) -> Option<String> {
        policy::resolve(&self.sandbox.workspace().join(path)).ok()?.into_os_string().into_string().ok()
    }
}

/// How many of the bytes are left when a character that was cut in two at the end is dropped.
fn whole_characters(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => bytes.len(),
    }
}

fn failure(done: &Finished, tool: &str, cancel: &CancellationToken) -> String {
    if done.timed_out {
        return format!("The file system did not answer in time; call {tool} again later.");
    }
    if cancel.is_cancelled() {
        return CANCELLED.to_owned();
    }
    let reason = String::from_utf8_lossy(&done.stderr);
    match reason.trim().trim_end_matches('.') {
        "" => format!("The file could not be used; call {tool} again with another path."),
        reason => format!("{reason}; call {tool} again with another path."),
    }
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}
