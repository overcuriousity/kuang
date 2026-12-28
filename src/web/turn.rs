//! One run in a thread: what was asked, what was done and what was answered.

use askama::Template;
use html_escape::encode_text;
use oc_kit::ui::{Html, Icon, IconSize};
use regex::Captures;
use serde_json::Value;
use time::OffsetDateTime;

use super::markdown::to_html;
use crate::engine::TEXT_CUT_OFF;
use crate::store::{Beginning, Message, Role, RunStatus, Step, StepKind, StepStatus, Turn};
use crate::tools::path::{HIDDEN, line, one_line};

const ATTACHMENT: (&str, &str) = ("<outside source=\"attachment\">", "</outside>");

#[derive(Template)]
#[template(path = "message.html")]
struct TurnView<'a> {
    id: i64,
    /// The last message in it, which the page tells the server once it has it.
    last: i64,
    divider: Option<&'static str>,
    asked: Vec<Asked<'a>>,
    parts: Vec<Html>,
    /// Where the text of the model goes as it comes in; nothing when it is not the model's turn.
    draft: Option<&'a str>,
    waiting: Option<&'static str>,
    stopped: bool,
    error: Option<&'a str>,
    steps: bool,
}

struct Asked<'a> {
    id: i64,
    text: &'a str,
    attachment: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "activity.html")]
struct Activity {
    id: i64,
    line: String,
    status: StepStatus,
    tool: String,
    /// The names and values of what the tool is called with.
    input: Vec<(Html, Html)>,
    /// Why the owner is asked whatever the settings say.
    why: Option<Html>,
    owner: bool,
    /// The one that asks, if it is not the chat itself.
    worker: Option<i64>,
}

/// `draft` is what the model has written of an answer that is not saved yet, in the run that is under way.
pub(super) fn turn(turn: &Turn, owner: bool, draft: &str) -> Html {
    let run = &turn.run;
    let open = matches!(run.status, RunStatus::Running | RunStatus::Waiting);
    // Once the answer is saved, what is left of its draft must not show beside it.
    let writes = run.status == RunStatus::Running
        && turn.messages.last().is_none_or(|last| last.role != Role::Assistant || !last.tool_calls.is_empty())
        && !turn.steps.iter().any(|step| step.kind != StepKind::Model && step.ended_at.is_none());
    let asked = turn.messages.iter().filter(|message| message.role == Role::User && !message.hidden);
    Html::render(&TurnView {
        id: run.id,
        last: turn.messages.iter().map(|message| message.id).max().unwrap_or_default(),
        divider: turn.begins.map(|why| match why {
            Beginning::Summarised => "Earlier messages are summarised",
            Beginning::StartedOver => "New conversation",
        }),
        asked: asked.map(Asked::from).collect(),
        parts: parts(turn, owner),
        draft: writes.then_some(draft),
        waiting: match run.status {
            RunStatus::Queued => Some("Waiting to start"),
            RunStatus::Running if !waits(&turn.steps) => Some("Working"),
            _ => None,
        },
        stopped: run.status == RunStatus::Cancelled,
        error: run.error.as_deref(),
        steps: open || !turn.steps.is_empty(),
    })
}

/// Whether a call waits for the owner. Its step is saved, and told of, a moment before the status of the run.
pub(super) fn waits(steps: &[Step]) -> bool {
    steps.iter().any(|step| step.status == StepStatus::Waiting)
}

/// The answers and the calls in the order they came.
fn parts(turn: &Turn, owner: bool) -> Vec<Html> {
    let mut parts: Vec<(OffsetDateTime, Html)> = Vec::new();
    for (id, at, text) in answers(&turn.messages) {
        let text = to_html(&text);
        let html = format!("<div class=\"oc-prose kg-reply\" id=\"message-{id}\">{text}</div>");
        parts.push((at, Html::raw(html)));
    }
    let is_shown = |step: &&Step| match step.kind {
        StepKind::Tool | StepKind::Compaction => true,
        // The calls that a successful one has made are shown themselves.
        StepKind::Translation => step.status == StepStatus::Failed,
        StepKind::Model | StepKind::Check => false,
    };
    for step in turn.steps.iter().filter(is_shown) {
        parts.push((step.started_at, activity(step, owner)));
    }
    // Stable, so that an answer stays before the calls it asked for when the clock saw no time between them.
    parts.sort_by_key(|(at, _)| *at);
    parts.into_iter().map(|(_, html)| html).collect()
}

