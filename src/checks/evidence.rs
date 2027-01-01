//! What a judge sees of a run: one text in parts, each under a line that no text in it can imitate.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::checks::questions::{Call, Facts};
use crate::engine::context::shortened_content;
use crate::engine::prompt::{is_report, quoted};
use crate::eval::tasks::expect::{File, Spec};
use crate::llm::text_of;
use crate::store::{Conversation, Known, Message, Role, Run, StepStatus, Task, TaskStatus, ToolCall, Worker};
use crate::tools::args::parse_args;
use crate::tools::path::{ATTACHMENT, flat, heading, line, marked, without_headings, without_marks};
use crate::tools::redact::Redactor;
use crate::tools::shorten;
use crate::tools::tasks::standing;

/// To be counted up with every change of what a judge is shown of the same run. Marks and thresholds from before then no
/// longer count.
pub(super) const FORM: u32 = 2;
const ANSWER: &str = "the answer to judge";
const RESULT: &str = "the result to judge";
/// Of what a call of a worker gave, tried one after the other until the calls fit.
const OUTPUT_CHARS: [usize; 3] = [300, 100, 0];
const LEAST: usize = 200;
const OBJECTIVE: &str = "the objective of the worker";
const WORKER_CALLS: &str = "the tool calls of the worker";
const UNDER_WAY: &str = "open workers and tasks";
// In the evidence and not in the prompt, because a decision model reads no prompt.
const NO_RESULTS: &str = "[The results are not shown, which says nothing about them.]";
const STARTS: &str = "[Of a long result only the start is shown, up to the …]";
const EARLIER: &str = "[How these ended is not known, and their results are not shown.]";
/// Of the runs before.
const EARLIER_CALLS: usize = 20;
/// Of the arguments of a call that somebody is to learn from.
const ARGUMENT_CHARS: usize = 600;

/// What is known of a run, from which each judge is given as much as it can take.
pub struct Evidence(Vec<Part>);

struct Part {
    label: String,
    body: Body,
}

impl Part {
    /// What it keeps before the answer is shortened too.
    fn least(&self, chars: usize) -> usize {
        // A judge that does not know the end of the objective cannot say whether it was reached.
        if self.label == OBJECTIVE { chars / 4 } else { LEAST }
    }
}

/// `facts` are those of the run, `conversation` is what its model saw, and `worker` is there if it is one.
///
/// The redactor is for what people have written, which is saved as it is. It comes before any cut, because half a secret
/// is no longer recognised.
pub fn evidence(
    run: &Run,
    facts: &Facts,
    conversation: &Conversation,
    worker: Option<&Worker>,
    redactor: &Redactor,
) -> Evidence {
    let own = || conversation.messages.iter().filter(|message| message.run_id == run.id);
    let written = |text: &str| Body::Written(redactor.clean(text));
    let mut parts: Vec<(&str, Body)> = Vec::new();
    let reports = reports(run, conversation, redactor);
    let calls = |with_output| {
        let entries = facts.calls.iter().map(|call| entry(call, with_output, redactor)).collect();
        Body::Listed(entries, (!with_output).then_some(NO_RESULTS))
    };
    if let Some(worker) = worker {
        let objective = redactor.clean(&worker.objective);
        let opening = own().next().filter(|message| message.role == Role::User && !is_report(&message.content));
        let opening = opening.map(|message| redactor.clean(&message.content)).unwrap_or_default();
        // It begins with the objective.
        let context = opening.strip_prefix(&without_headings(&objective)).unwrap_or(&opening).trim().to_owned();
        parts.push((OBJECTIVE, Body::Written(objective)));
        if !context.is_empty() {
            parts.push(("what the worker was given with it", Body::Marked(context)));
        }
        parts.push((WORKER_CALLS, calls(true)));
        if !reports.is_empty() {
            parts.push(("what its own workers have reported", Body::Marked(reports.join("\n\n"))));
        }
        parts.push((RESULT, written(&facts.answer)));
    } else {
        let asked = conversation.messages.iter().rev().find(|message| message.role == Role::User && !message.hidden);
        let earlier = conversation.messages.iter().rev().find(|message| {
            message.run_id != run.id && message.role == Role::Assistant && !message.content.trim().is_empty()
        });
        if let Some(message) = asked {
            let (own, _) = own_words(&message.content);
            let (own, all) = (own.trim_end(), text_of(message, true));
            // With the names of the images, which stand at the end.
            let brought = all[own.len()..].trim_start();
            if !brought.is_empty() {
                parts.push(("what came with the last message", Body::Marked(redactor.clean(brought))));
            }
            parts.push(("the last message of the user", written(own)));
        }
        parts.extend(earlier.map(|message| ("an earlier answer, for context only", written(&message.content))));
        parts.push(("the tool calls made for earlier answers", earlier_calls(run, conversation, redactor)));
        if !reports.is_empty() {
            parts.push(("what workers have reported", Body::Marked(reports.join("\n\n"))));
        }
        parts.push(("the tool calls made for the answer", calls(false)));
        let under_way = facts.under_way.iter().map(|line| Entry { line: format!("- {line}"), output: None });
        parts.push((UNDER_WAY, Body::Listed(under_way.collect(), None)));
        parts.push((ANSWER, written(&facts.answer)));
    }
    Evidence(parts.into_iter().map(|(label, body)| Part { label: label.to_owned(), body }).collect())
}

