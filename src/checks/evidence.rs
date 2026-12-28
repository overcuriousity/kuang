//! What a judge sees of a run: one text in parts, each under a line that no text in it can imitate.

use std::sync::LazyLock;

use regex::Regex;

use crate::checks::questions::{Call, Facts};
use crate::engine::context::shortened_content;
use crate::engine::prompt::{is_report, quoted};
use crate::store::{Conversation, Known, Role, Run, StepStatus, Task, TaskStatus, Worker};
use crate::tools::path::{flat, heading, line, marked, without_headings, without_marks};
use crate::tools::redact::Redactor;
use crate::tools::shorten;
use crate::tools::tasks::standing;

const ANSWER: &str = "the answer to judge";
const RESULT: &str = "the result to judge";
/// Of what a call of a worker gave, tried one after the other until the calls fit.
const OUTPUT_CHARS: [usize; 3] = [300, 100, 0];
/// What each other part keeps before the answer is shortened too.
const LEAST: usize = 200;

/// `facts` are those of the run, `conversation` is what its model saw, and `worker` is there if it is one. In at most
/// `chars` characters, as long as these are 2000 or more: the answer is shortened last, and comes last.
///
/// The redactor is for what people have written, which is saved as it is. It comes before any cut, because half a secret
/// is no longer recognised.
pub fn evidence(
    run: &Run,
    facts: &Facts,
    conversation: &Conversation,
    worker: Option<&Worker>,
    chars: usize,
    redactor: &Redactor,
) -> String {
    let own = || conversation.messages.iter().filter(|message| message.run_id == run.id);
    let written = |text: &str| Body::Written(redactor.clean(text));
    let mut parts: Vec<(&str, Body)> = Vec::new();
    let reports: Vec<String> = own()
        .filter(|message| message.role == Role::User && message.hidden && is_report(&message.content))
        .map(|message| redactor.clean(&message.content))
        .collect();
    let calls = |with_output| Body::Listed(facts.calls.iter().map(|call| entry(call, with_output, redactor)).collect());
    if let Some(worker) = worker {
        let objective = redactor.clean(&worker.objective);
        let opening = own().next().filter(|message| message.role == Role::User && !is_report(&message.content));
        let opening = opening.map(|message| redactor.clean(&message.content)).unwrap_or_default();
        // It begins with the objective.
        let context = opening.strip_prefix(&without_headings(&objective)).unwrap_or(&opening).trim().to_owned();
        parts.push(("the objective of the worker", Body::Written(objective)));
        if !context.is_empty() {
            parts.push(("what the worker was given with it", Body::Marked(context)));
        }
        parts.push(("the tool calls of the worker", calls(true)));
        if !reports.is_empty() {
            parts.push(("what its own workers have reported", Body::Marked(reports.join("\n\n"))));
        }
        parts.push((RESULT, written(&facts.answer)));
    } else {
        let asked = conversation.messages.iter().rev().find(|message| message.role == Role::User && !message.hidden);
        let earlier = conversation.messages.iter().rev().find(|message| {
            message.run_id != run.id && message.role == Role::Assistant && !message.content.trim().is_empty()
        });
        parts.extend(asked.map(|message| ("the last message of the user", written(&message.content))));
        parts.extend(earlier.map(|message| ("an earlier answer, for context only", written(&message.content))));
        if !reports.is_empty() {
            parts.push(("what workers have reported", Body::Marked(reports.join("\n\n"))));
        }
        parts.push(("the tool calls made for the answer", calls(false)));
        let under_way = facts.under_way.iter().map(|line| Entry { line: format!("- {line}"), output: None });
        parts.push(("open workers and tasks", Body::Listed(under_way.collect())));
        parts.push((ANSWER, written(&facts.answer)));
    }
    assembled(&parts, chars)
}

/// Lines for `Facts::under_way`. What has ended is left out.
pub fn under_way(workers: &[Known], tasks: &[Task], timezone: &str, redactor: &Redactor) -> Vec<String> {
    let said = |what: String, text: &str, outside: bool| {
        let text = quoted(&redactor.clean(text));
        let text = if outside { marked(&what.to_lowercase(), &text) } else { text };
        (what, text)
    };
    let workers = workers.iter().filter(|worker| !worker.status.has_ended()).map(|worker| {
        let (what, text) = said(format!("Worker {}", worker.worker), &worker.objective, worker.outside);
        format!("{what}: {text}")
    });
    let tasks =
        tasks.iter().filter(|task| matches!(task.status, TaskStatus::Active | TaskStatus::Paused)).map(|task| {
            let (what, text) = said(format!("Task {}", task.id), &task.content, task.outside);
            format!("{what}{}: {text}", standing(task, timezone))
        });
    workers.chain(tasks).collect()
}

/// The part of an evidence that is judged, as the judge sees it. All of it if it has no such part.
pub(super) fn judged(evidence: &str) -> &str {
    let after = |label: &str| {
        let label = format!("{}\n", labelled(label));
        let begins = || evidence.strip_prefix(label.as_str());
        evidence.rsplit_once(&format!("\n{label}")).map(|(_, text)| text).or_else(begins)
    };
    after(ANSWER).or_else(|| after(RESULT)).unwrap_or(evidence)
}

/// The line that a part begins with.
pub(super) fn labelled(label: &str) -> String {
    format!("[EVIDENCE: {label}]")
}

fn without_labels(text: &str) -> String {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| heading(&["evidence"], ""));
    LABEL.replace_all(text, r"$1\$2").into_owned()
}

