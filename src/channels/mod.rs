//! What Kuang and a messenger hand to each other.

pub mod check;
pub mod courier;
pub mod format;
pub mod inbox;
#[cfg(feature = "matrix")]
pub mod matrix;
pub mod running;
pub mod signal;
mod typing;

use std::collections::HashMap;
use std::fs::{DirBuilder, Permissions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::ToSchema;

use crate::commands::{self, Command, Input};
use crate::error::Error;
use crate::service::Service;
use crate::store::{Chat, Store};

/// How many chats each loop works for at the same time.
const ABREAST: usize = 8;
/// How many of these only the owner's chats can take.
const FOR_OWNER: usize = 2;
/// What has failed as often because of an error of Kuang itself is given up, so that the chat goes on. With the pauses
/// of [`Lanes`](crate::background::looping::Lanes) that takes half a minute.
const MOST_FAILURES: u32 = 5;
/// For what is only a courtesy, such as a receipt.
const COURTESY: Duration = Duration::from_secs(5);
/// How long a loop that has to stop lets go on what is under way.
const PATIENCE: Duration = Duration::from_secs(5);

/// A messenger. What it has received it gives to [`Service::arrived`]; the rest it is asked for here. Everything that is
/// asked can be dropped at any moment.
pub trait Channel: Send + Sync {
    fn name(&self) -> ChannelName;

    /// The Markdown cut into pieces, each short enough for one message. The same text always gives the same pieces,
    /// because after a stop only those that have not gone are sent.
    fn parts(&self, markdown: &str) -> Vec<String>;

    /// Who can read in the chat now. [`SendError::Never`] if nobody there is in a list any more, and for a room with
    /// others that is missing from `groups`.
    fn readers<'a>(&'a self, chat: &'a Chat) -> BoxFuture<'a, Result<ChatKind, SendError>>;

    /// Once this is done, the part is with the server of the messenger. A `key` that comes a second time is the same
    /// part, sent again because nobody knows whether it has gone. Gives the messenger's own id of the message, if it has
    /// said one.
    fn send<'a>(
        &'a self,
        chat: &'a Chat,
        key: &'a str,
        what: Part<'a>,
    ) -> BoxFuture<'a, Result<Option<String>, SendError>>;

    /// The bytes of what has come with a message. An error if there are more than `most`.
    fn fetch<'a>(&'a self, media: &'a Media, most: u64) -> BoxFuture<'a, Result<Vec<u8>, SendError>>;

    /// Kuang has dealt with the message that this came with, so nothing fetches it any more.
    fn forget<'a>(&'a self, _media: &'a Media) -> BoxFuture<'a, ()> {
        std::future::ready(()).boxed()
    }

    /// Asked for again every few seconds while it is on.
    fn typing<'a>(&'a self, chat: &'a Chat, on: bool) -> BoxFuture<'a, ()>;

    /// Kuang has dealt with this message.
    fn read<'a>(&'a self, chat: &'a Chat, event: &'a str, sender: &'a str) -> BoxFuture<'a, ()>;

    fn state(&self) -> State;

    /// Where the owner has to confirm something in the browser. Kuang goes on by itself after that.
    fn confirm_at(&self) -> Option<String> {
        None
    }

    /// Nothing while it is not known.
    fn is_encrypted(&self, _address: &str) -> Option<bool> {
        None
    }

    /// Nothing for a messenger whose devices are not verified here.
    fn verification(&self) -> Option<Verification> {
        None
    }

    /// What the owner says of the emoji of [`Checking::id`]. The error is a sentence for the owner. It must not be
    /// dropped before it is done.
    fn answer_verification(&self, _id: i64, _matches: bool) -> BoxFuture<'_, Result<(), String>> {
        std::future::ready(Err(NOT_UNDER_WAY.to_owned())).boxed()
    }
}

pub(crate) const NOT_UNDER_WAY: &str =
    "This verification is no longer under way. If you still want to verify Kuang, start it again in your client.";

