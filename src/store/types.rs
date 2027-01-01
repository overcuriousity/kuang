use std::borrow::Cow;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::{Flag, KeptFile};

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Web,
    Terminal,
    /// Hidden: only the page of its run shows what is in it.
    Worker,
    Matrix,
    Signal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(rename_all = "snake_case")]
pub enum RunKind {
    Chat,
    Worker,
    Notice,
    Nightly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// Not released yet, so nothing may start it.
    Held,
    Queued,
    Running,
    Waiting,
    Done,
    Failed,
    Cancelled,
    /// Never started, and never will.
    Skipped,
}

impl RunStatus {
    pub fn has_ended(self) -> bool {
        match self {
            Self::Held | Self::Queued | Self::Running | Self::Waiting => false,
            Self::Done | Self::Failed | Self::Cancelled | Self::Skipped => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Met,
    NotMet,
    Blocked,
    Unknown,
}

/// Whose word a verdict is. The first one has the most authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum VerdictSource {
    Owner,
    /// Code could compare the result with what was asked for.
    Code,
    /// What the owner wrote next says it.
    FollowUp,
    Model,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    Model,
    Tool,
    Check,
    Compaction,
    Translation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Waiting,
    Approved,
    Started,
    Done,
    Failed,
    Unknown,
}

/// Whether a call with this end was carried out. `outside` says whether its output has content from outside.
pub(crate) fn has_run(tool: &str, status: StepStatus, outside: bool) -> bool {
    // A command that fails is one that ran if there is output of it, which is always from outside.
    status == StepStatus::Done || tool == "execute_shell" && status == StepStatus::Failed && outside
}

/// As [`has_run`], and also when nobody knows.
pub(crate) fn may_have_run(tool: &str, status: StepStatus, outside: bool) -> bool {
    status == StepStatus::Unknown || has_run(tool, status, outside)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type, Serialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u32,
    pub output: u32,
}

#[derive(Debug, Clone)]
pub struct Thread {
    pub id: i64,
    pub user_id: i64,
    pub name: String,
    pub origin: Origin,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// What came of a word of the user about the last answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rating {
    Noted,
    /// No answer is there yet.
    Nothing,
    /// A notice came last, which is no answer.
    Notice,
}

#[derive(Debug, Clone)]
pub struct Run {
    pub id: i64,
    pub thread_id: i64,
    pub kind: RunKind,
    pub status: RunStatus,
    pub verdict: Verdict,
    /// Nothing without a verdict.
    pub verdict_source: Option<VerdictSource>,
    pub error: Option<String>,
    /// The run has seen content that did not come from its user.
    pub outside: bool,
    /// How many times in a row a report of workers, and not a user, has led to a run.
    pub hops: u32,
    pub rounds: u32,
    pub tokens: u64,
    pub active_ms: u64,
    pub created_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
}

impl Run {
    /// Something has come up in the chat that no message of its user has asked for.
    pub fn is_unasked(&self) -> bool {
        match self.kind {
            RunKind::Chat => self.hops > 0,
            RunKind::Worker => false,
            RunKind::Notice | RunKind::Nightly => true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Step {
    pub id: i64,
    pub run_id: i64,
    pub seq: i64,
    pub kind: StepKind,
    pub status: StepStatus,
    pub name: String,
    pub call_id: Option<String>,
    pub input: Value,
    /// Who has led to a change of a task besides the owner, and what it does. Only if the owner is asked about it.
    pub why: Option<String>,
    pub output: Option<String>,
    pub backend: Option<String>,
    pub usage: Usage,
    pub outside: bool,
    /// It has checked an answer, and that was then corrected.
    pub corrected: bool,
    pub started_at: OffsetDateTime,
    pub ended_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone)]
pub struct Message {
    pub id: i64,
    pub thread_id: i64,
    pub run_id: i64,
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub call_id: Option<String>,
    pub hidden: bool,
    pub outside: bool,
    /// Hidden, and says what was wrong with the answer before it.
    pub correction: bool,
    /// Those that came with it. Only what a model is asked with has them.
    pub images: Vec<ImageRef>,
    pub created_at: OffsetDateTime,
}

/// An image that the user has sent, without its bytes.
#[derive(Debug, Clone)]
pub struct ImageRef {
    pub name: String,
    pub sha256: String,
    /// Where tools find it, if it is there for them.
    pub workspace_path: Option<String>,
    pub view: View,
}

/// What a request has of an image besides its name.
#[derive(Debug, Clone)]
pub enum View {
    /// Not read yet.
    Unread,
    Picture(Arc<Picture>),
    /// Nothing, and why.
    Left(Cow<'static, str>),
}

/// An image as a model is sent it.
#[derive(Debug, Clone)]
pub struct Picture {
    pub mime: &'static str,
    pub base64: String,
}

impl Picture {
    pub fn new(mime: &'static str, bytes: &[u8]) -> Self {
        Self { mime, base64: STANDARD.encode(bytes) }
    }
}

/// What a call has given.
#[derive(Debug, Clone)]
pub struct CallResult {
    /// The number of its step.
    pub seq: i64,
    pub input: Value,
    pub output: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The last of the messages that the text is made of.
    pub message: i64,
    pub text: String,
    /// The text was cut off, and the next message goes on in the middle of it.
    pub continues: bool,
}

/// A run with what a reader of the thread is shown of it.
#[derive(Debug, Clone)]
pub struct Turn {
    pub run: Run,
    /// Without the results of tools. Hidden ones are among them.
    pub messages: Vec<Message>,
    /// Without what they gave back.
    pub steps: Vec<Step>,
    pub begins: Option<Beginning>,
    /// Those of its messages and those that its calls have sent.
    pub files: Vec<KeptFile>,
    /// What checks say of the answer that stands, so nothing of one that was corrected.
    pub flags: Vec<Flag>,
}

/// Why the model no longer sees the messages before a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beginning {
    Summarised,
    StartedOver,
}

#[derive(Debug, Clone)]
pub struct NewMessage {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub call_id: Option<String>,
    pub hidden: bool,
    pub outside: bool,
}

/// What stands in for the archived part of a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub content: String,
    /// Some of what was summarised did not come from the user.
    pub outside: bool,
}

/// The part of a thread that a model is given.
#[derive(Debug, Clone)]
pub struct Conversation {
    /// The username of the one whose thread it is.
    pub user: String,
    pub summary: Option<Summary>,
    pub messages: Vec<Message>,
}

impl Conversation {
    pub(crate) fn has_images(&self) -> bool {
        self.messages.iter().any(|message| !message.images.is_empty())
    }
}

#[derive(Debug, Clone)]
pub struct StepEnd {
    pub status: StepStatus,
    pub output: String,
    pub backend: Option<String>,
    pub usage: Usage,
    pub outside: bool,
    pub elapsed: Duration,
}
