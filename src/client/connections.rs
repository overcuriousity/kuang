//! `kuang connections`.

use std::fmt::Write;

use serde::Deserialize;
use time::OffsetDateTime;

use super::Error;
use super::config::Login;
use super::http::Server;
use super::terminal::{Screen, aligned, local, one_line, safe_json};

#[derive(Deserialize)]
struct Connections {
    messengers: Vec<Messenger>,
    failed: Vec<Failed>,
    all_failed: u32,
    /// Of the server.
    timezone: String,
}

#[derive(Deserialize)]
struct Messenger {
    name: String,
    state: String,
    #[serde(with = "time::serde::rfc3339::option")]
    connected_since: Option<OffsetDateTime>,
    about: Option<String>,
    confirm_at: Option<String>,
    people: Vec<Person>,
    verifications: Vec<Verification>,
    chats: Vec<Chat>,
}

#[derive(Deserialize)]
struct Person {
    address: String,
    trust: String,
}

#[derive(Deserialize)]
struct Verification {
    person: String,
    stage: String,
    emoji: Vec<Emoji>,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct Emoji {
    symbol: String,
    name: String,
}

#[derive(Deserialize)]
struct Chat {
    name: String,
    kind: String,
    encrypted: Option<bool>,
    waiting: u32,
    waits_for: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    next_at: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct Failed {
    id: i64,
    chat: String,
    kind: String,
    text: Option<String>,
    reason: String,
    #[serde(with = "time::serde::rfc3339::option")]
    failed_at: Option<OffsetDateTime>,
}

pub(super) async fn connections(json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let answer = server.connections().await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    let connections: Connections = server.understood(answer)?;
    let page = format!("{}/connections", server.name());
    screen.print(&shown(&connections, &page))
}

fn shown(connections: &Connections, page: &str) -> String {
    let Connections { messengers, failed, all_failed, timezone } = connections;
    let mut text = String::new();
    for messenger in messengers {
        text.push_str(&about(messenger, timezone, page));
    }
    let chats: Vec<&Chat> = messengers.iter().flat_map(|messenger| &messenger.chats).collect();
    if !chats.is_empty() {
        let mut rows = vec![["WITH", "ENCRYPTED", "WAITING", "CHAT"].map(str::to_owned)];
        rows.extend(chats.into_iter().map(|chat| {
            let encrypted = chat.encrypted.map_or("-", |encrypted| if encrypted { "yes" } else { "no" });
            let reason = chat.waits_for.as_ref().map(|reason| format!(". {reason}")).unwrap_or_default();
            let next = chat.next_at.map(|next| format!(" Next attempt: {}.", local(next, timezone)));
            let name = format!("{}{reason}{}", chat.name, next.unwrap_or_default());
            [one_line(&chat.kind), encrypted.to_owned(), chat.waiting.to_string(), one_line(&name)]
        }));
        _ = write!(text, "\n{}", aligned(&rows));
    }
    if !failed.is_empty() {
        let mut rows = vec![["NOT SENT", "KIND", "GIVEN UP", "CHAT, REASON AND TEXT"].map(str::to_owned)];
        rows.extend(failed.iter().map(|failed| {
            let when = failed.failed_at.map_or_else(|| "-".to_owned(), |when| local(when, timezone));
            let what = failed.text.as_ref().map(|text| format!(" Text: {text}")).unwrap_or_default();
            let last = format!("{}. {}{what}", failed.chat, failed.reason);
            [failed.id.to_string(), one_line(&failed.kind), one_line(&when), one_line(&last)]
        }));
        _ = write!(text, "\n{}", aligned(&rows));
        if *all_failed as usize > failed.len() {
            _ = writeln!(text, "There are {all_failed} in all.");
        }
        _ = writeln!(text, "Send them again or discard them at {page}");
    }
    text
}

/// Of a messenger, as people write it.
pub(super) fn title(name: &str) -> &str {
    match name {
        "matrix" => "Matrix",
        "signal" => "Signal",
        name => name,
    }
}

pub(super) fn state_in_words(state: &str) -> &str {
    if state == "failing" { "does not work" } else { state }
}

fn about(messenger: &Messenger, timezone: &str, page: &str) -> String {
    let name = one_line(title(&messenger.name));
    let state = match messenger.connected_since {
        Some(since) => format!("connected since {}", local(since, timezone)),
        None => one_line(state_in_words(&messenger.state)),
    };
    let mut lines = vec![format!("{name}: {state}")];
    lines.extend(messenger.about.as_deref().map(one_line));
    lines.extend(messenger.confirm_at.as_deref().map(|address| format!("Confirm it at {}", one_line(address))));
    for Person { address, trust } in &messenger.people {
        let trust = match trust.as_str() {
            "verified" => {
                "verified, so in encrypted chats only devices that you have signed are answered, and in others every \
                           device"
                    .to_owned()
            }
            "unverified" => "not verified, so every device is answered".to_owned(),
            "changed" => {
                "the keys of this account or of Kuang are not those that you have verified, so it is not answered in \
                          encrypted chats"
                    .to_owned()
            }
            trust => one_line(trust),
        };
        lines.push(format!("{}: {trust}", one_line(address)));
    }
    for verification in &messenger.verifications {
        let person = one_line(&verification.person);
        let emoji = verification.emoji.iter().map(|one| format!("{} {}", one_line(&one.symbol), one_line(&one.name)));
        let emoji = emoji.collect::<Vec<_>>().join(", ");
        lines.push(match (verification.stage.as_str(), &verification.reason) {
            ("comparing", _) => format!("Verification by {person}: {emoji}. Say whether they match at {page}"),
            ("agreeing", _) => format!("Verification by {person}: the emoji are on their way"),
            ("confirmed", _) => format!("Verification by {person}: confirmed here, but not in the client yet"),
            ("verified", _) => format!("Verification by {person}: done"),
            (_, Some(reason)) => format!("Verification by {person}: {}", one_line(reason)),
            (stage, None) => format!("Verification by {person}: {}", one_line(stage)),
        });
    }
    lines.join("\n  ") + "\n"
}