enum Body {
    /// By a person or a model, so that no mark in it is a real one.
    Written(String),
    /// Put together by the server, with marks around what is from outside.
    Marked(String),
    Listed(Vec<Entry>),
}

struct Entry {
    line: String,
    /// On one line, with the tool as its source if it is from outside.
    output: Option<(String, Option<String>)>,
}

fn entry(call: &Call, with_output: bool, redactor: &Redactor) -> Entry {
    // Before the call, because the end of a line could be a part of its arguments.
    let how = match call.status {
        StepStatus::Done => "ended well",
        StepStatus::Failed => "failed",
        _ => "was interrupted",
    };
    let name = redactor.clean(&call.name);
    let line = format!("- {how}: {}", without_marks(&redactor.clean(&line(&name, &call.input))));
    let output = with_output.then(|| (flat(&redactor.clean(&call.output)), call.outside.then_some(name)));
    Entry { line, output: output.filter(|(text, _)| !text.is_empty()) }
}

impl Entry {
    fn render(&self, chars: usize) -> String {
        let Some((output, source)) = self.output.as_ref().filter(|_| chars > 0) else { return self.line.clone() };
        let mut start: String = output.chars().take(chars).collect();
        if start.len() < output.len() {
            start.push('…');
        }
        let start = source.as_ref().map_or_else(|| without_marks(&start), |source| marked(source, &start));
        format!("{}\n  Result: {start}", self.line)
    }
}

impl Body {
    fn render(&self, room: usize) -> String {
        match self {
            Self::Written(text) => within(text, room, |chars| {
                // After the cut, because what is left out can end where a line then begins.
                without_labels(&without_headings(&without_marks(&shorten(text, chars))))
            }),
            Self::Marked(text) => within(text, room, |chars| {
                let short = (text.chars().count() > chars)
                    .then(|| shortened_content(text, u32::try_from(chars / 3).unwrap_or(u32::MAX)))
                    .flatten();
                without_labels(&short.unwrap_or_else(|| text.clone()))
            }),
            Self::Listed(entries) if entries.is_empty() => "None.".to_owned(),
            Self::Listed(entries) => {
                let fits = |chars: usize| {
                    let list: Vec<String> = entries.iter().map(|entry| entry.render(chars)).collect();
                    Some(list.join("\n")).filter(|list| length(list) <= room)
                };
                OUTPUT_CHARS.into_iter().find_map(fits).unwrap_or_else(|| without_middle(entries, room))
            }
        }
    }
}

/// What `render` makes of the text in as many characters as make the whole fit, notices and escapes included.
fn within(text: &str, room: usize, render: impl Fn(usize) -> String) -> String {
    let mut chars = room;
    loop {
        let out = render(chars);
        let over = length(&out).saturating_sub(room);
        if over == 0 {
            return out;
        }
        if chars == 0 {
            // Only marks are left, and they do not fit.
            return shorten(text, 0);
        }
        chars = chars.saturating_sub(over);
    }
}

/// Only the lines, a third of those that fit from the start.
fn without_middle(entries: &[Entry], room: usize) -> String {
    let notice = |count: usize| format!("[… {count} more left out …]");
    let mut left = room.saturating_sub(length(&notice(entries.len())));
    let (mut from, mut to) = (0, entries.len());
    while from < to {
        let next = if from * 2 < entries.len() - to { from } else { to - 1 };
        let taken = length(&entries[next].line) + 1;
        if taken > left {
            break;
        }
        left -= taken;
        if next == from {
            from += 1;
        } else {
            to -= 1;
        }
    }
    let lines = |entries: &[Entry]| entries.iter().map(|entry| entry.line.clone()).collect::<Vec<_>>();
    [lines(&entries[..from]), vec![notice(to - from)], lines(&entries[to..])].concat().join("\n")
}

/// The answer is the last part.
fn assembled(parts: &[(&str, Body)], chars: usize) -> String {
    const BETWEEN: &str = "\n\n";
    let labels: Vec<String> = parts.iter().map(|(label, _)| format!("{}\n", labelled(label))).collect();
    let taken: usize = labels.iter().map(|label| length(label) + BETWEEN.len()).sum();
    let room = chars.saturating_sub(taken);
    let mut texts: Vec<String> = parts.iter().map(|(_, body)| body.render(usize::MAX)).collect();
    let lengths: Vec<usize> = texts.iter().map(|text| length(text)).collect();
    if lengths.iter().sum::<usize>() > room
        && let Some((answer, others)) = lengths.split_last()
    {
        let least: usize = others.iter().map(|length| *length.min(&LEAST)).sum();
        let of_answer = *answer.min(&room.saturating_sub(least));
        let mut left = room - of_answer;
        // The same for each, and what the short ones do not need for the others.
        let mut order: Vec<usize> = (0..others.len()).collect();
        order.sort_by_key(|index| others[*index]);
        for (done, index) in order.iter().enumerate() {
            let share = left / (others.len() - done);
            if others[*index] > share {
                texts[*index] = parts[*index].1.render(share);
            }
            left = left.saturating_sub(length(&texts[*index]));
        }
        if *answer > of_answer {
            texts[others.len()] = parts[others.len()].1.render(of_answer);
        }
    }
    labels.iter().zip(&texts).map(|(label, text)| format!("{label}{text}")).collect::<Vec<_>>().join(BETWEEN)
}

fn length(text: &str) -> usize {
    text.chars().count()
}
