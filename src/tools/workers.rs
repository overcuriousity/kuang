//! The tool `worker_delegation`: what it may be asked for, what it does and what it answers.

use std::borrow::Cow;

use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};

use crate::background::when::moment;
use crate::config::Settings;
use crate::error::Error;
use crate::store::{Asker, Known, NewWorker, Parent, RunStatus, Spawned, Which};
use crate::tools::args::reference;
use crate::tools::defs::{ToolDef, WORKER_DELEGATION};
use crate::tools::path::{one_line, without_marks};
use crate::tools::{Caller, ToolOutput, Toolbox, text_arg};

const DEFAULT_PROFILE: &str = "full_worker";
/// A report run has one more than the run whose workers it is about.
const MOST_HOPS: u32 = 5;
const LAST_ENDED: usize = 5;

const TOO_MANY_HOPS: &str = "Workers have been started from reports five times in a row; tell the user where things \
stand and let them decide.";
const NO_OBJECTIVE: &str = "Give an objective that says what the worker is to do, with everything it needs to know.";
const NO_TARGET: &str = "Give target as the number of a worker, such as 12, or all.";
const TARGET_IS_FOR_CANCEL: &str = "target is only for the action cancel; leave it out or set action to cancel.";
const NONE_BEFORE: &str = "No worker was started before this one in the same answer; name the ones to wait for in \
depends_on, or leave depends_on_previous out.";
const NO_WORKERS: &str = "There are no workers in this conversation.";
const NONE_RUNNING: &str = "There is no running worker.";
const NOT_POSSIBLE: &str = "The workers cannot be reached because of an internal error; try again later.";

/// What the arguments of a call ask for. They have passed `check_args`.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    Spawn(Order),
    Status,
    Cancel(Which),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Order {
    pub objective: String,
    pub context: Option<String>,
    pub profile: String,
    pub depends_on: Vec<i64>,
    pub depends_on_previous: bool,
    pub not_before: Option<OffsetDateTime>,
    /// Without it, the time of the settings.
    pub seconds: Option<u32>,
    pub run_if_failed: bool,
}

impl Asked {
    /// The sentence of an `Err` is for whoever wrote the arguments.
    pub fn read(args: &Map<String, Value>, now: OffsetDateTime, timezone: &str) -> Result<Self, String> {
        // Some models fill in every argument, and these values say that one is not wanted.
        let unwanted = |value: &Value| *value == json!(false) || *value == json!([]);
        let given = |allowed: &[&str]| -> Vec<&str> {
            let other = args.iter().filter(|(name, value)| !allowed.contains(&name.as_str()) && !unwanted(value));
            other.map(|(name, _)| name.as_str()).collect()
        };
        match text_arg(args, "action") {
            "status" => match given(&["action"])[..] {
                [] => Ok(Self::Status),
                ref others => Err(format!("The action status takes nothing else; leave out {}.", and(others))),
            },
            "cancel" => match given(&["action", "target"])[..] {
                [] => target(args).map(Self::Cancel).ok_or_else(|| NO_TARGET.into()),
                ref others => Err(format!("The action cancel takes only target; leave out {}.", and(others))),
            },
            _ if args.contains_key("target") => Err(TARGET_IS_FOR_CANCEL.into()),
            _ => Order::read(args, now, timezone).map(Self::Spawn),
        }
    }
}

impl Order {
    fn read(args: &Map<String, Value>, now: OffsetDateTime, timezone: &str) -> Result<Self, String> {
        let objective = text_arg(args, "objective").trim();
        if objective.is_empty() {
            return Err(NO_OBJECTIVE.into());
        }
        let listed = |name: &str| args.get(name).and_then(Value::as_array).into_iter().flatten();
        let context: Vec<&str> =
            listed("context").filter_map(Value::as_str).filter(|text| !text.trim().is_empty()).collect();
        let flag = |name: &str| args.get(name).and_then(Value::as_bool).unwrap_or(false);
        Ok(Self {
            objective: objective.to_owned(),
            context: (!context.is_empty()).then(|| context.join("\n\n")),
            profile: args.get("profile").and_then(Value::as_str).unwrap_or(DEFAULT_PROFILE).to_owned(),
            depends_on: listed("depends_on").filter_map(Value::as_i64).collect(),
            depends_on_previous: flag("depends_on_previous"),
            not_before: args
                .get("not_before")
                .and_then(Value::as_str)
                .map(|text| moment(text, now, timezone))
                .transpose()?,
            seconds: args.get("timeout").and_then(Value::as_u64).and_then(|seconds| seconds.try_into().ok()),
            run_if_failed: flag("run_if_failed"),
        })
    }
}

