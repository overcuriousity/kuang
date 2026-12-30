//! One run in a thread: what was asked, what was done and what was answered.

use askama::Template;
use html_escape::encode_text;
use oc_kit::ui::{Html, Icon, IconSize};
use regex::Captures;
use serde_json::Value;
use time::OffsetDateTime;

use super::checks::place_of;
use super::markdown::to_html;
use crate::checks::doubt;
use crate::engine::TEXT_CUT_OFF;
use crate::files::{IMAGES, size};
use crate::store::{Beginning, Flag, KeptFile, Message, Question, Role, RunStatus, Step, StepKind, StepStatus, Turn};
use crate::tools::path::{ATTACHMENT, HIDDEN, line, one_line};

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
    /// The answer is there, and a judge looks at it.
    checking: bool,
    stopped: bool,
    error: Option<&'a str>,
    steps: bool,
}

struct Asked<'a> {
    id: i64,
    text: &'a str,
    attachment: Option<&'a str>,
    files: Vec<Html>,
}

#[derive(Template)]
#[template(path = "file.html")]
struct FileView<'a> {
    file: &'a KeptFile,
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
    /// Who has led to a change of a task besides the owner, and what it does.
    why: Option<Html>,
    owner: bool,
    /// The one that asks, if it is not the chat itself.
    worker: Option<i64>,
}

/// `draft` is what the model has written of an answer that is not saved yet, in the run that is under way.
pub(super) fn turn(turn: &Turn, owner: bool, draft: &str) -> Html {
    let run = &turn.run;
    let open = matches!(run.status, RunStatus::Running | RunStatus::Waiting);
    let is_answered =
        turn.messages.last().is_some_and(|last| last.role == Role::Assistant && last.tool_calls.is_empty());
    // Once the answer is saved, what is left of its draft must not show beside it.
    let writes = run.status == RunStatus::Running
        && !is_answered
        && !turn.steps.iter().any(|step| step.kind != StepKind::Model && step.ended_at.is_none());
    let asked = turn.messages.iter().filter(|message| message.role == Role::User && !message.hidden);
    Html::render(&TurnView {
        id: run.id,
        last: turn.messages.iter().map(|message| message.id).max().unwrap_or_default(),
        divider: turn.begins.map(|why| match why {
            Beginning::Summarised => "Earlier messages are summarised",
            Beginning::StartedOver => "New conversation",
        }),
        asked: asked.map(|message| Asked::new(message, &turn.files)).collect(),
        parts: parts(turn, owner),
        draft: writes.then_some(draft),
        waiting: match run.status {
            RunStatus::Queued => Some("Waiting to start"),
            // Between the answer and the end of the run nothing may come and go that moves what is below it.
            RunStatus::Running if !waits(&turn.steps) && !is_answered => Some("Working"),
            _ => None,
        },
        checking: run.status == RunStatus::Running && is_checking(&turn.steps),
        stopped: run.status == RunStatus::Cancelled,
        error: run.error.as_deref(),
        steps: open || !turn.steps.is_empty(),
    })
}

/// Whether a call waits for the owner. Its step is saved, and told of, a moment before the status of the run.
pub(super) fn waits(steps: &[Step]) -> bool {
    steps.iter().any(|step| step.status == StepStatus::Waiting)
}

pub(super) fn is_checking(steps: &[Step]) -> bool {
    steps.iter().any(|step| step.kind == StepKind::Check && step.ended_at.is_none())
}

/// What a check says of an answer, with the way to the check for whoever can mark it.
#[derive(Template)]
#[template(
    source = "<p class=\"oc-notice oc-notice--info\" id=\"mark-{{ message }}\">{{ Icon::Info }}\
              <span class=\"oc-notice__text\">{{ text }}{% if let Some(place) = place %} \
              <a id=\"check-of-{{ message }}\" href=\"{{ place }}\">\
              {% if confirmed %}You have confirmed this.{% else %}Is the check right?{% endif %}</a>{% endif %}</span></p>",
    ext = "html"
)]
struct Line {
    message: i64,
    text: String,
    place: Option<String>,
    /// Every check that has found something, so nothing is left to be asked.
    confirmed: bool,
}

fn line_of(flags: &[Flag], owner: bool) -> Option<Html> {
    let last = flags.last()?;
    let unmarked = flags.iter().rfind(|flag| !flag.confirmed);
    let questions: Vec<Question> = flags.iter().map(|flag| flag.question).collect();
    let place = owner.then(|| place_of(unmarked.unwrap_or(last).check, "flagged"));
    Some(Html::render(&Line { message: last.message, text: doubt(&questions), place, confirmed: unmarked.is_none() }))
}

