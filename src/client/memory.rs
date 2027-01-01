//! `kuang memory`.

use clap::Subcommand;
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::Error;
use super::config::Login;
use super::http::{About, Server};
use super::terminal::{Screen, aligned, local, one_line, safe_json};

#[derive(Subcommand)]
pub enum Action {
    /// List the active memories, the newest first.
    List {
        /// Only those that are older than this one.
        #[arg(long, value_name = "NUMBER")]
        before: Option<i64>,
    },
    /// Search the active memories and your earlier messages.
    Search { text: String },
    /// Add a memory, one fact as a sentence.
    Add { text: String },
    /// Delete an active memory.
    Delete { number: i64 },
    /// List the last changes of memories and skills.
    Changes {
        /// Only those that are older than this one.
        #[arg(long, value_name = "NUMBER")]
        before: Option<i64>,
    },
    /// Undo a change of a memory or a skill.
    Undo {
        /// Of the change, not of the memory.
        number: i64,
    },
}

#[derive(Deserialize)]
struct Memories {
    off: bool,
    memories: Vec<Memory>,
    older: bool,
}

#[derive(Deserialize)]
struct Memory {
    id: i64,
    content: String,
    source: String,
    outside: bool,
}

#[derive(Deserialize)]
struct Saved {
    memory: Memory,
    known: bool,
    change: Option<i64>,
}

#[derive(Deserialize)]
struct Found {
    memories: Vec<Memory>,
    messages: Vec<Message>,
    not_indexed: u32,
    timezone: String,
}

#[derive(Deserialize)]
struct Message {
    thread_name: String,
    speaker: String,
    passage: String,
    outside: bool,
    doubted: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

#[derive(Deserialize)]
struct Changes {
    changes: Vec<Change>,
    older: bool,
    timezone: String,
}

#[derive(Deserialize)]
pub(super) struct Change {
    id: i64,
    what: String,
    by: String,
    undoes: Option<i64>,
    undone_by: Option<i64>,
    #[serde(default)]
    contradiction: bool,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    items: Vec<Item>,
    merge: Option<Merge>,
}

#[derive(Deserialize)]
struct Item {
    /// An older server knows nothing of it.
    #[serde(default)]
    gone: bool,
    memory: Option<i64>,
    skill: Option<String>,
    version: Option<u32>,
    task: Option<i64>,
    before: Option<String>,
    text: Option<String>,
    source: Option<String>,
    outside: bool,
}

#[derive(Deserialize)]
struct Merge {
    change: i64,
    /// An older server knows nothing of it.
    #[serde(default)]
    contradiction: bool,
    memory: i64,
    instead_of: Vec<i64>,
}

pub(super) async fn memory(action: Option<Action>, json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let action = action.unwrap_or(Action::List { before: None });
    let answer = ask(&server, &action).await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    screen.print(&match action {
        Action::List { before } => listed(&server.understood(answer)?, before),
        Action::Search { .. } => found(&server.understood(answer)?),
        Action::Add { .. } => saved(&server.understood(answer)?),
        Action::Delete { number } => server.understood::<Change>(answer)?.done(&format!("Deleted memory {number}.")),
        Action::Changes { before } => changed(&server.understood(answer)?, before),
        Action::Undo { number } => server.understood::<Change>(answer)?.done(&format!("Change {number} is undone.")),
    })
}

async fn ask(server: &Server, action: &Action) -> Result<Value, Error> {
    let list = async |path: &str, before: Option<i64>| {
        let before = before.map(|before| before.to_string());
        let query: Vec<(&str, &str)> = before.iter().map(|before| ("before", before.as_str())).collect();
        server.learned(Method::GET, path, &query, None, About::All).await
    };
    let act = async |method: Method, number: i64, what: &str| {
        server.learned(method, &format!("/memories/{number}{what}"), &[], None, About::Memory(number)).await
    };
    match action {
        Action::List { before } => list("/memories", *before).await,
        Action::Changes { before } => list("/changes", *before).await,
        Action::Search { text } => server.learned(Method::GET, "/search", &[("q", text)], None, About::All).await,
        Action::Add { text } => {
            server.learned(Method::POST, "/memories", &[], Some(&json!({"content": text})), About::All).await
        }
        Action::Delete { number } => act(Method::DELETE, *number, "").await,
        Action::Undo { number } => {
            let path = format!("/changes/{number}/undo");
            server.learned(Method::POST, &path, &[], None, About::Change(*number)).await
        }
    }
}

fn listed(Memories { off, memories, older }: &Memories, before: Option<i64>) -> String {
    let mut text = if *off { "Memory is off in the configuration.\n\n".to_owned() } else { String::new() };
    if memories.is_empty() {
        text.push_str(if before.is_some() {
            "There are no older memories.\n"
        } else {
            "There are no active memories.\n"
        });
        return text;
    }
    text.push_str(&table(memories));
    if let Some(last) = memories.last().filter(|_| *older) {
        text.push_str(&format!("There are older ones; `kuang memory list --before {}` lists them.\n", last.id));
    }
    text
}

fn table(memories: &[Memory]) -> String {
    let mut rows = vec![["NUMBER", "FROM", "TEXT"].map(str::to_owned)];
    rows.extend(
        memories
            .iter()
            .map(|memory| [memory.id.to_string(), origin(&memory.source, memory.outside), one_line(&memory.content)]),
    );
    aligned(&rows)
}

/// Short, because it is a column of a table.
pub(super) fn origin(source: &str, outside: bool) -> String {
    let source = if source == "regulator" { "revision".to_owned() } else { one_line(source) };
    format!("{source}{}", if outside { ", outside text" } else { "" })
}

fn found(Found { memories, messages, not_indexed, timezone }: &Found) -> String {
    let mut parts = Vec::new();
    if !memories.is_empty() {
        parts.push(table(memories));
    }
    if !messages.is_empty() {
        let mut rows = vec![["WHEN", "CHAT", "FROM", "TEXT"].map(str::to_owned)];
        rows.extend(messages.iter().map(|message| {
            let doubted = if message.doubted { ", doubted by a check" } else { "" };
            let from = format!("{}{doubted}", origin(&message.speaker, message.outside));
            let when = one_line(&local(message.created_at, timezone));
            [when, one_line(&message.thread_name), from, one_line(&message.passage)]
        }));
        parts.push(aligned(&rows));
    }
    if parts.is_empty() {
        parts.push("Nothing found. Try other words.\n".to_owned());
    }
    match not_indexed {
        0 => {}
        1 => parts.push("1 message is not indexed yet, so it cannot be found.\n".to_owned()),
        count => parts.push(format!("{count} messages are not indexed yet, so they cannot be found.\n")),
    }
    parts.join("\n")
}

fn saved(Saved { memory, known, change }: &Saved) -> String {
    let id = memory.id;
    match change {
        _ if *known => format!("Memory {id} says that already.\n"),
        Some(change) => format!("Saved as memory {id}. {}\n", way_back(*change)),
        None => format!("Saved as memory {id}.\n"),
    }
}

fn way_back(change: i64) -> String {
    format!("`kuang memory undo {change}` takes that back.")
}

impl Change {
    /// What was done, and how to take it back.
    pub(super) fn done(&self, what: &str) -> String {
        let mut text = format!("{what} {}\n", way_back(self.id));
        if let Some(Merge { change, memory, instead_of, contradiction }) = &self.merge {
            let others: Vec<String> = instead_of.iter().map(|id| format!("memory {id}")).collect();
            let (others, are) = (others.join(" and "), if instead_of.len() == 1 { "is" } else { "are" });
            let (why, back) = match contradiction {
                true => ("contradicts it and ", "both back"),
                false => ("", "back what was there before the merge"),
            };
            text.push_str(&format!(
                "Memory {memory} had taken the place of {others}, which {why}{are} not in use either; that and then \
                 `kuang memory undo {change}` bring {back}.\n"
            ));
        }
        text
    }

