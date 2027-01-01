//! The slash commands that every interface understands.

use crate::store::Which;

/// What follows the name of those that take something is read once it is known who may use them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    New,
    Stop,
    Compact,
    Status,
    Good,
    Bad,
    Allow(String),
    Deny(String),
    Tasks(String),
    Workers(String),
    Set(String),
    Memory(String),
    Loops(String),
    RebuildIndex(String),
    Restart(String),
    Commands,
}

/// What a text for a thread is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    Message,
    Command(Command),
    /// Meant as a command but not one; the sentence says what to do.
    Refused(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskAction {
    Pause,
    Resume,
    Complete,
    Delete,
}

/// For the owner, and for a guest if there is something in it for one.
const LIST: [(&str, Option<&str>); 16] = {
    const fn same(line: &str) -> (&str, Option<&str>) {
        (line, Some(line))
    }
    [
        (
            "/new: start an empty conversation in this thread and end the workers of the old one",
            Some("/new: start an empty conversation in this thread"),
        ),
        same("/stop: stop the answer that is under way"),
        same("/compact: summarise the older part of the conversation"),
        same("/status: show the version, the model servers and the context"),
        same("/good: say that the last answer was right"),
        same("/bad: say that the last answer was wrong"),
        ("/allow: allow a call that waits for you, by its number, such as /allow 38", None),
        ("/deny: decline a call that waits for you, by its number, such as /deny 38", None),
        (
            "/tasks: list the tasks of this thread; /tasks pause 7 changes one, also with resume, complete or delete",
            None,
        ),
        (
            "/workers: list the workers of this thread; /workers cancel 12 stops one, /workers cancel all every one",
            None,
        ),
        (
            "/set: list the settings of this thread; /set lite on changes one, /set lite default takes it back",
            Some("/set: show the language that /new greets in; /set language de changes it"),
        ),
        ("/memory: say how many memories and skills there are and whether search by meaning works", None),
        ("/loops: show what Kuang measures of its own work and what it has changed by that", None),
        ("/rebuild-index: make the search index of memories, skills and messages again", None),
        ("/restart: restart the server", None),
        same("/commands: show this list"),
    ]
};

const UNKNOWN: &str = "Unknown command. /commands lists them.";
const TASKS: &str = "Send /tasks on its own, or with pause, resume, complete or delete and the number of a task, such \
as /tasks pause 7.";
const WORKERS: &str = "Send /workers on its own, or with cancel and the number of a worker or all, such as /workers \
cancel 12.";

pub fn list(owner: bool) -> String {
    let lines = LIST.iter().filter_map(|(of_owner, of_guest)| if owner { Some(*of_owner) } else { *of_guest });
    lines.collect::<Vec<_>>().join("\n")
}

pub fn parse(text: &str) -> Input {
    let text = text.trim();
    let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let Some(name) = name.strip_prefix('/') else { return Input::Message };
    // A path, such as /etc/hosts.
    if name.contains('/') {
        return Input::Message;
    }
    let (name, rest) = (name.to_lowercase(), rest.trim());
    let command = match name.as_str() {
        "allow" => return Input::Command(Command::Allow(rest.to_owned())),
        "deny" => return Input::Command(Command::Deny(rest.to_owned())),
        "tasks" => return Input::Command(Command::Tasks(rest.to_owned())),
        "workers" => return Input::Command(Command::Workers(rest.to_owned())),
        "set" => return Input::Command(Command::Set(rest.to_owned())),
        "memory" => return Input::Command(Command::Memory(rest.to_owned())),
        "loops" => return Input::Command(Command::Loops(rest.to_owned())),
        "rebuild-index" => return Input::Command(Command::RebuildIndex(rest.to_owned())),
        "restart" => return Input::Command(Command::Restart(rest.to_owned())),
        "new" => Command::New,
        "stop" => Command::Stop,
        "compact" => Command::Compact,
        "status" => Command::Status,
        "good" => Command::Good,
        "bad" => Command::Bad,
        "commands" => Command::Commands,
        _ => return Input::Refused(UNKNOWN.to_owned()),
    };
    // Not left out in silence, because it may be a message that the user wants answered.
    if !rest.is_empty() {
        return Input::Refused(alone(&name));
    }
    Input::Command(command)
}

/// Whether the text is a command that does not wait for the messages before it while one of these is prepared: what it is
/// about goes on meanwhile.
pub fn overtakes(text: &str) -> bool {
    matches!(parse(text), Input::Command(Command::Stop | Command::Allow(_) | Command::Deny(_)))
}

/// The refusal of text after a command that takes none.
pub fn alone(name: &str) -> String {
    format!("Send /{name} on its own, without any text after it.")
}

/// What follows `/tasks`; nothing for the list.
pub fn task_action(text: &str) -> Result<Option<(TaskAction, i64)>, String> {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    let (action, number) = match &words[..] {
        [] => return Ok(None),
        [action, number] => (action, number),
        _ => return Err(TASKS.into()),
    };
    let action = match action.as_str() {
        "pause" => TaskAction::Pause,
        "resume" => TaskAction::Resume,
        "complete" => TaskAction::Complete,
        "delete" => TaskAction::Delete,
        _ => return Err(TASKS.into()),
    };
    Ok(Some((action, id(number).ok_or(TASKS)?)))
}

/// What follows `/allow` or `/deny`, which is the number of a call.
pub fn call(name: &str, text: &str) -> Result<i64, String> {
    id(text).ok_or_else(|| format!("Send /{name} with the number of the call, such as /{name} 38."))
}

/// What follows `/workers`: those to cancel, or nothing for the list.
pub fn workers_to_cancel(text: &str) -> Result<Option<Which>, String> {
    let words: Vec<String> = text.split_whitespace().map(str::to_lowercase).collect();
    match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => Ok(None),
        ["cancel", "all"] => Ok(Some(Which::All)),
        ["cancel", number] => Ok(Some(Which::One(id(number).ok_or(WORKERS)?))),
        _ => Err(WORKERS.into()),
    }
}

fn id(text: &str) -> Option<i64> {
    text.parse().ok().filter(|id| *id > 0)
}
