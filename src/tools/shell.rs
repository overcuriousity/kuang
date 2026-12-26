use std::time::Duration;

use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use super::{CANCELLED, MAX_CHARS, ToolOutput, Toolbox, number_arg, shorten, text_arg};
use crate::sandbox::Op;

const DEFAULT_SECONDS: u64 = 30;
const MAX_SECONDS: u64 = 300;

impl Toolbox {
    pub(super) async fn execute_shell(&self, args: &Map<String, Value>, cancel: &CancellationToken) -> ToolOutput {
        let seconds = number_arg(args, "timeout", DEFAULT_SECONDS, MAX_SECONDS);
        let op = Op::Shell { command: text_arg(args, "command").to_owned() };
        let done = match self.sandbox.run(op, b"", Duration::from_secs(seconds), cancel).await {
            Ok(done) => done,
            Err(error) => return ToolOutput { outside: true, ..ToolOutput::failed(error.to_string()) },
        };
        let mut output = readable(&done.stdout);
        let errors = readable(&done.stderr);
        if !errors.is_empty() {
            on_new_line(&mut output, "[stderr]\n");
            output.push_str(&errors);
        }
        // Added after shortening, so that the notices are always whole.
        let mut text = shorten(&output, MAX_CHARS);
        if done.cut {
            on_new_line(&mut text, "[The output was too long to keep, so more of its middle is missing.]\n");
        }
        let end = match done.code {
            Some(code) => format!("[exit code {code}]"),
            None if done.timed_out => {
                format!("[stopped after {seconds} seconds; set a longer timeout or run less at once]")
            }
            None if cancel.is_cancelled() => format!("[{CANCELLED}]"),
            None => "[ended by a signal]".to_owned(),
        };
        on_new_line(&mut text, &end);
        ToolOutput { text, ok: done.code == Some(0), outside: true }
    }
}

fn readable(bytes: &[u8]) -> String {
    if bytes.contains(&0) {
        return "[This output is binary and not shown.]\n".to_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn on_new_line(text: &mut String, line: &str) {
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(line);
}
