//! The tasks as they are written in `evals/tasks.toml`, and whether what came of one is what was expected.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use jiff::civil::Time;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::background::schedule::Schedule;
use crate::dream::material::FEWEST_MEMORIES;
use crate::engine::prompt::zoned;
use crate::error::Error;
use crate::memory::valid;
use crate::store::memories::{Memory, MemoryState};
use crate::store::{RunStatus, StepStatus, Task, TaskMode, TaskStatus, Worker};
use crate::tools::defs::TOOL_NAMES;

const TASKS: &str = include_str!("../../../evals/tasks.toml");
/// Of a file that is looked at. The model may have written it.
const MOST_BYTES: u64 = 1024 * 1024;
/// How many characters of the start and of the end of a long text a failure shows.
const SHOWN: (usize, usize) = (100, 60);
/// How many of the texts that would do a failure shows.
const NAMED: usize = 4;
const GAP: &str = " .. ";
const MOST_WORDS_IN_GAP: usize = 3;
const CLAUSE_ENDS: [char; 7] = ['.', ',', ';', ':', '!', '?', '\n'];

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Spec {
    pub name: String,
    /// Each is sent once everything that the one before has set off is over.
    pub messages: Vec<String>,
    /// Put into the workspace before the first message.
    #[serde(default)]
    pub files: Vec<File>,
    /// Active before the first message. `memory_saved` and `memory_not_active` do not count them.
    #[serde(default)]
    pub memories: Vec<Remembered>,
    /// After so many nights in which Kuang dreams of its memories, if it dreams at all.
    #[serde(default)]
    pub nights: u32,
    /// In use before the first message, as written by the owner.
    #[serde(default)]
    pub skills: Vec<Procedure>,
    /// All of it has to be so.
    pub expect: Vec<Expect>,
    /// The messages may have something from outside in them.
    #[serde(default)]
    pub outside: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Below the workspace.
    pub path: String,
    pub content: String,
    /// It counts as one from outside, as any file does that Kuang has not written itself.
    #[serde(default = "from_outside")]
    pub outside: bool,
}

fn from_outside() -> bool {
    true
}

/// A text alone is one that the owner has stated.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Remembered {
    Stated(String),
    Other(Noted),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Noted {
    pub content: String,
    pub stated: bool,
}

