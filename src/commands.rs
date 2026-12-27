//! The slash commands that every interface understands.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    New,
    Compact,
    Status,
    Good,
    Bad,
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

pub const LIST: &str = "\
/new: start an empty conversation in this thread
/compact: summarise the older part of the conversation
/status: show the version, the model servers and the context
/good: say that the last answer was right
/bad: say that the last answer was wrong
/commands: show this list";

const UNKNOWN: &str = "Unknown command. /commands lists them.";

pub fn parse(text: &str) -> Input {
    let mut words = text.split_whitespace();
    let Some(name) = words.next().and_then(|word| word.strip_prefix('/')) else { return Input::Message };
    // A path, such as /etc/hosts.
    if name.contains('/') {
        return Input::Message;
    }
    let name = name.to_lowercase();
    let command = match name.as_str() {
        "new" => Command::New,
        "compact" => Command::Compact,
        "status" => Command::Status,
        "good" => Command::Good,
        "bad" => Command::Bad,
        "commands" => Command::Commands,
        _ => return Input::Refused(UNKNOWN.to_owned()),
    };
    // Not left out in silence, because it may be a message that the user wants answered.
    if words.next().is_some() {
        return Input::Refused(format!("Send /{name} on its own, without any text after it."));
    }
    Input::Command(command)
}