fn target(args: &Map<String, Value>) -> Option<Which> {
    let target = args.get("target")?;
    let all = target.as_str().is_some_and(|text| text.trim().eq_ignore_ascii_case("all"));
    if all { Some(Which::All) } else { reference(target).map(Which::One) }
}

/// Puts the configured profiles into the definition, with those of their tools that can be used at all.
pub(super) fn name_profiles(defs: &mut [ToolDef], settings: &Settings) {
    let usable: Vec<String> = defs.iter().map(|def| def.name.clone()).collect();
    let Some(def) = defs.iter_mut().find(|def| def.name == WORKER_DELEGATION) else { return };
    let profile = |name: &&str| {
        let tools = settings.profile(name).map(|profile| profile.tools.as_slice()).unwrap_or_default();
        let tools: Vec<&str> = tools.iter().filter(|tool| usable.contains(tool)).map(String::as_str).collect();
        format!("{name}: {}", if tools.is_empty() { "none".into() } else { tools.join(", ") })
    };
    let names = settings.profile_names();
    let tools: Vec<String> = names.iter().map(profile).collect();
    def.parameters["properties"]["profile"] = json!({
        "type": "string",
        "enum": names,
        "description": format!("Which tools the worker has (default: {DEFAULT_PROFILE}). {}.", tools.join("; ")),
    });
}

/// Why a call did nothing.
enum Refusal {
    Told(Cow<'static, str>),
    Failed(Error),
}

impl From<&'static str> for Refusal {
    fn from(sentence: &'static str) -> Self {
        Self::Told(sentence.into())
    }
}

impl From<String> for Refusal {
    fn from(sentence: String) -> Self {
        Self::Told(sentence.into())
    }
}

impl From<Error> for Refusal {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

impl Toolbox {
    pub(super) async fn worker_delegation(&self, args: &Map<String, Value>, caller: Caller<'_>) -> ToolOutput {
        match self.delegate(args, caller).await {
            Ok(output) => output,
            Err(Refusal::Told(sentence)) => ToolOutput::failed(sentence),
            Err(Refusal::Failed(error)) => {
                if !matches!(error, Error::RunEnded) {
                    tracing::error!(run = caller.run, %error, "a call about workers failed");
                }
                ToolOutput::failed(NOT_POSSIBLE)
            }
        }
    }

    async fn delegate(&self, args: &Map<String, Value>, caller: Caller<'_>) -> Result<ToolOutput, Refusal> {
        if caller.scope.hops >= MOST_HOPS {
            return Err(TOO_MANY_HOPS.into());
        }
        // Before anything is checked, because a start time can have passed since the call was made first.
        if let Some(worker) = self.store.spawned_by(caller.run, caller.message, caller.call).await? {
            return Ok(started(worker));
        }
        let now = OffsetDateTime::now_utc();
        let asked = Asked::read(args, now, &self.timezone)?;
        let (thread, asker) = match &caller.scope.worker {
            Some(worker) => (worker.thread, Asker::Worker(worker.run.id)),
            None => {
                let thread = self.store.run(caller.run).await?.thread_id;
                (thread, Asker::Chat(thread))
            }
        };
        let known = self.store.known_workers(asker).await?;
        match asked {
            Asked::Spawn(order) => self.spawn(order, caller, thread, &known).await,
            Asked::Status => Ok(status(&known, now)),
            Asked::Cancel(which) => self.cancel(which, thread, &known).await,
        }
    }

    async fn spawn(
        &self,
        order: Order,
        caller: Caller<'_>,
        thread: i64,
        known: &[Known],
    ) -> Result<ToolOutput, Refusal> {
        let mut needs = order.depends_on;
        if let Some(unknown) = needs.iter().find(|need| known.iter().all(|known| known.worker != **need)) {
            let names: Vec<String> = recent(known).iter().map(|known| known.worker.to_string()).collect();
            let hint = if names.is_empty() { String::new() } else { format!("use one of {}, or ", names.join(", ")) };
            return Err(
                format!("There is no worker {unknown} in this conversation; {hint}leave depends_on out.").into()
            );
        }
        if order.depends_on_previous {
            let before = self.store.spawned_in(caller.run, caller.message).await?;
            if before.is_empty() {
                return Err(NONE_BEFORE.into());
            }
            needs.extend(before);
        }
        let mut outside = caller.outside;
        let mut context = order.context;
        if caller.scope.worker.is_none()
            && let Some(said) = self.store.last_said(thread, caller.run).await?
        {
            // With its own marks around what came from elsewhere.
            let said_last = format!("The last message of the user, which this is for:\n{}", said.content);
            context = Some(context.map_or(said_last.clone(), |context| format!("{context}\n\n{said_last}")));
            outside |= said.outside;
        }
        let worker = NewWorker {
            parent: Parent::Call { run: caller.run, message: caller.message, call: caller.call.to_owned() },
            objective: order.objective,
            context,
            profile: order.profile,
            seconds: order.seconds.unwrap_or(self.worker_seconds),
            needs,
            not_before: order.not_before,
            run_if_failed: order.run_if_failed,
            outside,
        };
        let (Spawned::New(worker) | Spawned::Already(worker)) = self.store.spawn(worker).await?;
        Ok(started(worker))
    }