/// The id, time and text of each answer. One that was cut off and continued is a single text, or a list or code block
/// that spans the cut would fall apart.
fn answers(messages: &[Message]) -> Vec<(i64, OffsetDateTime, String)> {
    let mut answers: Vec<(i64, OffsetDateTime, String)> = Vec::new();
    let mut continued = false;
    for message in messages {
        match message.role {
            Role::User => continued |= message.hidden && message.content == TEXT_CUT_OFF,
            Role::Assistant if message.content.is_empty() => {}
            Role::Assistant => match answers.last_mut().filter(|_| std::mem::take(&mut continued)) {
                Some((_, _, text)) => text.push_str(&message.content),
                None => answers.push((message.id, message.created_at, message.content.clone())),
            },
            Role::Tool => {}
        }
    }
    answers
}

fn activity(step: &Step, owner: bool) -> Html {
    asks(step, owner, None)
}

/// A step, or the whole call when it waits for the owner. `worker` is the one that makes it.
pub(super) fn asks(step: &Step, owner: bool, worker: Option<i64>) -> Html {
    let said = |name: &str| step.input[name].as_str().unwrap_or_default();
    Html::render(&Activity {
        id: step.id,
        line: match step.kind {
            StepKind::Compaction => "Summarise earlier messages".into(),
            StepKind::Translation => {
                one_line(&format!("Translate a call of {}: {}", said("tool"), said("description")))
            }
            StepKind::Model | StepKind::Tool | StepKind::Check => line(&step.name, &step.input),
        },
        status: step.status,
        tool: step.name.clone(),
        input: if step.status == StepStatus::Waiting { input(&step.input) } else { Vec::new() },
        why: step.why.as_deref().map(visible),
        owner,
        worker,
    })
}

/// What a tool is called with, by name.
pub(super) fn input(input: &Value) -> Vec<(Html, Html)> {
    let shown = |value: &Value| match value {
        Value::String(text) => visible(text),
        value => visible(&serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())),
    };
    match input {
        Value::Object(entries) => entries.iter().map(|(name, value)| (visible(name), shown(value))).collect(),
        value => vec![(visible("input"), shown(value))],
    }
}

/// Escaped, with a name in the place of every character that a reader would not see or that changes the order of the
/// others.
pub(super) fn visible(text: &str) -> Html {
    let escaped = encode_text(text);
    let named = HIDDEN.replace_all(&escaped, |found: &Captures<'_>| {
        let codes = found[0].chars().map(|c| format!("<mark class=\"kg-unseen\">U+{:04X}</mark>", u32::from(c)));
        codes.collect::<String>()
    });
    Html::raw(named)
}

impl<'a> From<&'a Message> for Asked<'a> {
    fn from(message: &'a Message) -> Self {
        let split = || {
            let (text, rest) = message.content.split_once(ATTACHMENT.0)?;
            Some((text.trim_end(), rest.strip_suffix(ATTACHMENT.1)?))
        };
        let (text, attachment) = match split() {
            Some((text, attachment)) => (text, Some(attachment)),
            None => (message.content.as_str(), None),
        };
        Self { id: message.id, text, attachment }
    }
}

impl Asked<'_> {
    fn attachment_size(&self) -> usize {
        self.attachment.map_or(0, |text| text.chars().count())
    }
}

impl Activity {
    fn waits(&self) -> bool {
        self.status == StepStatus::Waiting
    }

    fn state(&self) -> Html {
        step_state(self.status, true)
    }
}

/// A symbol and a word. A quiet one leaves the word of a step that went well to screen readers.
pub(super) fn step_state(status: StepStatus, quiet: bool) -> Html {
    let (kind, icon, word) = match status {
        StepStatus::Done => ("success", Icon::Success, "done"),
        StepStatus::Failed => ("danger", Icon::Danger, "failed"),
        StepStatus::Unknown => ("warning", Icon::Warning, "stopped"),
        StepStatus::Waiting => ("warning", Icon::Warning, "waits for approval"),
        StepStatus::Approved | StepStatus::Started => return Html::raw("<span class=\"oc-muted\">running</span>"),
    };
    let icon = icon.sized(IconSize::Row);
    let class = if quiet && status == StepStatus::Done { " class=\"oc-sr-only\"" } else { "" };
    Html::raw(format!("<span class=\"oc-status oc-status--{kind}\">{icon}<span{class}>{word}</span></span>"))
}
