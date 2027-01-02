//! What goes over the wire. The names of the fields are what clients go by.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use utoipa::openapi::{RefOr, Schema};
use utoipa::{IntoParams, PartialSchema, ToSchema};

use super::connections::StateView;
use crate::channels::ChannelName;
use crate::config::Checks;
use crate::evolution::night::NightReport;
use crate::service::{self, RunDetail, Service, WorkerDetail};
use crate::store::index::IndexStatus;
use crate::store::{
    Check, CheckAnswer, CheckFilter, Judged, KeptFile, Message, OnlyChecks, Origin, Question, Role, Run, RunStatus,
    Setting, Step, StepKind, StepStatus, Task, TaskFilter, TaskMode, TaskStatus, Thread, ToolCall, Verdict,
    VerdictSource, Workflow,
};
use crate::tools::defs::{TASK, defs};
use crate::tools::path::{Event, line};
use crate::tools::tasks::given;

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
pub(super) struct NightView {
    /// How much was done of what since the night began. What had nothing to do is missing.
    done: BTreeMap<&'static str, u64>,
    /// What is not done yet. Empty once nothing is due any more.
    left: Vec<&'static str>,
    /// Why Kuang has dreamt less than it could have, if it has.
    #[serde(skip_serializing_if = "Option::is_none")]
    undreamt: Option<String>,
}

