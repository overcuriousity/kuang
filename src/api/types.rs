//! What goes over the wire. The names of the fields are what clients go by.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::{IntoParams, ToSchema};

use crate::service::{self, RunDetail};
use crate::store::{Message, Origin, Role, RunStatus, Step, StepKind, StepStatus, Thread, ToolCall, Verdict};
use crate::tools::path::Event;

#[derive(Serialize, ToSchema)]
pub(super) struct ErrorBody {
    pub(super) error: String,
}

#[derive(Serialize, ToSchema)]
pub(super) struct Me {
    pub(super) username: String,
    /// Only the owner's threads can use commands and files, and only the owner decides about calls.
    pub(super) owner: bool,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ThreadView {
    pub(super) id: i64,
    pub(super) name: String,
    pub(super) origin: Origin,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) updated_at: OffsetDateTime,
}

impl From<Thread> for ThreadView {
    fn from(t: Thread) -> Self {
        Self { id: t.id, name: t.name, origin: t.origin, created_at: t.created_at, updated_at: t.updated_at }
    }
}

/// Where a client of this API can be. The other origins are the server's own.
#[derive(Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClientOrigin {
    Web,
    Terminal,
}

impl From<ClientOrigin> for Origin {
    fn from(origin: ClientOrigin) -> Self {
        match origin {
            ClientOrigin::Web => Self::Web,
            ClientOrigin::Terminal => Self::Terminal,
        }
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct OpenThread {
    /// Without one, the thread is new and gets a name.
    pub(super) name: Option<String>,
    pub(super) origin: ClientOrigin,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct Latest {
    pub(super) origin: ClientOrigin,
}

#[derive(Serialize, ToSchema)]
pub(super) struct MessageView {
    pub(super) id: i64,
    pub(super) run: i64,
    pub(super) role: Role,
    pub(super) content: String,
    /// What an assistant message asked for.
    pub(super) tool_calls: Vec<ToolCall>,
    /// Of the call that a tool message answers.
    pub(super) call_id: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
}

impl From<Message> for MessageView {
    fn from(m: Message) -> Self {
        Self {
            id: m.id,
            run: m.run_id,
            role: m.role,
            content: m.content,
            tool_calls: m.tool_calls,
            call_id: m.call_id,
            created_at: m.created_at,
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct After {
    /// The id of the last message you have.
    #[serde(default)]
    pub(super) after: i64,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SendMessage {
    pub(super) text: String,
    /// Text from elsewhere, which the model is told apart from yours.
    pub(super) attachment: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct Queued {
    pub(super) run: i64,
}

#[derive(Serialize, ToSchema)]
pub(super) struct CommandReply {
    pub(super) reply: String,
}

/// The data of one event. The event's name is the same as `type`.
#[derive(Serialize, ToSchema)]
pub(super) struct EventData {
    pub(super) thread: i64,
    pub(super) run: i64,
    #[serde(flatten)]
    pub(super) event: EventKind,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum EventKind {
    /// A message was sent, from anywhere, and has a run. When the thread is not busy, `started` can come first.
    Queued,
    Started,
    /// More text of the answer that is being written.
    Delta {
        text: String,
    },
    /// The text since the last reply does not count.
    DraftDropped,
    ToolStarted {
        step: i64,
        line: String,
    },
    ToolEnded {
        step: i64,
        ok: bool,
    },
    /// The run waits until you decide about this step.
    ApprovalNeeded {
        step: i64,
        line: String,
    },
    /// A saved message of the model, which takes the place of the text before it.
    Reply {
        message: i64,
        markdown: String,
    },
    Ended {
        status: RunStatus,
        error: Option<String>,
    },
}

impl EventKind {
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Started => "started",
            Self::Delta { .. } => "delta",
            Self::DraftDropped => "draft_dropped",
            Self::ToolStarted { .. } => "tool_started",
            Self::ToolEnded { .. } => "tool_ended",
            Self::ApprovalNeeded { .. } => "approval_needed",
            Self::Reply { .. } => "reply",
            Self::Ended { .. } => "ended",
        }
    }

    /// Nothing for an event that clients are not sent.
    pub(super) fn of(event: Event) -> Option<Self> {
        Some(match event {
            Event::Queued => Self::Queued,
            Event::Started => Self::Started,
            Event::Delta(text) => Self::Delta { text },
            Event::DraftDropped => Self::DraftDropped,
            Event::ToolStarted { step, line } => Self::ToolStarted { step, line },
            Event::ToolEnded { step, ok } => Self::ToolEnded { step, ok },
            Event::ApprovalNeeded { step, line } => Self::ApprovalNeeded { step, line },
            Event::Reply { message, markdown } => Self::Reply { message, markdown },
            Event::Ended { status, error } => Self::Ended { status, error },
            Event::Background => return None,
        })
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct RunView {
    pub(super) id: i64,
    pub(super) thread: i64,
    pub(super) status: RunStatus,
    pub(super) verdict: Verdict,
    /// Why the run failed.
    pub(super) error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) ended_at: Option<OffsetDateTime>,
    pub(super) steps: Vec<StepView>,
    pub(super) reply: Option<ReplyView>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ReplyView {
    pub(super) message: i64,
    pub(super) text: String,
    /// The text was cut off and the next message goes on in the middle of it. Any other one starts after a blank line.
    pub(super) continues: bool,
}

#[derive(Serialize, ToSchema)]
pub(super) struct StepView {
    pub(super) id: i64,
    pub(super) seq: i64,
    pub(super) kind: StepKind,
    pub(super) status: StepStatus,
    /// The tool, or what else the step is.
    pub(super) name: String,
    pub(super) call_id: Option<String>,
    /// In full, so that you see what you approve.
    pub(super) input: Value,
    pub(super) output: Option<String>,
    pub(super) backend: Option<String>,
    pub(super) tokens_in: u32,
    pub(super) tokens_out: u32,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) started_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) ended_at: Option<OffsetDateTime>,
    /// From start to end, with the time a call waited for its approval.
    pub(super) duration_ms: Option<i64>,
}

impl From<Step> for StepView {
    fn from(s: Step) -> Self {
        let duration = s.ended_at.map(|ended| (ended - s.started_at).whole_milliseconds());
        Self {
            id: s.id,
            seq: s.seq,
            kind: s.kind,
            status: s.status,
            name: s.name,
            call_id: s.call_id,
            input: s.input,
            output: s.output,
            backend: s.backend,
            tokens_in: s.usage.input,
            tokens_out: s.usage.output,
            started_at: s.started_at,
            ended_at: s.ended_at,
            // The clock may have been set back in between.
            duration_ms: duration.map(|ms| i64::try_from(ms.max(0)).unwrap_or(i64::MAX)),
        }
    }
}

impl From<RunDetail> for RunView {
    fn from(RunDetail { run, steps, reply }: RunDetail) -> Self {
        Self {
            id: run.id,
            thread: run.thread_id,
            status: run.status,
            verdict: run.verdict,
            error: run.error,
            created_at: run.created_at,
            ended_at: run.ended_at,
            steps: steps.into_iter().map(StepView::from).collect(),
            reply: reply.map(|answer| ReplyView {
                message: answer.message,
                text: answer.text,
                continues: answer.continues,
            }),
        }
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Decision {
    pub(super) allow: bool,
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct StatusQuery {
    /// Without one, `context_used` is zero.
    pub(super) thread: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct StatusView {
    pub(super) version: String,
    pub(super) backends: Vec<BackendView>,
    pub(super) shell: ShellView,
    pub(super) context_used: u32,
    pub(super) context_size: u32,
    pub(super) open_runs: u32,
}

#[derive(Serialize, ToSchema)]
pub(super) struct BackendView {
    pub(super) name: String,
    pub(super) model: String,
    pub(super) reachable: bool,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ShellView {
    pub(super) available: bool,
    /// Why commands are off.
    pub(super) reason: Option<String>,
}

impl From<service::Status> for StatusView {
    fn from(s: service::Status) -> Self {
        let backend = |b: service::BackendStatus| BackendView { name: b.name, model: b.model, reachable: b.reachable };
        Self {
            version: s.version,
            backends: s.backends.into_iter().map(backend).collect(),
            shell: ShellView { available: s.shell.is_ok(), reason: s.shell.err() },
            context_used: s.context_used,
            context_size: s.context_size,
            open_runs: s.open_runs,
        }
    }
}