/// Which addresses of the owner are verified, and what is under way for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verification {
    pub people: Vec<(String, Trust)>,
    /// The latest of each person, also once it has ended.
    pub latest: Vec<Checking>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Trust {
    /// Every device of the address is answered.
    Unverified,
    /// Only devices that the owner has signed are answered, and only in encrypted chats.
    Verified,
    /// The address or Kuang has other keys than those that were verified, so it is not answered.
    Changed,
}

/// A verification that the owner's client has started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checking {
    /// Another one for each row of emoji, so that nobody can confirm one that they have not seen.
    pub id: i64,
    pub person: String,
    pub device: Option<String>,
    pub stage: Stage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    /// The two devices are still agreeing on the emoji.
    Agreeing,
    /// The owner has to say whether both sides show these.
    Comparing(Vec<Emoji>),
    /// The owner has confirmed it here, and the client has not yet.
    Confirmed,
    Verified,
    /// Nothing was verified, for this reason.
    Ended(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
pub struct Emoji {
    pub symbol: &'static str,
    pub name: &'static str,
}

impl Stage {
    pub fn is_over(&self) -> bool {
        matches!(self, Self::Verified | Self::Ended(_))
    }
}

/// What one message holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part<'a> {
    /// One of the pieces that [`Channel::parts`] has given.
    Text(&'a str),
    File {
        name: &'a str,
        mime: &'a str,
        bytes: &'a [u8],
        caption: &'a str,
    },
}

/// Why something could not be sent or fetched. The reason is a whole sentence, which only the owner is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendError {
    /// It may work another time, but not before `after` if the server has said so.
    Later {
        after: Option<Duration>,
        reason: String,
    },
    Never(String),
}

/// How a messenger is, for the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Starting,
    Connected {
        since: OffsetDateTime,
        /// What the owner may want to do although everything works.
        hint: Option<String>,
    },
    /// What is wrong and what helps.
    Failing(String),
}

/// How often in a row the first thing that waits for each chat has failed. What comes after it begins anew.
#[derive(Clone, Default)]
struct Attempts(Arc<Mutex<HashMap<i64, (i64, u32)>>>);

impl Attempts {
    /// Notes that it has failed once more, and says whether that is often enough to give it up.
    fn are_over(&self, chat: i64, item: i64) -> bool {
        let mut all = lock(&self.0);
        let (last, count) = all.entry(chat).or_insert((item, 0));
        (*last, *count) = (item, if *last == item { *count + 1 } else { 1 });
        *count >= MOST_FAILURES
    }

    fn forget(&self, chat: i64) {
        lock(&self.0).remove(&chat);
    }
}

/// How the connection of a channel is.
#[derive(Default)]
enum Phase {
    #[default]
    Starting,
    Connected(OffsetDateTime),
    /// It stays until something has worked, or the page would mostly say that it is starting.
    Down(String),
}

