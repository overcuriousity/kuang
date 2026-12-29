//! What Kuang and a messenger hand to each other.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, sqlx::Type, Serialize, Deserialize)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ChannelName {
    Matrix,
    Signal,
}

/// Who can read in a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, Deserialize)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum ChatKind {
    /// Nobody but the owner.
    Owner,
    Guest,
    Group,
}

/// A message as the messenger gave it. It is saved in this form, so a change of it concerns what waits in `received`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Arrived {
    /// The messenger's own id of it.
    pub event: String,
    pub address: String,
    pub chat_name: String,
    pub sender: String,
    pub kind: ChatKind,
    pub text: String,
    pub quoted: Option<String>,
    pub media: Vec<Media>,
    #[serde(with = "time::serde::rfc3339")]
    pub sent_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Media {
    pub kind: MediaKind,
    pub name: String,
    pub mime: String,
    pub bytes: u64,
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

impl ChannelName {
    pub fn title(self) -> &'static str {
        match self {
            Self::Matrix => "Matrix",
            Self::Signal => "Signal",
        }
    }
}