    fn row(&self, timezone: &str) -> [String; 5] {
        let what = match self.undoes {
            Some(undone) => format!("change {undone} undone"),
            None if self.what == "approved" && self.by == "update" => "put in use".to_owned(),
            None if self.contradiction => "contradiction resolved".to_owned(),
            None => one_line(&self.what),
        };
        let undone = self.undone_by.map(|by| format!(", undone by {by}")).unwrap_or_default();
        let about: Vec<String> = self.items.iter().map(Item::named).collect();
        let when = one_line(&local(self.created_at, timezone));
        [self.id.to_string(), when, format!("{what}{undone}"), one_line(&self.by), about.join("; ")]
    }
}

impl Item {
    fn named(&self) -> String {
        let name = match self {
            Self { memory: Some(memory), .. } => format!("memory {memory}"),
            Self { task: Some(task), .. } => format!("task {task}"),
            Self { skill: Some(skill), version: Some(version), .. } => format!("version {version} of {skill}"),
            Self { skill: Some(skill), .. } => format!("skill {skill}"),
            // Its name was deleted with it.
            Self { gone: true, .. } => "a skill".to_owned(),
            _ => "how strict saving is".to_owned(),
        };
        if self.gone {
            return format!("{name}: deleted for good");
        }
        let from = self.source.as_ref().filter(|_| self.outside).map(|source| format!(" ({})", origin(source, true)));
        let text = self.text.as_ref().map(|text| format!(": {text}")).unwrap_or_default();
        let before = self.before.as_ref().map(|before| format!(" (before: {before})")).unwrap_or_default();
        one_line(&format!("{name}{}{text}{before}", from.unwrap_or_default()))
    }
}

fn changed(Changes { changes, older, timezone }: &Changes, before: Option<i64>) -> String {
    let Some(last) = changes.last() else {
        return if before.is_some() { "There are no older changes.\n" } else { "There are no changes.\n" }.to_owned();
    };
    let mut rows = vec![["NUMBER", "WHEN", "WHAT", "BY", "TEXT"].map(str::to_owned)];
    rows.extend(changes.iter().map(|change| change.row(timezone)));
    let mut text = aligned(&rows);
    if *older {
        text.push_str(&format!("There are older ones; `kuang memory changes --before {}` lists them.\n", last.id));
    }
    text
}
