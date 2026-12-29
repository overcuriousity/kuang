//! What a start does with the steps that a stopped server left behind, before anything advances a run again.

use std::time::Duration;

use crate::error::Error;
use crate::store::{NewMessage, Role, Step, StepEnd, StepKind, StepStatus, Store, Usage};
use crate::tools::defs::ToolDef;

pub(crate) const INTERRUPTED: &str = "interrupted";
const UNKNOWN: &str =
    "The server stopped during this call. It may or may not have happened. Check before repeating it.";
/// Steps of tools and checks count towards no limit, so without this one that takes the server down would be made for
/// ever. A translation counts, but would use up all the rounds.
const ATTEMPTS: u32 = 3;
const CHECK_GIVEN_UP: &str = "The server stopped three times during this check.";
const GIVEN_UP: &str = "The server stopped three times during this call, so do not repeat it and try another way.";

/// Gives the threads with a run that has not ended, the one with the oldest such run first. Nothing may be advancing
/// a run while this is under way.
pub async fn recover(store: &Store, tools: &[ToolDef]) -> Result<Vec<i64>, Error> {
    let mut threads = Vec::new();
    for (run, thread) in store.open_runs().await? {
        for step in store.open_steps(run).await? {
            if step.status == StepStatus::Started {
                close(store, tools, &step).await?;
            }
        }
        if !threads.contains(&thread) {
            threads.push(thread);
        }
    }
    Ok(threads)
}

async fn close(store: &Store, tools: &[ToolDef], step: &Step) -> Result<(), Error> {
    let call = step.call_id.as_deref().filter(|_| matches!(step.kind, StepKind::Tool | StepKind::Translation));
    let repeatable = |tool: &ToolDef| tool.name == step.name && tool.repeatable;
    let (status, output, answer) = match call {
        None if step.kind == StepKind::Check && is_last_attempt(store, step).await? => {
            (StepStatus::Unknown, CHECK_GIVEN_UP, None)
        }
        None => (StepStatus::Failed, INTERRUPTED, None),
        // Without an answer the call stays open, and so it is made again. This one then only says what it has made.
        Some(call) if store.made_by(step.run_id, None, call).await?.is_some() => {
            (StepStatus::Failed, INTERRUPTED, None)
        }
        Some(call) if step.kind == StepKind::Translation || tools.iter().any(repeatable) => {
            if store.interrupted_attempts(step.run_id, step.kind, call, INTERRUPTED).await? + 1 < ATTEMPTS {
                (StepStatus::Failed, INTERRUPTED, None)
            } else {
                (StepStatus::Failed, GIVEN_UP, Some(call))
            }
        }
        Some(call) => (StepStatus::Unknown, UNKNOWN, Some(call)),
    };
    let messages = answer.map(|call| NewMessage {
        role: Role::Tool,
        content: output.to_owned(),
        tool_calls: Vec::new(),
        call_id: Some(call.to_owned()),
        hidden: false,
        outside: false,
    });
    // What the step cost is lost with the server, so nothing is counted but the round of a model call.
    let end = StepEnd {
        status,
        output: output.to_owned(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: Duration::ZERO,
    };
    if !store.end_step(step.id, end, messages.into_iter().collect()).await? {
        tracing::warn!(step = step.id, run = step.run_id, "a step left by the last start was already closed");
    }
    Ok(())
}

/// Of the check of an answer, which its input names.
async fn is_last_attempt(store: &Store, step: &Step) -> Result<bool, Error> {
    let Some(message) = step.input["message"].as_i64() else { return Ok(false) };
    Ok(store.interrupted_checks(step.run_id, message, INTERRUPTED).await? + 1 >= ATTEMPTS)
}