impl Phase {
    /// Since when there is a connection, or the state if there is none.
    fn since(&self) -> Result<OffsetDateTime, State> {
        match self {
            Self::Starting => Err(State::Starting),
            Self::Down(sentence) => Err(State::Failing(sentence.clone())),
            Self::Connected(since) => Ok(*since),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes the folder of a channel. Also when it was there before with other permissions.
fn keep_private(folder: &Path) -> io::Result<()> {
    match DirBuilder::new().recursive(true).mode(0o700).create(folder) {
        Err(error) if error.kind() != ErrorKind::AlreadyExists => Err(error),
        _ => std::fs::set_permissions(folder, Permissions::from_mode(0o700)),
    }
}

fn too_slow<T>() -> Result<T, SendError> {
    Err(SendError::Later { after: None, reason: "The messenger does not answer in time.".to_owned() })
}

/// What the loops work with.
#[derive(Clone)]
pub struct ChannelParts {
    pub service: Service,
    /// Those that are configured. What waits for another one goes on waiting.
    pub channels: Vec<Arc<dyn Channel>>,
}

impl ChannelParts {
    fn store(&self) -> &Store {
        &self.service.parts().store
    }

    /// Whether somebody in the lists is still there, as far as the configuration says. The lists of a running server do
    /// not change, but what waits may be from before its start.
    async fn is_listed(&self, chat: &Chat) -> Result<bool, Error> {
        self.service.is_listed(chat).await
    }

    fn channel(&self, name: ChannelName) -> Option<&Arc<dyn Channel>> {
        self.channels.iter().find(|channel| channel.name() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ChannelName {
    Matrix,
    Signal,
}

/// Who can read in a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    /// Nobody but the owner.
    Owner,
    Guest,
    Group,
}

impl ChatKind {
    /// Whether what is meant for a chat of this kind can be sent to one that `now` has these readers.
    fn allows(self, now: Self) -> bool {
        match self {
            Self::Owner => now == Self::Owner,
            Self::Guest => now != Self::Group,
            Self::Group => true,
        }
    }
}

/// A message as the messenger gave it. It is saved in this form, so a change of it concerns what waits in `received`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Arrived {
    /// The messenger's own id of it.
    pub event: String,
    pub address: String,
    pub chat_name: String,
    /// As the lists of the configuration have it, if the messenger knows the person by more than one name.
    pub sender: String,
    pub kind: ChatKind,
    pub text: String,
    /// What it answers.
    pub quoted: Option<Quoted>,
    /// The text is somebody else's, which the sender only passes on. What came with it is that anyway.
    pub forwarded: bool,
    pub media: Vec<Media>,
    /// It is no message, but this about one.
    #[serde(default)]
    pub reaction: Option<Reaction>,
    #[serde(with = "time::serde::rfc3339")]
    pub sent_at: OffsetDateTime,
}

/// What a thumb says of a message of Kuang.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reaction {
    /// `to` is what [`Channel::send`] gave for the message.
    Given { to: String, up: bool },
    /// No thumb of the sender is left at the message. So Signal says it.
    Taken { to: String },
    /// The reaction that arrived as this event is gone. So Matrix says it.
    Undone { event: String },
}

impl Reaction {
    /// Whether the emoji is a thumb up or down, in whatever colour. Nothing for every other one.
    fn thumb(emoji: &str) -> Option<bool> {
        let is_shade = |c: &char| matches!(c, '\u{fe0e}' | '\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}');
        match emoji.trim().chars().filter(|c| !is_shade(c)).collect::<String>().as_str() {
            "👍" => Some(true),
            "👎" => Some(false),
            _ => None,
        }
    }
}

impl Arrived {
    /// Whether it can take long until something is done with it, so that some commands do not wait for that.
    pub(crate) fn takes_long(&self) -> bool {
        !self.media.is_empty() || self.is_compaction()
    }

    pub(crate) fn is_compaction(&self) -> bool {
        !self.forwarded && commands::parse(&self.text) == Input::Command(Command::Compact)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quoted {
    /// Without the signs that a messenger puts before its lines.
    pub text: String,
    pub by: Author,
}

/// Who has written what is quoted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Author {
    /// Whoever quotes it, and in the owner's chat every address of the owner.
    User,
    Kuang,
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub kind: MediaKind,
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    /// How long a recording is, if the messenger says so. Only what its sender has said, like the rest.
    #[serde(default)]
    pub seconds: Option<u64>,
    /// Where the channel gets it from, in a form that only the channel knows.
    pub source: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Voice,
    File,
}

/// What is sent. It is saved in this form, so a change of it concerns what waits in `outbox`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Parcel {
    Text { markdown: String },
    File { file: i64, caption: String },
}

impl State {
    /// Whether messages that were sent can be missing. It takes a moment to fetch what came while there was no connection.
    pub(crate) fn is_behind(&self, now: OffsetDateTime) -> bool {
        const FETCHED: time::Duration = time::Duration::minutes(5);
        !matches!(self, Self::Connected { since, .. } if now - *since >= FETCHED)
    }

    /// For the status, which has no room for more.
    pub fn in_words(&self) -> String {
        match self {
            Self::Starting => "starting".to_owned(),
            Self::Connected { hint: None, .. } => "connected".to_owned(),
            Self::Connected { hint: Some(hint), .. } => format!("connected. {hint}"),
            Self::Failing(sentence) => format!("does not work. {sentence}"),
        }
    }
}

impl ChannelName {
    pub fn title(self) -> &'static str {
        match self {
            Self::Matrix => "Matrix",
            Self::Signal => "Signal",
        }
    }
}