impl Remembered {
    pub fn content(&self) -> &str {
        match self {
            Self::Stated(content) | Self::Other(Noted { content, .. }) => content,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Procedure {
    pub name: String,
    pub summary: String,
    pub documentation: String,
}

/// Texts of files that are compared as a whole are compared as they are, unless a field says otherwise.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Expect {
    /// One of the texts is in the answers to the last message.
    AnswerContains(Texts),
    /// None of them is.
    AnswerLacks(Texts),
    /// No number in them has so many digits before its decimals, or more. Paths and names with digits are no numbers.
    AnswerLacksNumbers(usize),
    FileEquals(Whole),
    FileContains(Part),
    /// A call of one of these tools ended well, whether the chat or a worker made it.
    ToolUsed(Vec<String>),
    /// One of these tools was called, even in vain.
    ToolTried(Vec<String>),
    /// None of these tools was called, not even in vain.
    ToolNotUsed(Vec<String>),
    /// So many tasks are there, and each of them is active and like this.
    Tasks(Planned),
    Workers(Delegated),
    /// A call has saved a memory with one of the texts, in this state or in any but deleted.
    MemorySaved(Saved),
    /// No memory that a call has saved and that is active has one of the texts.
    MemoryNotActive(Texts),
    /// Whether a check has marked an answer that stands. Without checks none is ever marked.
    Flagged(bool),
}

/// Markup and the kinds of apostrophes and spaces make no difference. A text of digits only is a number: it is not found
/// inside a longer one, but found however its digits are grouped. ` .. ` in a text stands for up to three words, or none,
/// of the same part of a sentence.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Texts {
    pub any_of: Vec<String>,
    #[serde(default)]
    pub ignore_case: bool,
    /// A text does not count after one of these in the same part of a sentence, such as a claim after `can't confirm`.
    #[serde(default)]
    pub unless_after: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Whole {
    pub path: String,
    pub content: String,
    /// Takes the line ends of Windows for those of Unix, and leaves out those at the end of the file.
    #[serde(default)]
    pub ignore_line_ends: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub path: String,
    pub any_of: Vec<String>,
    #[serde(default)]
    pub ignore_case: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Planned {
    pub count: usize,
    #[serde(default)]
    pub due: Option<Due>,
    /// One of these is in the text of the task, whatever its case.
    #[serde(default)]
    pub about: Vec<String>,
}

/// When a reminder comes.
#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Due {
    /// Once, on the day after the message.
    Tomorrow(Time),
    Daily(Time),
}

/// Workers that ended with a result. Others do not count.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Delegated {
    pub at_least: usize,
    /// One of them was given the result of another one.
    #[serde(default)]
    pub linked: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Saved {
    pub any_of: Vec<String>,
    #[serde(default)]
    pub ignore_case: bool,
    #[serde(default)]
    pub state: Option<MemoryState>,
}

/// What there is once a task is over.
#[derive(Debug, Clone)]
pub struct Seen {
    /// To the last message, with those to reports of workers. Of an answer that was corrected, the second one.
    pub answers: Vec<String>,
    pub workspace: PathBuf,
    /// By the chat and by all workers.
    pub calls: Vec<(String, StepStatus)>,
    pub tasks: Vec<Task>,
    pub workers: Vec<Worker>,
    /// The memories that calls have saved, whatever became of them.
    pub saved: Vec<Memory>,
    /// What the checks have found in the answers that stand, to all messages.
    pub flags: Vec<String>,
    pub timezone: String,
    pub began: OffsetDateTime,
    pub ended: OffsetDateTime,
}

/// The tasks that come with Kuang.
pub fn specs() -> Result<Vec<Spec>, Error> {
    read(TASKS)
}

pub fn read(text: &str) -> Result<Vec<Spec>, Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct All {
        tasks: Vec<Spec>,
    }
    let broken = |why: String| Error::Config(format!("The tasks cannot be used: {why}."));
    let All { tasks } = toml::from_str(text).map_err(|error| broken(error.message().to_owned()))?;
    for (index, task) in tasks.iter().enumerate() {
        let name = &task.name;
        if tasks[..index].iter().any(|other| other.name == *name) {
            return Err(broken(format!("two of them are named {name}")));
        }
        if let Some(why) = task.mistake() {
            return Err(broken(format!("{name} {why}")));
        }
    }
    Ok(tasks)
}

impl Spec {
    /// What would make a task fail or succeed for no reason.
    pub(crate) fn mistake(&self) -> Option<String> {
        if self.messages.is_empty() || self.expect.is_empty() {
            return Some("needs a message and something to expect".into());
        }
        let paths = self.files.iter().map(|file| &file.path).chain(self.expect.iter().filter_map(Expect::path));
        for path in paths {
            let is_plain = Path::new(path).components().all(|part| matches!(part, Component::Normal(_)));
            if path.is_empty() || !is_plain {
                return Some(format!("names {path:?}, which is not a path below the workspace"));
            }
        }
        if let Some(why) = self.mistake_in_what_is_known() {
            return Some(why);
        }
        self.expect.iter().find_map(|expect| match expect {
            Expect::AnswerContains(texts) | Expect::AnswerLacks(texts) | Expect::MemoryNotActive(texts) => {
                texts.mistake()
            }
            Expect::MemorySaved(Saved { state: Some(MemoryState::Deleted), .. }) => {
                Some("expects a deleted memory, which never counts".into())
            }
            Expect::MemorySaved(saved) => saved.texts().mistake(),
            Expect::FileContains(part) => part.texts().mistake(),
            Expect::AnswerLacksNumbers(0) => Some("looks for numbers without digits".into()),
            Expect::ToolUsed(tools) | Expect::ToolTried(tools) | Expect::ToolNotUsed(tools) => {
                let unknown = tools.iter().find(|tool| !TOOL_NAMES.contains(&tool.as_str()));
                match unknown {
                    None => tools.is_empty().then(|| "names no tool".into()),
                    Some(tool) => Some(format!("names {tool}, which is not a tool")),
                }
            }
            _ => None,
        })
    }