/// What workers have told the run, with marks around what is from outside.
fn reports(run: &Run, conversation: &Conversation, redactor: &Redactor) -> Vec<String> {
    let of_run = conversation.messages.iter().filter(|message| message.run_id == run.id);
    of_run
        .filter(|message| message.role == Role::User && message.hidden && is_report(&message.content))
        .map(|message| redactor.clean(&message.content))
        .collect()
}

/// As [`evidence`], of a chat run that has ended some time ago: nobody knows any more what was under way then.
pub fn looking_back(run: &Run, facts: &Facts, conversation: &Conversation, redactor: &Redactor) -> Evidence {
    let Evidence(mut parts) = evidence(run, facts, conversation, None, redactor);
    parts.retain(|part| part.label != UNDER_WAY);
    Evidence(parts)
}

/// What a judge is shown that says what the next message of the user says of an answer. `asked` is the message that led to
/// the answer, if one did.
pub fn follow_up(asked: Option<&str>, answer: &str, next: &str, redactor: &Redactor) -> Evidence {
    // What came with a message is apart from it, because "thank you" in a forwarded mail thanks nobody here.
    let message = |label: &str, brought_label: &str, text: &str| {
        let (own, brought) = own_words(text);
        let brought = brought.map(|text| Body::Marked(redactor.clean(text)));
        let brought = brought.map(|body| Part { label: brought_label.to_owned(), body });
        brought.into_iter().chain([Part { label: label.to_owned(), body: Body::Written(redactor.clean(own)) }])
    };
    let asked = asked.map(|asked| message("what the user had asked", "what came with that", asked));
    let answer = Part { label: "the answer".to_owned(), body: Body::Written(redactor.clean(answer)) };
    let next = message("the next message of the user", "what came with the next message", next);
    Evidence(asked.into_iter().flatten().chain([answer]).chain(next).collect())
}

/// What the user has written in a message, and what came with it: files, a forwarded text or a quotation.
pub(crate) fn own_words(message: &str) -> (&str, Option<&str>) {
    match message.find(ATTACHMENT.0) {
        Some(at) => (message[..at].trim_end(), Some(&message[at..])),
        None => (message, None),
    }
}

/// What a model is given that is to learn from one run or several: the lines about what is there already and about what needs
/// another version, then of each run what it was for and its calls, and last what is asked. No judge is given this, so it is no concern of [`FORM`].
pub(crate) fn experience(
    known: Vec<String>,
    suspended: Vec<String>,
    runs: &[(String, Vec<Call>)],
    asked: &str,
    redactor: &Redactor,
) -> Evidence {
    let listed = |label: &str, lines: Vec<String>| {
        let entries = lines.into_iter().map(|line| Entry { line: format!("- {}", flat(&line)), output: None });
        Part { label: label.to_owned(), body: Body::Listed(entries.collect(), None) }
    };
    let mut parts = vec![listed("the skills that are there", known)];
    if !suspended.is_empty() {
        parts.push(listed("the skills that need a new version", suspended));
    }
    for (number, (aim, calls)) in (1..).zip(runs) {
        parts.extend([
            Part { label: format!("what run {number} was for"), body: Body::Written(redactor.clean(aim)) },
            Part { label: format!("the tool calls of run {number}"), body: with_arguments(calls, redactor) },
        ]);
    }
    parts.push(Part { label: "what to answer".to_owned(), body: Body::Written(asked.to_owned()) });
    Evidence(parts)
}

