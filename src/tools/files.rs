use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::{CANCELLED, MAX_CHARS, ToolOutput, Toolbox, shorten, text_arg};
use crate::sandbox::{Finished, Op, policy};
use crate::store::origins::{Read, file_address};

const MAX_READ: u64 = 8 * 1024 * 1024;
const SHORTENED: &str = "\n[This text is shortened; do not write it back to the file.";
const CUT: &str = "\n[This file is larger than 8 MiB; what comes after that is not shown.]";
const EMPTY: &str = "[This file is empty.]";
pub(super) const TIMEOUT: Duration = Duration::from_secs(30);

impl Toolbox {
    pub(super) async fn read_file(
        &self,
        args: &Map<String, Value>,
        run: i64,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let path = text_arg(args, "path");
        let op = Op::Read { path: in_workspace(path), max_bytes: MAX_READ };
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
        let clean = !done.cut && self.is_clean(path, &done.stdout, cancel).await;
        let mut content = self.redactor.clean(content);
        if done.cut {
            content = self.redactor.without_partial_end(&content).to_owned();
        }
        let mut text = shorten(&content, MAX_CHARS);
        if text != content {
            text.push_str(SHORTENED);
            if self.defs.iter().any(|def| def.name == "execute_shell") {
                // The first line that is missing or incomplete.
                let line = content.chars().take(MAX_CHARS - MAX_CHARS / 3).filter(|c| *c == '\n').count() + 1;
                text.push_str(&format!(
                    " To read the rest, use execute_shell with sed -n '{line},{}p' and the path.",
                    line + 199
                ));
            }
            text.push(']');
        }
        if done.cut {
            text.push_str(CUT);
        }
        if text.is_empty() {
            text.push_str(EMPTY);
        }
        let output = ToolOutput { text, ok: true, outside: !clean, file: None };
        let address = self.redactor.clean(&file_address(path, self.sandbox.workspace()));
        self.noted(output, run, Read::File, &[address], &sha256(&done.stdout)).await
    }

    pub(super) async fn write_file(
        &self,
        args: &Map<String, Value>,
        run_outside: bool,
        cancel: &CancellationToken,
    ) -> ToolOutput {
        let (path, content) = (text_arg(args, "path"), text_arg(args, "content"));
        let resolved = match self.resolved(path, cancel).await {
            Ok(resolved) => resolved,
            Err(Unresolved::Path(reason)) => return ToolOutput::failed(another_path(&reason, "write_file")),
            Err(Unresolved::Slow) => return ToolOutput::failed(too_slow("write_file")),
            Err(Unresolved::Cancelled) => return ToolOutput::failed(CANCELLED),
        };
        // Before writing, because this content could be the same as what the entry stands for.
        if run_outside && let Err(error) = self.store.unmark_clean(&resolved).await {
            return ToolOutput::failed(error.to_string());
        }
        let done =
            match self.sandbox.run(Op::Write { path: in_workspace(path) }, content.as_bytes(), TIMEOUT, cancel).await {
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
        ToolOutput { text: format!("Wrote {} bytes to {path}.", content.len()), ok: true, outside: false, file: None }
    }

    async fn is_clean(&self, path: &str, content: &[u8], cancel: &CancellationToken) -> bool {
        let Ok(resolved) = self.resolved(path, cancel).await else { return false };
        matches!(self.store.clean_hash(&resolved).await, Ok(Some(hash)) if hash == sha256(content))
    }

    /// The path without links, so that every spelling of a file has the same entry in `clean_files`.
    async fn resolved(&self, path: &str, cancel: &CancellationToken) -> Result<String, Unresolved> {
        let path = self.sandbox.workspace().join(in_workspace(path));
        // A network file system can keep this waiting for a long time.
        let work = tokio::task::spawn_blocking(move || {
            let resolved = policy::resolve(&path).map_err(|error| error.to_string())?.into_os_string();
            resolved.into_string().map_err(|_| "The path goes through a name that is not valid text".to_owned())
        });
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Unresolved::Cancelled),
            done = tokio::time::timeout(TIMEOUT, work) => match done {
                Ok(Ok(resolved)) => resolved.map_err(Unresolved::Path),
                Ok(Err(_)) => Err(Unresolved::Path(String::new())),
                Err(_) => Err(Unresolved::Slow),
            },
        }
    }
}

enum Unresolved {
    Path(String),
    Slow,
    Cancelled,
}

/// The content of the file, from what `read_file` has given. Nothing if that is not all of it.
pub(crate) fn read_whole(output: &str) -> Option<&str> {
    match output {
        EMPTY => Some(""),
        output => (!output.contains(SHORTENED) && !output.ends_with(CUT)).then_some(output),
    }
}

/// The shell's home folder is the workspace, so `~/` means the same here.
pub(crate) fn in_workspace(path: &str) -> PathBuf {
    match path.strip_prefix('~') {
        Some("") => PathBuf::new(),
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/').into(),
        _ => path.into(),
    }
}

/// How many of the bytes are left when a character that was cut in two at the end is dropped.
fn whole_characters(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => bytes.len(),
    }
}

pub(super) fn failure(done: &Finished, tool: &str, cancel: &CancellationToken) -> String {
    if done.timed_out {
        return too_slow(tool);
    }
    if cancel.is_cancelled() {
        return CANCELLED.to_owned();
    }
    another_path(&String::from_utf8_lossy(&done.stderr), tool)
}

fn too_slow(tool: &str) -> String {
    format!("The file system did not answer in time; call {tool} again later.")
}

fn another_path(reason: &str, tool: &str) -> String {
    match reason.trim().trim_end_matches('.') {
        "" => format!("The file could not be used; call {tool} again with another path."),
        reason => format!("{reason}; call {tool} again with another path."),
    }
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
}