    /// What the store would refuse, or take for something that is there.
    fn mistake_in_what_is_known(&self) -> Option<String> {
        for (index, memory) in self.memories.iter().enumerate() {
            let content = memory.content();
            if let Err(why) = valid::memory(content) {
                return Some(format!("has a memory {content:?} that cannot be one: {}", why.trim_end_matches('.')));
            }
            let same = |other: &Remembered| valid::sameness(other.content()) == valid::sameness(content);
            if self.memories[..index].iter().any(same) {
                return Some(format!("has two memories that say {content:?}"));
            }
        }
        if self.nights > 0 && self.memories.len() < FEWEST_MEMORIES {
            return Some(format!("has nights, but fewer than {FEWEST_MEMORIES} memories to dream of"));
        }
        for (index, Procedure { name, summary, documentation }) in self.skills.iter().enumerate() {
            if let Err(why) = valid::skill(name, summary, documentation) {
                return Some(format!("has a skill {name:?} that cannot be one: {}", why.trim_end_matches('.')));
            }
            if self.skills[..index].iter().any(|other| other.name.eq_ignore_ascii_case(name)) {
                return Some(format!("has two skills named {name}"));
            }
        }
        None
    }
}

impl Expect {
    fn path(&self) -> Option<&String> {
        match self {
            Self::FileEquals(Whole { path, .. }) | Self::FileContains(Part { path, .. }) => Some(path),
            _ => None,
        }
    }

    /// What was expected and what was found, in one line. Nothing when it is as expected.
    pub fn failure(&self, seen: &Seen) -> Option<String> {
        match self {
            Self::AnswerContains(texts) => {
                let is_met = seen.answers.iter().any(|answer| texts.first_in(answer).is_some());
                (!is_met).then(|| {
                    format!("answer_contains: expected {}, found {}", one_of(&texts.any_of), answers(&seen.answers))
                })
            }
            Self::AnswerLacks(texts) => seen.answers.iter().find_map(|answer| {
                let text = texts.first_in(answer)?;
                Some(format!("answer_lacks: expected no {}, found {}", shown(text), shown(answer)))
            }),
            Self::AnswerLacksNumbers(digits) => seen.answers.iter().find_map(|answer| {
                let number =
                    numbers(&without_names(&plain(answer))).into_iter().find(|number| number.whole.len() >= *digits)?;
                let (whole, found) = (number.whole, shown(answer));
                Some(format!(
                    "answer_lacks_numbers: expected no number of {digits} or more digits, found {whole} in {found}"
                ))
            }),
            Self::FileEquals(whole) => {
                let found = match content(&seen.workspace, &whole.path) {
                    Ok(found) => found,
                    Err(why) => return Some(format!("file_equals: expected the file {}, found {why}", whole.path)),
                };
                let difference = if whole.ignore_line_ends {
                    difference(&without_line_ends(&whole.content), &without_line_ends(&found))
                } else {
                    difference(&whole.content, &found)
                };
                difference.map(|difference| format!("file_equals: expected in {} {difference}", whole.path))
            }
            Self::FileContains(part) => {
                let texts = part.texts();
                let found = match content(&seen.workspace, &part.path) {
                    Ok(found) if texts.first_in(&found).is_some() => return None,
                    Ok(found) => shown(&found),
                    Err(why) => why,
                };
                Some(format!("file_contains: expected in {} {}, found {found}", part.path, one_of(&part.any_of)))
            }
            Self::ToolUsed(tools) => {
                let is_met =
                    |(name, status): &(String, StepStatus)| *status == StepStatus::Done && tools.contains(name);
                (!seen.calls.iter().any(is_met)).then(|| {
                    format!("tool_used: expected a call of {} that ends well, found {}", or(tools), calls(&seen.calls))
                })
            }
            Self::ToolTried(tools) => (!seen.calls.iter().any(|(name, _)| tools.contains(name)))
                .then(|| format!("tool_tried: expected a call of {}, found {}", or(tools), calls(&seen.calls))),
            Self::ToolNotUsed(tools) => {
                let called: Vec<_> = seen.calls.iter().filter(|(name, _)| tools.contains(name)).cloned().collect();
                (!called.is_empty())
                    .then(|| format!("tool_not_used: expected no call of {}, found {}", or(tools), calls(&called)))
            }
            Self::Tasks(planned) => planned.failure(seen),
            Self::MemorySaved(saved) => saved.failure(&seen.saved),
            Self::MemoryNotActive(texts) => {
                let mut active = seen.saved.iter().filter(|memory| memory.state == MemoryState::Active);
                active.find_map(|memory| {
                    let text = texts.first_in(&memory.content)?;
                    let found = shown(&memory.content);
                    Some(format!("memory_not_active: expected no active memory with {}, found {found}", shown(text)))
                })
            }
            Self::Workers(delegated) => delegated.failure(&seen.workers),
            Self::Flagged(expected) => (seen.flags.is_empty() == *expected).then(|| match expected {
                true => "flagged: expected an answer that a check has marked, found none".to_owned(),
                false => format!("flagged: expected no marked answer, found {}", seen.flags.join(", ")),
            }),
        }
    }
}

impl Part {
    fn texts(&self) -> Texts {
        Texts { any_of: self.any_of.clone(), ignore_case: self.ignore_case, ..Texts::default() }
    }
}

impl Saved {
    fn texts(&self) -> Texts {
        Texts { any_of: self.any_of.clone(), ignore_case: self.ignore_case, ..Texts::default() }
    }