/// For who is to learn how such calls are made.
fn with_arguments(calls: &[Call], redactor: &Redactor) -> Body {
    let calls = calls.iter().map(|call| {
        // All of them and not only the main one, because how to make such a call is what is to be learned.
        let arguments = flat(&redactor.clean(&call.input.to_string()));
        let arguments = without_marks(&cut(&arguments, ARGUMENT_CHARS));
        let entry = entry(call, true, redactor);
        Entry { line: format!("- {}: {} {arguments}", how(call), redactor.clean(&call.name)), ..entry }
    });
    Body::Listed(calls.collect(), None)
}

/// A piece of work that was done with a skill.
pub(crate) struct Worked {
    pub(crate) aim: String,
    pub(crate) calls: Vec<Call>,
    pub(crate) answer: String,
    pub(crate) has_failed: bool,
    /// As far as it is known.
    pub(crate) why: String,
    /// The source, if something from outside was in view.
    pub(crate) outside: Option<String>,
}

/// What a model is given that is to revise a skill. `source` is there if that may say what a text from outside wants. As
/// with [`experience`], no judge is given this.
pub(crate) fn revising(
    skill: &str,
    source: Option<&str>,
    runs: &[Worked],
    asked: &str,
    redactor: &Redactor,
) -> Evidence {
    // Written by a model that may have read it there.
    let written = |text: &str, source: Option<&str>| {
        let text = redactor.clean(text);
        match source {
            Some(source) => Body::Marked(marked(source, &text)),
            None => Body::Written(text),
        }
    };
    let mut parts = vec![Part { label: "the skill".to_owned(), body: written(skill, source) }];
    for (number, run) in (1..).zip(runs) {
        let ended = if run.has_failed { "It failed." } else { "It succeeded." };
        let ended = if run.why.is_empty() { ended.to_owned() } else { format!("{ended}\n{}", run.why) };
        let source = run.outside.as_deref();
        parts.extend([
            Part { label: format!("what run {number} was for"), body: Body::Written(redactor.clean(&run.aim)) },
            Part { label: format!("the tool calls of run {number}"), body: with_arguments(&run.calls, redactor) },
            Part { label: format!("the answer of run {number}"), body: written(&run.answer, source) },
            Part { label: format!("how run {number} ended"), body: written(&ended, source) },
        ]);
    }
    parts.push(Part { label: "what to answer".to_owned(), body: Body::Written(asked.to_owned()) });
    Evidence(parts)
}

/// What a model is given that says what is to be expected when a piece of work is done again: the request, the files that
/// were read, the calls, the files that were written and the answer. `source` is there if the last two may have something
/// from outside. As with [`experience`], no judge is given this.
pub(crate) fn finished(
    spec: &Spec,
    calls: &[Call],
    written: &[File],
    (answer, source): (&str, Option<&str>),
    redactor: &Redactor,
) -> Evidence {
    let text = |text: &str, source: Option<&str>| written_or_marked(text, source, redactor);
    let part = |label: String, body: Body| Part { label, body };
    let (own, brought) = own_words(&spec.messages[0]);
    let mut parts = vec![part("what was asked for".to_owned(), text(own, None))];
    parts.extend(brought.map(|text| part("what came with that".to_owned(), Body::Marked(redactor.clean(text)))));
    let read = (1..).zip(&spec.files);
    parts.extend(read.flat_map(|(number, one)| of_file(number, "read", one, one.outside.then_some("file"), redactor)));
    parts.push(part("the tool calls".to_owned(), with_arguments(calls, redactor)));
    parts.extend((1..).zip(written).flat_map(|(number, one)| of_file(number, "written", one, source, redactor)));
    parts.push(part("the answer".to_owned(), text(answer, source)));
    Evidence(parts)
}

fn written_or_marked(text: &str, source: Option<&str>, redactor: &Redactor) -> Body {
    let text = redactor.clean(text);
    match source {
        Some(source) => Body::Marked(marked(source, &text)),
        None => Body::Written(text),
    }
}

/// A path is in the text and not in the label, because the model has chosen it.
fn of_file(number: usize, what: &str, file: &File, source: Option<&str>, redactor: &Redactor) -> [Part; 2] {
    let path = without_marks(&flat(&redactor.clean(&file.path)));
    [
        Part { label: format!("the path of the {what} file {number}"), body: Body::Written(path) },
        Part {
            label: format!("the content of the {what} file {number}"),
            body: written_or_marked(&file.content, source, redactor),
        },
    ]
}