impl From<NightReport> for NightView {
    fn from(NightReport { done, left, undreamt }: NightReport) -> Self {
        Self { done, left, undreamt }
    }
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
pub(super) struct NightQuery {
    /// Anything that you make up. If the answer is lost, ask again with the same one: then you get what that night has
    /// done, also if it has ended in the meantime.
    pub(super) key: Option<String>,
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
    /// Every event but `background` has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) run: Option<i64>,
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
        /// Who has led to a change of a task besides you, and what it does.
        why: Option<String>,
    },
    /// A saved message of the model, which takes the place of the text before it.
    Reply {
        message: i64,
        markdown: String,
    },
    /// This reply is being checked. It stays as it is, and the run goes on until the check is done.
    Checking {
        message: i64,
    },
    /// A check has found that this reply claims what did not happen. `questions` names what. Another reply can follow
    /// that puts it right. Without questions, the reply only repeats an earlier one, and another follows.
    Checked {
        message: i64,
        questions: Vec<Question>,
    },
    /// You have marked a check of this reply. `questions` names what still stands of what `checked` told. The run can
    /// have ended long before.
    Marked {
        message: i64,
        questions: Vec<Question>,
    },
    Ended {
        status: RunStatus,
        error: Option<String>,
    },
    /// The workers or the tasks of the thread have changed, or a call of a worker waits for you. Ask for the list. A
    /// change of a task that the model has made is told by the `tool_ended` of its call only.
    Background,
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
            Self::Checking { .. } => "checking",
            Self::Checked { .. } => "checked",
            Self::Marked { .. } => "marked",
            Self::Ended { .. } => "ended",
            Self::Background => "background",
        }
    }

    pub(super) fn of(event: Event) -> Self {
        match event {
            Event::Queued => Self::Queued,
            Event::Started => Self::Started,
            Event::Delta(text) => Self::Delta { text },
            Event::DraftDropped => Self::DraftDropped,
            Event::ToolStarted { step, line } => Self::ToolStarted { step, line },
            Event::ToolEnded { step, ok } => Self::ToolEnded { step, ok },
            Event::ApprovalNeeded { step, line, why } => Self::ApprovalNeeded { step, line, why },
            Event::Reply { message, markdown } => Self::Reply { message, markdown },
            Event::Checking { message } => Self::Checking { message },
            Event::Checked { message, questions } => Self::Checked { message, questions },
            Event::Marked { message, questions } => Self::Marked { message, questions },
            Event::Ended { status, error } => Self::Ended { status, error },
            Event::Background => Self::Background,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct RunView {
    pub(super) id: i64,
    pub(super) thread: i64,
    pub(super) status: RunStatus,
    /// Of a worker, whether it has reached its objective; of an answer to you, whether it did what you had asked for.
    pub(super) verdict: Verdict,
    /// Whose word it is: yours, that of a comparison, what your next message says, or that of a model. Nothing without a
    /// verdict.
    pub(super) verdict_source: Option<VerdictSource>,
    /// Why a worker that is done has its verdict. It is the text of a model, or that of Kuang when the result was not
    /// checked. Nothing where the verdict that counts is another one than that of the model.
    pub(super) reason: Option<String>,
    /// No message of yours has led to it: it is a notice, or it answers a report of workers.
    pub(super) unasked: bool,
    /// Why the run failed.
    pub(super) error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) ended_at: Option<OffsetDateTime>,
    pub(super) steps: Vec<StepView>,
    /// It ended so long ago that most of its steps were deleted, and what the others did.
    pub(super) emptied: bool,
    pub(super) reply: Option<ReplyView>,
    /// What came with the message and what the run has sent you. `/files/{id}` has the content.
    pub(super) files: Vec<FileView>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct FileView {
    pub(super) id: i64,
    /// The message that it came with.
    pub(super) message: Option<i64>,
    /// The call that has sent it.
    pub(super) step: Option<i64>,
    pub(super) name: String,
    pub(super) mime: String,
    pub(super) bytes: u64,
    /// What the model says about it.
    pub(super) caption: Option<String>,
}

impl From<KeptFile> for FileView {
    fn from(file: KeptFile) -> Self {
        let KeptFile { id, message, step, name, mime, bytes, caption, .. } = file;
        Self { id, message, step, name, mime, bytes, caption }
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct ReplyView {
    pub(super) message: i64,
    pub(super) text: String,
    /// The text was cut off and the next message goes on in the middle of it. Any other one starts after a blank line.
    pub(super) continues: bool,
    /// What the reply claims although it did not happen, as checks say. Without what you have marked as wrong.
    pub(super) questions: Vec<Question>,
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
    /// Who has led to a change of a task besides you, and what it does. Only if you are, or were, asked about it.
    pub(super) why: Option<String>,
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
            why: s.why,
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
    fn from(RunDetail { run, steps, is_emptied, files, reason, reply, flags }: RunDetail) -> Self {
        Self {
            id: run.id,
            thread: run.thread_id,
            status: run.status,
            verdict: run.verdict,
            verdict_source: run.verdict_source,
            reason,
            unasked: run.is_unasked(),
            error: run.error,
            created_at: run.created_at,
            ended_at: run.ended_at,
            steps: steps.into_iter().map(StepView::from).collect(),
            emptied: is_emptied,
            files: files.into_iter().map(FileView::from).collect(),
            reply: reply.map(|answer| ReplyView {
                message: answer.message,
                text: answer.text,
                continues: answer.continues,
                questions: flags.iter().map(|flag| flag.question).collect(),
            }),
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct AfterRun {
    /// The id of the last run you know of. Without one, you get the runs that have not ended and the newest one.
    pub(super) after: Option<i64>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct RunLine {
    pub(super) id: i64,
    pub(super) status: RunStatus,
    /// No message of yours has led to it: it is a notice, or it answers a report of workers.
    pub(super) unasked: bool,
}

impl From<Run> for RunLine {
    fn from(run: Run) -> Self {
        Self { id: run.id, status: run.status, unasked: run.is_unasked() }
    }
}

#[derive(Clone, Copy, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum StatusOfTasks {
    Active,
    Paused,
    Completed,
    All,
}

impl From<StatusOfTasks> for TaskFilter {
    fn from(status: StatusOfTasks) -> Self {
        match status {
            StatusOfTasks::Active => Self::Only(TaskStatus::Active),
            StatusOfTasks::Paused => Self::Only(TaskStatus::Paused),
            StatusOfTasks::Completed => Self::Only(TaskStatus::Completed),
            StatusOfTasks::All => Self::All,
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct TaskQuery {
    /// Without one, you get the active and the paused tasks.
    pub(super) status: Option<StatusOfTasks>,
}

/// The arguments of the tool `task` that say what a task is.
#[derive(Deserialize)]
#[serde(transparent)]
pub(super) struct TaskArguments(pub(super) Map<String, Value>);

const TASK_FIELDS: [(&str, &str); 11] = [
    ("content", "What the task is. A new task needs it. A reminder gives it to you word for word."),
    (
        "schedule_type",
        "Leave it out for a goal without a time. A change that has it replaces the whole schedule; one without it \
         changes only the parts of the schedule that it gives.",
    ),
    (
        "at",
        "Needed for once, daily, weekly and monthly. For once such as `2026-12-28T09:00`, `tomorrow 09:00` or \
         `in 10 minutes`, otherwise HH:MM, in the time zone of the server.",
    ),
    ("day_of_week", "Needed for weekly."),
    ("day_of_month", "Needed for monthly. A shorter month has it on its last day."),
    ("interval_seconds", "Needed for interval."),
    ("window_start", "For interval: the earliest time of day, HH:MM. Only with window_end."),
    ("window_end", "For interval: the latest time of day, HH:MM. Only with window_start."),
    (
        "execution_mode",
        "reminder gives you the content, and is what a new task has without this. autonomous_notify has a worker do \
         ai_prompt and tells you the result. autonomous_silent does the same and tells you only of a failure.",
    ),
    (
        "ai_prompt",
        "Needed for the autonomous modes and only for them: what the worker is to do each time. It does not see the \
         conversation.",
    ),
    (
        "profile",
        "Only for the autonomous modes: which tools the worker has. One of `researcher`, `file_worker`, `full_worker` \
         and `orchestrator`, or of those that `app.profiles` adds. Without one, it is `full_worker`.",
    ),
];

impl ToSchema for TaskArguments {}

impl PartialSchema for TaskArguments {
    /// Types and values are those of the tool.
    fn schema() -> RefOr<Schema> {
        let tool = defs().into_iter().find(|def| def.name == TASK);
        let of_tool = |name: &str| tool.as_ref().map_or(Value::Null, |def| def.parameters["properties"][name].clone());
        let fields = TASK_FIELDS.into_iter().map(|(name, description)| {
            let mut field = of_tool(name);
            field["description"] = description.into();
            (name.to_owned(), field)
        });
        let schema = json!({
            "type": "object",
            "description": "What a task is.",
            "properties": fields.collect::<Map<_, _>>(),
            "additionalProperties": false,
            "example": {"content": "Water the beans", "schedule_type": "daily", "at": "09:00"},
        });
        serde_json::from_value(schema)
            .inspect_err(|error| tracing::error!(%error, "the fields of a task cannot be described"))
            .unwrap_or_else(|_| RefOr::T(Schema::default()))
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct TaskView {
    pub(super) id: i64,
    pub(super) thread: i64,
    pub(super) content: String,
    pub(super) status: TaskStatus,
    /// The arguments that give this schedule. Nothing for a goal without a time.
    pub(super) schedule: Option<Map<String, Value>>,
    /// The same in words, such as `daily at 09:00`.
    pub(super) when: Option<String>,
    /// The time zone of the schedule.
    pub(super) timezone: String,
    /// Only of an active task.
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) next_at: Option<OffsetDateTime>,
    pub(super) execution_mode: TaskMode,
    pub(super) ai_prompt: Option<String>,
    pub(super) profile: Option<String>,
    /// What it says may have come from elsewhere than you.
    pub(super) outside: bool,
    /// The run that has added it. Nothing when you have.
    pub(super) run: Option<i64>,
    /// What came of it, or why it was completed, may have come from elsewhere than you.
    pub(super) result_outside: bool,
    pub(super) fired: u32,
    /// How many of its workers have failed since one succeeded.
    pub(super) failures: u32,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) last_fired_at: Option<OffsetDateTime>,
    pub(super) last_result: Option<String>,
    /// Whether the last result reaches what was asked for. Nothing when it is not the result of a worker.
    pub(super) result_verdict: Option<Verdict>,
    /// Why it has this verdict, as in a run.
    pub(super) result_reason: Option<String>,
    /// Why it was completed, or why Kuang has paused it.
    pub(super) reason: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) ended_at: Option<OffsetDateTime>,
}

impl TaskView {
    pub(super) fn new(task: Task, service: &Service) -> Self {
        let timezone = service.timezone();
        let tells = |verdict| service.tells(RunStatus::Done, verdict);
        Self {
            id: task.id,
            thread: task.thread_id,
            content: task.content,
            status: task.status,
            schedule: task.schedule.as_ref().map(|schedule| given(schedule, timezone)),
            when: task.schedule.as_ref().map(|schedule| schedule.describe(timezone)),
            timezone: timezone.to_owned(),
            next_at: task.next_at.filter(|_| task.status == TaskStatus::Active),
            execution_mode: task.mode,
            ai_prompt: task.prompt,
            profile: task.profile,
            outside: task.outside,
            run: task.asked_run,
            result_outside: task.result_outside,
            fired: task.fired,
            failures: task.failures,
            last_fired_at: task.last_fired_at,
            last_result: task.last_result,
            result_verdict: task.finding.as_ref().map(|finding| finding.verdict),
            result_reason: task.finding.filter(|finding| tells(finding.verdict)).and_then(|finding| finding.reason),
            reason: task.reason,
            created_at: task.created_at,
            ended_at: task.ended_at,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct WorkerView {
    /// What the worker does, and what it answered, is in this run.
    pub(super) run: i64,
    pub(super) workflow: i64,
    /// The task that has started it.
    pub(super) task: Option<i64>,
    /// The run that has started it.
    pub(super) parent_run: Option<i64>,
    /// 2 for a worker that another worker has started.
    pub(super) depth: u8,
    pub(super) objective: String,
    pub(super) profile: String,
    pub(super) status: RunStatus,
    /// Whether it has reached its objective, as far as that was checked.
    pub(super) verdict: Verdict,
    /// As in a run.
    pub(super) verdict_source: Option<VerdictSource>,
    /// As in a run.
    pub(super) reason: Option<String>,
    /// Why it failed.
    pub(super) error: Option<String>,
    /// The workers that it waits for before it starts.
    pub(super) needs: Vec<i64>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) not_before: Option<OffsetDateTime>,
    /// It may have been started because of, or have seen, what came from elsewhere than you.
    pub(super) outside: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) ended_at: Option<OffsetDateTime>,
    /// The call that waits for you.
    pub(super) approval: Option<ApprovalView>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct ApprovalView {
    /// For `/steps/{id}/decision`.
    pub(super) step: i64,
    /// The tool.
    pub(super) name: String,
    /// The call in short.
    pub(super) line: String,
    /// In full, so that you see what you approve.
    pub(super) input: Value,
    /// Who has led to a change of a task besides you, and what it does.
    pub(super) why: Option<String>,
}

impl From<WorkerDetail> for WorkerView {
    fn from(WorkerDetail { worker, approval }: WorkerDetail) -> Self {
        let run = worker.run;
        Self {
            run: run.id,
            workflow: worker.workflow,
            task: worker.task,
            parent_run: worker.parent_run,
            depth: worker.depth,
            objective: worker.objective,
            profile: worker.profile,
            status: run.status,
            verdict: run.verdict,
            verdict_source: run.verdict_source,
            reason: worker.reason,
            error: run.error,
            needs: worker.needs,
            not_before: worker.not_before,
            outside: run.outside,
            created_at: run.created_at,
            ended_at: run.ended_at,
            approval: approval.map(|step| ApprovalView {
                step: step.id,
                line: line(&step.name, &step.input),
                name: step.name,
                input: step.input,
                why: step.why,
            }),
        }
    }
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WorkflowStatus {
    Open,
    Ended,
}

#[derive(Serialize, ToSchema)]
pub(super) struct WorkflowView {
    pub(super) id: i64,
    pub(super) thread: i64,
    /// The run whose workers these are. Nothing when a task has started them.
    pub(super) parent_run: Option<i64>,
    pub(super) task: Option<i64>,
    pub(super) status: WorkflowStatus,
    /// The run that was given the report.
    pub(super) report_run: Option<i64>,
    /// Its conversation was started over, so there is no report.
    pub(super) dropped: bool,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) ended_at: Option<OffsetDateTime>,
    pub(super) workers: Vec<WorkerView>,
}

impl From<(Workflow, Vec<WorkerDetail>)> for WorkflowView {
    fn from((workflow, workers): (Workflow, Vec<WorkerDetail>)) -> Self {
        Self {
            id: workflow.id,
            thread: workflow.thread,
            parent_run: workflow.parent_run,
            task: workflow.task,
            status: if workflow.ended { WorkflowStatus::Ended } else { WorkflowStatus::Open },
            report_run: workflow.report_run,
            dropped: workflow.dropped,
            created_at: workflow.created_at,
            ended_at: workflow.ended_at,
            workers: workers.into_iter().map(WorkerView::from).collect(),
        }
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct SettingView {
    pub(super) name: String,
    /// In the form in which it is given.
    pub(super) value: String,
    /// `set for this thread`, or where the value comes from otherwise.
    pub(super) source: String,
}

impl From<Setting> for SettingView {
    fn from(setting: Setting) -> Self {
        Self { name: setting.name.as_str().into(), value: setting.value, source: setting.source.to_string() }
    }
}

/// Settings by name. `null` or `"default"` takes one back; true and false stand for `on` and `off`.
#[derive(Deserialize, ToSchema)]
#[serde(transparent)]
#[schema(value_type = Object, example = json!({"lite": true, "inline_rounds": 5, "backend": null}))]
pub(super) struct SettingChanges(Map<String, Value>);

impl SettingChanges {
    pub(super) fn into_text(self) -> Vec<(String, Option<String>)> {
        let text = |value: Value| match value {
            Value::Null => None,
            Value::Bool(on) => Some(if on { "on" } else { "off" }.to_owned()),
            Value::String(text) => Some(text),
            other => Some(other.to_string()),
        };
        self.0.into_iter().map(|(name, value)| (name, text(value))).collect()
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
    pub(super) checks: ChecksView,
    pub(super) context_used: u32,
    pub(super) context_size: u32,
    pub(super) open_runs: u32,
    /// Nothing for a guest, and when memory and skills are off.
    pub(super) memory: Option<IndexStatus>,
    /// Those that are configured. Nothing for a guest.
    pub(super) messengers: Vec<MessengerStatusView>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct MessengerStatusView {
    pub(super) name: ChannelName,
    pub(super) state: StateView,
    /// What is wrong or what you may want to do.
    pub(super) about: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(super) struct BackendView {
    pub(super) name: String,
    pub(super) model: String,
    pub(super) reachable: bool,
}

/// Which checks are on.
#[derive(Serialize, ToSchema)]
pub(super) struct ChecksView {
    /// Whether an answer claims what did not happen.
    pub(super) answers: bool,
    /// Whether a worker has reached its objective.
    pub(super) workers: bool,
    /// Whether the model has one chance to put right what a check has found.
    pub(super) correct: bool,
}

impl From<Checks> for ChecksView {
    fn from(Checks { answers, workers, correct, .. }: Checks) -> Self {
        Self { answers, workers, correct }
    }
}

#[derive(Serialize, ToSchema)]
pub(super) struct ShellView {
    pub(super) available: bool,
    /// Why commands are off.
    pub(super) reason: Option<String>,
}

impl From<service::Status> for StatusView {
    fn from(s: service::Status) -> Self {
        let messenger = |(name, health)| {
            let (state, about) = StateView::of(health);
            MessengerStatusView { name, state, about }
        };
        let backend = |b: service::BackendStatus| BackendView { name: b.name, model: b.model, reachable: b.reachable };
        Self {
            version: s.version,
            backends: s.backends.into_iter().map(backend).collect(),
            shell: ShellView { available: s.shell.is_ok(), reason: s.shell.err() },
            checks: s.checks.into(),
            context_used: s.context_used,
            context_size: s.context_size,
            open_runs: s.open_runs,
            memory: s.memory,
            messengers: s.messengers.into_iter().map(messenger).collect(),
        }
    }
}

#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub(super) struct ChecksQuery {
    pub(super) question: Option<Question>,
    /// Without one, you get all of them. `flagged` are those with the answer yes or not_met, but not blocked;
    /// `disagreeing` those to which both judges gave an answer, and not the same one.
    pub(super) only: Option<OnlyChecks>,
    /// The id of the oldest check you have.
    pub(super) before: Option<i64>,
}

impl ChecksQuery {
    pub(super) fn filter(&self) -> CheckFilter {
        CheckFilter { question: self.question, only: self.only.unwrap_or_default() }
    }
}

/// What a judge has said of an answer. The questions with `claimed` in their name and `empty_promise` are answered with
/// yes when the answer claims or promises what did not happen; `objective` asks whether a worker has reached its own.
#[derive(Serialize, ToSchema)]
pub(super) struct CheckView {
    pub(super) id: i64,
    pub(super) run: i64,
    pub(super) step: i64,
    /// The answer that was judged.
    pub(super) message: i64,
    pub(super) question: Question,
    /// Changes with the words in which the question was asked.
    pub(super) wording: String,
    /// What the judge was shown. It can hold text from outside.
    pub(super) evidence: String,
    /// The evidence and the reason may have come from elsewhere than you.
    pub(super) outside: bool,
    pub(super) answer: CheckAnswer,
    /// Whose answer counts. Nothing when it is unknown.
    pub(super) judge: Option<Judged>,
    pub(super) backend: Option<String>,
    pub(super) language_answer: Option<CheckAnswer>,
    pub(super) decision_model: Option<String>,
    pub(super) decision_answer: Option<CheckAnswer>,
    /// Of the decision model, by answer. Of a question with yes or no, only that of yes.
    pub(super) probabilities: Option<BTreeMap<String, f64>>,
    /// For an objective the reason of the language model, otherwise the words of the answer that it goes by.
    pub(super) reason: Option<String>,
    /// The model was asked to put this right.
    pub(super) corrected: bool,
    /// The right answer, as you say.
    pub(super) mark: Option<CheckAnswer>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(super) marked_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    pub(super) created_at: OffsetDateTime,
}

impl From<Check> for CheckView {
    fn from(check: Check) -> Self {
        Self {
            id: check.id,
            run: check.run_id,
            step: check.step_id,
            message: check.message_id,
            question: check.question,
            wording: check.wording,
            evidence: check.evidence,
            outside: check.outside,
            answer: check.answer,
            judge: check.judge,
            backend: check.backend,
            language_answer: check.language_answer,
            decision_model: check.decision_model,
            decision_answer: check.decision_answer,
            probabilities: check.probabilities,
            reason: check.reason,
            corrected: check.corrected,
            mark: check.mark,
            marked_at: check.marked_at,
            created_at: check.created_at,
        }
    }
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct MarkCheck {
    /// The right answer: `yes` or `no`, for an objective `met`, `not_met` or `blocked`.
    pub(super) answer: CheckAnswer,
}