    async fn cancel(&self, which: Which, thread: i64, known: &[Known]) -> Result<ToolOutput, Refusal> {
        let running: Vec<i64> = known.iter().filter(|w| !w.status.has_ended()).map(|w| w.worker).collect();
        let wanted: Vec<i64> = match which {
            Which::All => running.clone(),
            Which::One(worker) => running.iter().copied().filter(|running| *running == worker).collect(),
        };
        // One by one, because the thread can have more workers than this caller may know. The keeper sees to those that
        // a cancelled one has started.
        let mut cancelled = Vec::new();
        for worker in wanted {
            cancelled.extend(self.store.cancel_workers(thread, Which::One(worker)).await?);
        }
        let numbers: Vec<String> = cancelled.iter().map(i64::to_string).collect();
        match (&numbers[..], which) {
            ([], Which::All) => Err(NONE_RUNNING.into()),
            ([], Which::One(worker)) => Err(match &running[..] {
                [] => format!("There is no running worker {worker}, nor any other."),
                running => {
                    let running: Vec<String> = running.iter().map(i64::to_string).collect();
                    format!("There is no running worker {worker}; the running ones are {}.", running.join(", "))
                }
            }
            .into()),
            ([one], _) => Ok(ToolOutput::done(format!("Cancelled worker {one}."))),
            (numbers, _) => Ok(ToolOutput::done(format!("Cancelled workers {}.", and(numbers)))),
        }
    }
}

fn started(worker: i64) -> ToolOutput {
    ToolOutput::done(format!(
        "Worker {worker} will run in the background. Its result comes by itself as a message; do not wait for it and \
         do not guess it."
    ))
}

/// Those that have not ended and the last that have, in the order of their numbers.
fn recent(known: &[Known]) -> Vec<&Known> {
    let mut ended: Vec<&Known> = known.iter().filter(|worker| worker.status.has_ended()).collect();
    ended.sort_by_key(|worker| (worker.ended_at, worker.worker));
    let mut recent = ended.split_off(ended.len().saturating_sub(LAST_ENDED));
    recent.extend(known.iter().filter(|worker| !worker.status.has_ended()));
    recent.sort_by_key(|worker| worker.worker);
    recent
}

fn status(known: &[Known], now: OffsetDateTime) -> ToolOutput {
    let recent = recent(known);
    if recent.is_empty() {
        return ToolOutput::done(NO_WORKERS);
    }
    let line = |worker: &&Known| {
        let state = match worker.status {
            RunStatus::Held => "not started yet",
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::Waiting => "waiting",
            RunStatus::Done => "done",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Skipped => "skipped",
        };
        let objective = without_marks(&one_line(&worker.objective));
        format!("Worker {}, {state}, asked for {} ago: {objective}", worker.worker, age(now - worker.created_at))
    };
    let lines: Vec<String> = recent.iter().map(line).collect();
    // An objective may have been written with outside content in view.
    ToolOutput { text: lines.join("\n"), ok: true, outside: recent.iter().any(|worker| worker.outside) }
}

fn age(time: Duration) -> String {
    let (count, unit) = match time {
        time if time.whole_days() > 1 => (time.whole_days(), "day"),
        time if time.whole_hours() > 1 => (time.whole_hours(), "hour"),
        time if time.whole_minutes() > 0 => (time.whole_minutes(), "minute"),
        time => (time.whole_seconds().max(0), "second"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

/// `a`, `a and b`, `a, b and c`
fn and<T: AsRef<str>>(words: &[T]) -> String {
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    match &words[..] {
        [first @ .., last] if !first.is_empty() => format!("{} and {last}", first.join(", ")),
        words => words.concat(),
    }
}