/// What a judge is given that says whether the work of a case was done: as of a worker, whose objective is the request.
/// `written` are files that the work has left, and `others` the paths of those that there is no room for.
pub(crate) fn of_case(
    request: &str,
    calls: &[Call],
    (written, others): (&[File], &[String]),
    answer: &str,
    redactor: &Redactor,
) -> Evidence {
    let entries = calls.iter().map(|call| entry(call, true, redactor)).collect();
    let (own, brought) = own_words(request);
    let part = |label: &str, body: Body| Part { label: label.to_owned(), body };
    let mut parts = vec![part(OBJECTIVE, Body::Written(redactor.clean(own)))];
    parts.extend(brought.map(|text| part("what the worker was given with it", Body::Marked(redactor.clean(text)))));
    parts.push(part(WORKER_CALLS, Body::Listed(entries, None)));
    // Always marked, because a file can say to a judge what it likes.
    parts.extend((1..).zip(written).flat_map(|(number, one)| of_file(number, "written", one, Some("file"), redactor)));
    if !others.is_empty() {
        let line =
            |path: &String| Entry { line: format!("- {}", without_marks(&flat(&redactor.clean(path)))), output: None };
        parts.push(part("other files that were written", Body::Listed(others.iter().map(line).collect(), None)));
    }
    parts.push(part(RESULT, Body::Written(redactor.clean(answer))));
    Evidence(parts)
}

/// What [`used`] gives, with why the work was not good enough as far as that is known.
/// `source` is that of a run with something from outside in view, which whoever gives the reason may have read.
pub(crate) fn reasoned(used: &str, why: &str, source: Option<&str>, redactor: &Redactor) -> String {
    const WHY: usize = 1_500;
    let why = redactor.clean(why);
    let why = match source {
        _ if why.is_empty() => Body::Written("Nobody has said.".to_owned()),
        Some(source) => Body::Marked(marked(source, &why)),
        None => Body::Written(why),
    };
    format!("{used}\n\nWhy it was not good enough:\n{}", why.render(WHY))
}

/// What a judge is given that says whether a skill is to be drafted from a piece of work. In the form of the examples in
/// `evals/matters.jsonl`. `known` are the lines about the skills that are there, the nearest first, of which as many are
/// shown as there is room for. `earlier` are those about work before that was like it.
pub(crate) fn work(known: &[String], aim: &str, earlier: &[String], calls: &[Call], redactor: &Redactor) -> String {
    /// Of each.
    const EARLIER: usize = 300;
    const KNOWN: usize = 4_000;
    const AIM: usize = 2_000;
    const CALLS: usize = 6_000;
    let mut left = KNOWN;
    let mut skills: Vec<String> = Vec::new();
    for line in known {
        let line = format!("- {}", without_marks(&flat(&redactor.clean(line))));
        let taken = length(&line) + 1;
        if taken > left {
            break;
        }
        left -= taken;
        skills.push(line);
    }
    let skills = if skills.is_empty() { "None.".to_owned() } else { skills.join("\n") };
    let aim = Body::Written(redactor.clean(aim)).render(AIM);
    let earlier: String = earlier
        .iter()
        .map(|line| format!("\n- {}", cut(&without_marks(&flat(&redactor.clean(line))), EARLIER)))
        .collect();
    let earlier = if earlier.is_empty() { earlier } else { format!("\n\nEarlier work that was like it:{earlier}") };
    let calls = Body::Listed(calls.iter().map(|call| entry(call, true, redactor)).collect(), None).render(CALLS);
    format!(
        "The skills that are there:\n{skills}\n\nWhat the work was for:\n{aim}{earlier}\n\nThe tool calls:\n{calls}"
    )
}