/// The answers and the calls in the order they came.
fn parts(turn: &Turn, owner: bool) -> Vec<Html> {
    let mut parts: Vec<(OffsetDateTime, Html)> = Vec::new();
    // The flags name the last message of an answer that was continued.
    for (id, last, at, text) in answers(&turn.messages) {
        let text = to_html(&text);
        let mut html = format!("<div class=\"oc-prose kg-reply\" id=\"message-{id}\">{text}</div>");
        if turn.flags.last().is_some_and(|flag| flag.message == last) {
            html.extend(line_of(&turn.flags, owner).iter().map(Html::as_str));
        }
        parts.push((at, Html::raw(html)));
    }
    let is_shown = |step: &&Step| match step.kind {
        StepKind::Tool | StepKind::Compaction => true,
        // The calls that a successful one has made are shown themselves.
        StepKind::Translation => step.status == StepStatus::Failed,
        StepKind::Model | StepKind::Check => false,
    };
    for step in turn.steps.iter().filter(is_shown) {
        let mut html = activity(step, owner).as_str().to_owned();
        html.extend(shown(&turn.files, |file| file.step == Some(step.id)).iter().map(Html::as_str));
        parts.push((step.started_at, Html::raw(html)));
    }
    // Stable, so that an answer stays before the calls it asked for when the clock saw no time between them.
    parts.sort_by_key(|(at, _)| *at);
    parts.into_iter().map(|(_, html)| html).collect()
}

fn shown(files: &[KeptFile], fits: impl Fn(&KeptFile) -> bool) -> Vec<Html> {
    files.iter().filter(|file| fits(file)).map(|file| Html::render(&FileView { file })).collect()
}

/// The first and the last message, the time and the text of each answer. One that was cut off and continued is a
/// single text, or a list or code block that spans the cut would fall apart.
fn answers(messages: &[Message]) -> Vec<(i64, i64, OffsetDateTime, String)> {
    let mut answers: Vec<(i64, i64, OffsetDateTime, String)> = Vec::new();
    let mut continued = false;
    for message in messages {
        match message.role {
            Role::User => continued |= message.hidden && message.content == TEXT_CUT_OFF,
            Role::Assistant if message.content.is_empty() => {}
            Role::Assistant => match answers.last_mut().filter(|_| std::mem::take(&mut continued)) {
                Some((_, last, _, text)) => {
                    *last = message.id;
                    text.push_str(&message.content);
                }
                None => answers.push((message.id, message.id, message.created_at, message.content.clone())),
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

impl FileView<'_> {
    fn size(&self) -> String {
        size(self.file.bytes)
    }

    fn is_image(&self) -> bool {
        IMAGES.contains(&self.file.mime.as_str())
    }

    fn caption(&self) -> Option<&str> {
        self.file.caption.as_deref().map(str::trim).filter(|caption| !caption.is_empty())
    }

    fn alt(&self) -> &str {
        self.caption().unwrap_or(&self.file.name)
    }
}

impl<'a> Asked<'a> {
    fn new(message: &'a Message, files: &[KeptFile]) -> Self {
        let split = || {
            let (text, rest) = message.content.split_once(ATTACHMENT.0)?;
            Some((text.trim_end(), rest.strip_suffix(ATTACHMENT.1)?))
        };
        let (text, attachment) = match split() {
            Some((text, attachment)) => (text, Some(attachment)),
            None => (message.content.as_str(), None),
        };
        let files = shown(files, |file| file.message == Some(message.id));
        Self { id: message.id, text, attachment, files }
    }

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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::tools::path::marked;

    #[test]
    fn an_attachment_is_told_apart_from_what_was_typed() {
        let shown = |content: &str| {
            let message = Message {
                id: 1,
                thread_id: 1,
                run_id: 1,
                role: Role::User,
                content: content.to_owned(),
                tool_calls: Vec::new(),
                call_id: None,
                hidden: false,
                outside: true,
                correction: false,
                images: Vec::new(),
                created_at: OffsetDateTime::UNIX_EPOCH,
            };
            let asked = Asked::new(&message, &[]);
            (asked.text.to_owned(), asked.attachment.map(str::to_owned))
        };
        let inner = marked("attachment", "Moss.");
        let nested = shown(&format!("Read this.\n\n{}", marked("attachment", &inner)));
        let escaped = inner.replace("</outside>", "&lt;/outside>");
        assert_eq!(nested, ("Read this.".to_owned(), Some(escaped)));
        // One without an end was not made here, and is shown as it is.
        let unclosed = format!("Read this.\n\n{}", inner.strip_suffix(ATTACHMENT.1).unwrap());
        assert_eq!(shown(&unclosed), (unclosed.clone(), None));
    }
}