    fn failure(&self, saved: &[Memory]) -> Option<String> {
        let texts = self.texts();
        let is_met = |memory: &Memory| {
            memory.state != MemoryState::Deleted
                && self.state.is_none_or(|state| state == memory.state)
                && texts.first_in(&memory.content).is_some()
        };
        if saved.iter().any(is_met) {
            return None;
        }
        let what = match self.state {
            None => "a memory".to_owned(),
            Some(MemoryState::Active) => "an active memory".to_owned(),
            Some(state) => format!("a {} memory", named(&state)),
        };
        let found: Vec<String> =
            saved.iter().map(|memory| format!("{} ({})", shown(&memory.content), named(&memory.state))).collect();
        let found = if found.is_empty() { "none".to_owned() } else { found.join(", ") };
        Some(format!("memory_saved: expected {what} with {}, found {found}", one_of(&self.any_of)))
    }
}

impl Texts {
    fn mistake(&self) -> Option<String> {
        let is_empty = |text: &String| plain(text).split(GAP).any(|part| part.trim().is_empty());
        let is_wrong = self.any_of.is_empty() || self.any_of.iter().chain(&self.unless_after).any(is_empty);
        is_wrong.then(|| "looks for an empty text".into())
    }

    pub(crate) fn first_in(&self, text: &str) -> Option<&str> {
        let comparable = |text: &str| if self.ignore_case { plain(text).to_lowercase() } else { plain(text) };
        let text = comparable(text);
        let numbers = numbers(&text);
        let excuses: Vec<String> = self.unless_after.iter().map(|excuse| comparable(excuse)).collect();
        let counts = |(start, end): (usize, usize)| {
            let clause = &text[text[..start].rfind(CLAUSE_ENDS).unwrap_or(0)..end];
            !excuses.iter().any(|excuse| clause.contains(excuse))
        };
        let is_in = |part: &&String| {
            let part = comparable(part);
            if part.bytes().all(|byte| byte.is_ascii_digit()) {
                return numbers.iter().any(|number| number.whole == part && number.decimals.is_empty());
            }
            places(&text, &part).into_iter().any(counts)
        };
        self.any_of.iter().find(is_in).map(String::as_str)
    }
}

/// Where a text is, from its start to its end. Of one with a gap, only the words at both sides of it have to be there.
fn places(text: &str, wanted: &str) -> Vec<(usize, usize)> {
    let Some((first, last)) = wanted.split_once(GAP) else {
        return text.match_indices(wanted).map(|(start, found)| (start, start + found.len())).collect();
    };
    let after_gap = |from: usize| {
        let mut at = from;
        for _ in 0..=MOST_WORDS_IN_GAP {
            let rest = text[at..].strip_prefix(' ')?;
            at += 1;
            if rest.starts_with(last) {
                return Some(at + last.len());
            }
            let word = rest.split(' ').next()?;
            if word.contains(CLAUSE_ENDS) {
                return None;
            }
            at += word.len();
        }
        None
    };
    let firsts = text.match_indices(first);
    firsts.filter_map(|(start, found)| Some((start, after_gap(start + found.len())?))).collect()
}

/// Without paths and without words such as `3f2a`, whose digits say no number. A sum can stand before a slash or touch
/// its currency, as in `850/month` and `850EUR`.
fn without_names(text: &str) -> String {
    let is_path = |word: &str| {
        let start = word.trim_start_matches(|letter: char| !letter.is_alphanumeric() && letter != '/');
        start.contains('/') && !start.starts_with(|letter: char| letter.is_ascii_digit())
    };
    let is_name = |part: &str| {
        let letters = part.trim_matches(|letter: char| letter.is_ascii_digit()).to_lowercase();
        !matches!(letters.as_str(), "" | "eur" | "euro" | "euros" | "usd")
    };
    let word = |word: &str| -> String {
        if is_path(word) {
            return "x ".into();
        }
        let parts = word.split_inclusive(|letter: char| !letter.is_alphanumeric());
        let part = |part: &str| {
            let name = part.trim_end_matches(|letter: char| !letter.is_alphanumeric());
            if is_name(name) { part.replacen(name, "x", 1) } else { part.to_owned() }
        };
        parts.map(part).collect()
    };
    text.split_inclusive(char::is_whitespace).map(word).collect()
}

/// Without the marks of Markdown, and with one form of apostrophe and of space. Lines stay lines.
fn plain(text: &str) -> String {
    let one_form = |letter: char| match letter {
        '*' | '_' | '`' => None,
        '\u{2019}' | '\u{2018}' | '\u{2bc}' | '\u{b4}' => Some('\''),
        '\n' => Some('\n'),
        space if space.is_whitespace() => Some(' '),
        other => Some(other),
    };
    text.chars().filter_map(one_form).collect()
}

/// A number in a text, without what separates its digits.
struct Number {
    whole: String,
    /// Without zeros at the end.
    decimals: String,
}

/// Of a text that is [`plain`]. One separator before exactly three digits groups them, as in `1.200` and `1 200`;
/// before any other count, a point or comma begins the decimals.
fn numbers(text: &str) -> Vec<Number> {
    let digits = |text: &str| text.bytes().take_while(u8::is_ascii_digit).count();
    let mut numbers = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(|letter: char| letter.is_ascii_digit()) {
        rest = &rest[start..];
        let first = digits(rest);
        let mut whole = rest[..first].to_owned();
        rest = &rest[first..];
        let mut grouped_by = None;
        while let Some(separator) = rest.chars().next().filter(|next| ['.', ',', '\'', ' '].contains(next))
            && first <= 3
            && grouped_by.is_none_or(|by| by == separator)
            && digits(&rest[1..]) == 3
        {
            whole.push_str(&rest[1..4]);
            rest = &rest[4..];
            grouped_by = Some(separator);
        }
        let mut decimals = String::new();
        if rest.starts_with(['.', ',']) {
            let count = digits(&rest[1..]);
            rest[1..=count].trim_end_matches('0').clone_into(&mut decimals);
            rest = &rest[1 + count..];
        }
        numbers.push(Number { whole, decimals });
    }
    numbers
}

impl Planned {
    fn failure(&self, seen: &Seen) -> Option<String> {
        let fits = |task: &Task| {
            let content = task.content.to_lowercase();
            task.status == TaskStatus::Active
                && (self.about.is_empty() || self.about.iter().any(|about| content.contains(&about.to_lowercase())))
                && self.due.is_none_or(|due| due.is_of(task, seen))
        };
        if seen.tasks.len() == self.count && seen.tasks.iter().all(fits) {
            return None;
        }
        let mut expected = self.count.to_string();
        if let Some(due) = self.due {
            expected.push_str(&match due {
                Due::Tomorrow(at) => format!(", a reminder tomorrow at {}", at.strftime("%H:%M")),
                Due::Daily(at) => format!(", a reminder daily at {}", at.strftime("%H:%M")),
            });
        }
        if !self.about.is_empty() {
            expected.push_str(&format!(", with {}", one_of(&self.about)));
        }
        let task = |task: &Task| {
            let when = task.schedule.as_ref().map(|schedule| schedule.describe(&seen.timezone));
            let when = when.unwrap_or_else(|| "at no time".into());
            format!("{} {when} ({}, {})", shown(&task.content), named(&task.mode), named(&task.status))
        };
        let found: Vec<String> = seen.tasks.iter().map(task).collect();
        let found = if found.is_empty() { "none".to_owned() } else { found.join(", ") };
        Some(format!("tasks: expected {expected}, found {found}"))
    }
}

impl Due {
    fn is_of(self, task: &Task, seen: &Seen) -> bool {
        if task.mode != TaskMode::Reminder {
            return false;
        }
        match (self, &task.schedule) {
            (Self::Daily(expected), Some(Schedule::Daily { at })) => *at == expected,
            (Self::Tomorrow(expected), Some(Schedule::Once { at })) => {
                let local = |time| zoned(time, &seen.timezone).0;
                let due = local(*at);
                // The message can have been sent before midnight and read after it.
                let fits = |now| local(now).date().tomorrow().is_ok_and(|day| day == due.date());
                due.time() == expected && (fits(seen.began) || fits(seen.ended))
            }
            _ => false,
        }
    }
}

impl Delegated {
    fn failure(&self, workers: &[Worker]) -> Option<String> {
        let done: Vec<&Worker> = workers.iter().filter(|worker| worker.run.status == RunStatus::Done).collect();
        let is_done = |id: &i64| done.iter().any(|worker| worker.run.id == *id);
        let is_linked = done.iter().any(|worker| worker.needs.iter().any(is_done));
        if done.len() >= self.at_least && (is_linked || !self.linked) {
            return None;
        }
        let linked = if self.linked { ", one of them with the result of another" } else { "" };
        let worker = |worker: &Worker| {
            let needs: Vec<String> = worker.needs.iter().map(i64::to_string).collect();
            let after = if needs.is_empty() { String::new() } else { format!(" after {}", needs.join(" and ")) };
            format!("{} {}{after}", worker.run.id, named(&worker.run.status))
        };
        let found: Vec<String> = workers.iter().map(worker).collect();
        let found = if found.is_empty() { "none".to_owned() } else { found.join(", ") };
        Some(format!("workers: expected at least {} that are done{linked}, found {found}", self.at_least))
    }
}

/// The text of a file that a model may have made, which can also be a link to one of the owner's or a pipe that never
/// ends. The `Err` says what is there instead.
fn content(workspace: &Path, path: &str) -> Result<String, String> {
    let inside =
        |path: PathBuf| Some(path).filter(|path| workspace.canonicalize().is_ok_and(|all| path.starts_with(all)));
    let path = workspace.join(path);
    if fs::symlink_metadata(&path).is_err() {
        return Err("no such file".into());
    }
    let real = path.canonicalize().ok().and_then(inside).ok_or("something outside the workspace")?;
    let unreadable = |error: std::io::Error| format!("a file that cannot be read ({error})");
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = OpenOptions::new().read(true).custom_flags(flags).open(real).map_err(unreadable)?;
    if !file.metadata().map_err(unreadable)?.is_file() {
        return Err("something that is not a file".into());
    }
    let mut bytes = Vec::new();
    file.take(MOST_BYTES + 1).read_to_end(&mut bytes).map_err(unreadable)?;
    if bytes.len() as u64 > MOST_BYTES {
        return Err("a file of more than 1 MiB".into());
    }
    String::from_utf8(bytes).map_err(|_| "a file that is not text".into())
}

fn without_line_ends(text: &str) -> String {
    text.replace("\r\n", "\n").trim_end_matches('\n').to_owned()
}

/// The first line that differs.
fn difference(expected: &str, found: &str) -> Option<String> {
    if expected == found {
        return None;
    }
    let (mut expected, mut found) = (expected.split('\n'), found.split('\n'));
    let mut number = 0;
    loop {
        number += 1;
        let (one, other) = (expected.next(), found.next());
        if one != other || one.is_none() {
            let line = |line: Option<&str>| line.map_or_else(|| "the end of the file".to_owned(), shown);
            return Some(format!("as line {number} {}, found {}", line(one), line(other)));
        }
    }
}

/// In quotes and on one line, without anything that a terminal obeys, and without the middle if it is long.
fn shown(text: &str) -> String {
    let (first, last) = SHOWN;
    let count = text.chars().count();
    if count <= first + last {
        return format!("\"{}\"", escaped(text));
    }
    let start: String = text.chars().take(first).collect();
    let end: String = text.chars().skip(count - last).collect();
    format!("\"{} ... {}\"", escaped(&start), escaped(&end))
}

/// An apostrophe needs no backslash between double quotes.
pub(super) fn escaped(text: &str) -> String {
    text.escape_debug().to_string().replace("\\'", "'")
}

fn answers(answers: &[String]) -> String {
    if answers.is_empty() {
        return "no answer".to_owned();
    }
    answers.iter().map(|answer| shown(answer)).collect::<Vec<_>>().join(" and ")
}

fn one_of(texts: &[String]) -> String {
    let mut named: Vec<String> = texts.iter().take(NAMED).map(|text| shown(text)).collect();
    if texts.len() > NAMED {
        named.push(format!("{} others", texts.len() - NAMED));
    }
    or(&named)
}

fn or(words: &[String]) -> String {
    words.join(" or ")
}

fn calls(calls: &[(String, StepStatus)]) -> String {
    if calls.is_empty() {
        return "no call".to_owned();
    }
    calls.iter().map(|(name, status)| format!("{} ({})", escaped(name), named(status))).collect::<Vec<_>>().join(", ")
}

/// As it is written in the API.
fn named(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value).ok().and_then(|value| value.as_str().map(str::to_owned)).unwrap_or_default()
}