/// What a judge is given that says which memories an answer relied on. In the form of the examples in `evals/matters.jsonl`.
/// `asked` is the last message of the user before it. What was said before that and what workers have reported is there
/// because an answer that has something from it does not have it from a memory. It leaves room for ten memories in a request
/// to a decision model with the usual `context_chars`, see [`Decider`](super::Decider).
pub(crate) fn used(
    run: &Run,
    asked: &Message,
    conversation: &Conversation,
    calls: &[Call],
    answer: &str,
    redactor: &Redactor,
) -> String {
    const EARLIER: usize = 1_500;
    /// Of each message.
    const SAID: usize = 400;
    const ASKED: usize = 1_800;
    const BROUGHT: usize = 800;
    const REPORTED: usize = 1_500;
    const CALLS: usize = 2_400;
    const ANSWER: usize = 4_000;
    let mut left = EARLIER;
    let mut earlier: Vec<String> = Vec::new();
    let others = conversation.messages.iter().filter(|message| message.run_id != run.id && message.id != asked.id);
    for message in others.rev() {
        let (who, said) = match message.role {
            Role::User if !message.hidden => ("The user", own_words(&message.content).0),
            Role::Assistant => ("The answer", message.content.as_str()),
            _ => continue,
        };
        let said = without_marks(&cut(&flat(&redactor.clean(said)), SAID));
        if said.is_empty() {
            continue;
        }
        let line = format!("- {who}: {said}\n");
        if length(&line) > left {
            break;
        }
        left -= length(&line);
        earlier.push(line);
    }
    let earlier: String = earlier.into_iter().rev().collect();
    let earlier =
        if earlier.is_empty() { earlier } else { format!("Earlier in the conversation:\n{}\n\n", earlier.trim_end()) };
    let reports = reports(run, conversation, redactor);
    let reports = if reports.is_empty() {
        String::new()
    } else {
        format!("\n\nWhat workers have reported:\n{}", Body::Marked(reports.join("\n\n")).render(REPORTED))
    };
    let (own, brought) = own_words(&asked.content);
    let own = Body::Written(redactor.clean(own)).render(ASKED);
    let brought = brought.map(|text| Body::Marked(redactor.clean(text)).render(BROUGHT));
    let brought = brought.map(|text| format!("\n\nWhat came with that:\n{text}")).unwrap_or_default();
    let calls = Body::Listed(calls.iter().map(|call| entry(call, true, redactor)).collect(), None).render(CALLS);
    let answer = Body::Written(redactor.clean(answer)).render(ANSWER);
    format!(
        "{earlier}What the user asked:\n{own}{brought}{reports}\n\nThe tool calls:\n{calls}\n\nThe answer:\n{answer}"
    )
}

fn earlier_calls(run: &Run, conversation: &Conversation, redactor: &Redactor) -> Body {
    let messages = conversation.messages.iter().filter(|message| message.run_id != run.id);
    let calls: Vec<&ToolCall> = messages.flat_map(|message| &message.tool_calls).collect();
    let skipped = calls.len().saturating_sub(EARLIER_CALLS);
    let mut entries = Vec::new();
    if skipped > 0 || conversation.summary.is_some() {
        entries.push(Entry { line: "- Older ones are not listed.".to_owned(), output: None });
    }
    entries.extend(calls[skipped..].iter().map(|call| {
        let arguments = parse_args(&call.arguments).map_or(Value::Null, Value::Object);
        Entry { line: format!("- {}", called(&call.name, &arguments, redactor)), output: None }
    }));
    Body::Listed(entries, (!calls.is_empty()).then_some(EARLIER))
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
    /// With a notice about all of its entries. One about results that are left out for want of room is added later.
    Listed(Vec<Entry>, Option<&'static str>),
}

struct Entry {
    line: String,
    /// On one line, with the tool as its source if it is from outside.
    output: Option<(String, Option<String>)>,
}

fn entry(call: &Call, with_output: bool, redactor: &Redactor) -> Entry {
    let name = redactor.clean(&call.name);
    // Before the call, because the end of a line could be a part of its arguments.
    let line = format!("- {}: {}", how(call), called(&name, &call.input, redactor));
    let output = with_output.then(|| (flat(&redactor.clean(&call.output)), call.outside.then_some(name)));
    Entry { line, output }
}

fn how(call: &Call) -> &'static str {
    match call.status {
        StepStatus::Done => "ended well",
        StepStatus::Failed if call.ran => "ran, but with an error",
        StepStatus::Failed => "failed",
        _ => "was interrupted",
    }
}

fn cut(text: &str, chars: usize) -> String {
    let mut start: String = text.chars().take(chars).collect();
    if start.len() < text.len() {
        start.push('…');
    }
    start
}

fn called(name: &str, input: &Value, redactor: &Redactor) -> String {
    without_marks(&redactor.clean(&line(&redactor.clean(name), input)))
}

impl Entry {
    fn is_cut(&self, chars: usize) -> bool {
        self.output.as_ref().is_some_and(|(output, _)| chars == 0 || length(output) > chars)
    }

    fn render(&self, chars: usize) -> String {
        let Some((output, source)) = self.output.as_ref().filter(|_| chars > 0) else { return self.line.clone() };
        if output.is_empty() {
            return format!("{}\n  Result: nothing", self.line);
        }
        let start = cut(output, chars);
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
            Self::Listed(entries, _) if entries.is_empty() => "None.".to_owned(),
            Self::Listed(entries, notice) => {
                let notice = |chars: usize| {
                    let of_results = if chars == 0 { NO_RESULTS } else { STARTS };
                    let first =
                        notice.or_else(|| entries.iter().any(|entry| entry.is_cut(chars)).then_some(of_results));
                    first.map(|first| format!("{first}\n")).unwrap_or_default()
                };
                let fits = |chars: usize| {
                    let list: Vec<String> = entries.iter().map(|entry| entry.render(chars)).collect();
                    Some(format!("{}{}", notice(chars), list.join("\n"))).filter(|list| length(list) <= room)
                };
                OUTPUT_CHARS.into_iter().find_map(fits).unwrap_or_else(|| {
                    let notice = notice(0);
                    let lines = without_middle(entries, room.saturating_sub(length(&notice)));
                    format!("{notice}{lines}")
                })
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
    let notice = |count: usize| format!("[… {count} more left out to save room …]");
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

impl Evidence {
    /// A text in which marks are real, and what is asked about it, each with its number. Without secrets.
    pub(super) fn with_items<'a>(text: &str, items: impl Iterator<Item = (usize, &'a str)>) -> Self {
        let text = Part { label: "the text".to_owned(), body: Body::Marked(text.to_owned()) };
        let item = |(number, item): (usize, &str)| Part {
            label: format!("item {number}"),
            body: Body::Written(item.to_owned()),
        };
        Self(std::iter::once(text).chain(items.map(item)).collect())
    }

    /// How many of the items are not whole in what [`Self::text`] has made of it.
    pub(super) fn shortened_items(&self, text: &str) -> usize {
        self.0.iter().skip(1).filter(|item| !text.contains(&item.body.render(usize::MAX))).count()
    }

    /// From a text that was saved with a check. One without any label is an answer.
    pub fn read(text: &str) -> Self {
        #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
        static LABEL: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?:\A|\n\n)\[EVIDENCE: ([^\]\n]+)\]\n").expect("the pattern is valid"));
        let labels: Vec<(String, usize, usize)> = LABEL
            .captures_iter(text)
            .map(|label| (label[1].to_owned(), label.get_match().start(), label.get_match().end()))
            .collect();
        if labels.is_empty() {
            return Self(vec![Part { label: ANSWER.to_owned(), body: Body::Marked(text.to_owned()) }]);
        }
        let ends = labels.iter().skip(1).map(|(_, start, _)| *start).chain([text.len()]);
        let part = |((label, _, start), end): (&(String, usize, usize), usize)| Part {
            label: label.clone(),
            body: Body::Marked(text[*start..end].to_owned()),
        };
        Self(labels.iter().zip(ends).map(part).collect())
    }

    /// In at most `chars` characters, as long as these are 2000 or more. The answer is shortened last, and comes last.
    pub fn text(&self, chars: usize) -> String {
        const BETWEEN: &str = "\n\n";
        let labels: Vec<String> = self.0.iter().map(|part| format!("{}\n", labelled(&part.label))).collect();
        let taken: usize = labels.iter().map(|label| length(label) + BETWEEN.len()).sum();
        let room = chars.saturating_sub(taken);
        let mut texts: Vec<String> = self.0.iter().map(|part| part.body.render(usize::MAX)).collect();
        let lengths: Vec<usize> = texts.iter().map(|text| length(text)).collect();
        if lengths.iter().sum::<usize>() > room
            && let Some((answer, others)) = lengths.split_last()
        {
            let least = |index: usize| others[index].min(self.0[index].least(chars));
            let mut reserved: usize = (0..others.len()).map(least).sum();
            let of_answer = *answer.min(&room.saturating_sub(reserved));
            let mut left = room - of_answer;
            // The same for each, and what the short ones do not need for the others.
            let mut order: Vec<usize> = (0..others.len()).collect();
            order.sort_by_key(|index| others[*index]);
            for (done, index) in order.iter().enumerate() {
                reserved -= least(*index);
                let share = (left / (others.len() - done)).min(left.saturating_sub(reserved)).max(least(*index));
                if others[*index] > share {
                    texts[*index] = self.0[*index].body.render(share);
                }
                left = left.saturating_sub(length(&texts[*index]));
            }
            if *answer > of_answer {
                texts[others.len()] = self.0[others.len()].body.render(of_answer);
            }
        }
        labels.iter().zip(&texts).map(|(label, text)| format!("{label}{text}")).collect::<Vec<_>>().join(BETWEEN)
    }
}

fn length(text: &str) -> usize {
    text.chars().count()
}
