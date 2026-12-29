//! The tool `worker_delegation`: what it may be asked for, what it does and what it answers.

use serde_json::{Map, Value, json};
use time::{Duration, OffsetDateTime};

use crate::background::when::moment;
use crate::config::Settings;
use crate::engine::INTERRUPTED;
use crate::engine::prompt::WorkerTexts;
use crate::store::{Asker, Known, NewWorker, Parent, RunStatus, Spawned, StepKind, Verdict, Which};
use crate::tools::args::{WORKER, reference};
use crate::tools::defs::{ToolDef, WORKER_DELEGATION};
use crate::tools::path::{flat, marked, one_line, without_marks};
use crate::tools::{Caller, Refusal, ToolOutput, Toolbox, and, text_arg};

pub(crate) const DEFAULT_PROFILE: &str = "full_worker";
/// A report run has one more than the run whose workers it is about.
pub(super) const MOST_HOPS: u32 = 5;
const LAST_ENDED: usize = 5;
/// In one chat thread.
pub(super) const MOST_OPEN: u32 = 20;

const TOO_MANY_HOPS: &str = "Workers have been started from reports five times in a row; tell the user where things \
stand and let them decide.";
const NO_OBJECTIVE: &str = "Give an objective that says what the worker is to do, with everything it needs to know.";
const NO_TARGET: &str = "Give target as the number of a worker, such as 12, or all.";
const TARGET_IS_FOR_CANCEL: &str = "target is only for the action cancel; leave it out or set action to cancel.";
const NONE_BEFORE: &str = "No worker was started before this one in the same answer; name the ones to wait for in \
depends_on, or leave depends_on_previous out.";
const NONE_DESCRIBED: &str = "This description has no worker before this one; describe steps that need each other in \
one call, or give the numbers of the workers to wait for.";
const REFUSED_BEFORE: &str = "A worker that this answer asked for before this one was refused, so this one was not \
started either; ask for both again.";
const UNKNOWN_BEFORE: &str = "A call before this one in the same answer could not be translated, so this worker was \
not started either; make both calls again.";
const TOO_MANY_OPEN: &str = "There are already 20 open workers; wait for their results or cancel some.";
const NO_NUMBERS: &str = "Give depends_on as a list of numbers, such as [12, 13].";
const NO_TEXTS: &str = "Give context as a list of texts.";
const NO_SECONDS: &str = "Give timeout as a number of seconds from 10 to 3600.";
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
        let blank = |value: &Value| value.as_str().is_some_and(|text| text.trim().is_empty());
        let unwanted = |value: &Value| *value == json!(false) || *value == json!([]) || blank(value);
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
        let context = listed(args, "context", Value::as_str).ok_or(NO_TEXTS)?;
        let context: Vec<&str> = context.into_iter().filter(|text| !text.trim().is_empty()).collect();
        let seconds = args.get("timeout").map(|value| value.as_u64().and_then(|seconds| seconds.try_into().ok()));
        let flag = |name: &str| args.get(name).and_then(Value::as_bool).unwrap_or(false);
        Ok(Self {
            objective: objective.to_owned(),
            context: (!context.is_empty()).then(|| context.join("\n\n")),
            profile: args.get("profile").and_then(Value::as_str).unwrap_or(DEFAULT_PROFILE).to_owned(),
            depends_on: listed(args, "depends_on", Value::as_i64).ok_or(NO_NUMBERS)?,
            depends_on_previous: flag("depends_on_previous"),
            not_before: args
                .get("not_before")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(|text| moment(text, now, timezone))
                .transpose()?,
            seconds: seconds.map(|seconds| seconds.ok_or(NO_SECONDS)).transpose()?,
            run_if_failed: flag("run_if_failed"),
        })
    }
}

/// Nothing when one of the items is something else, so that none is lost.
fn listed<'a, T>(args: &'a Map<String, Value>, name: &str, read: impl Fn(&'a Value) -> Option<T>) -> Option<Vec<T>> {
    args.get(name).map_or(Some(Vec::new()), |list| list.as_array()?.iter().map(read).collect())
}

fn target(args: &Map<String, Value>) -> Option<Which> {
    let target = args.get("target")?;
    let all = target.as_str().is_some_and(|text| text.trim().eq_ignore_ascii_case("all"));
    if all { Some(Which::All) } else { reference(target, WORKER).map(Which::One) }
}

/// Puts the configured profiles into the definition, with their tools, and gives the one for workers. Left out are the
/// profiles that would leave a worker without any tool, and the whole tool if all of them would.
pub(super) fn name_profiles(defs: &mut Vec<ToolDef>, settings: &Settings) -> Option<ToolDef> {
    let at = defs.iter().position(|def| def.name == WORKER_DELEGATION)?;
    let usable: Vec<String> = defs.iter().map(|def| def.name.clone()).collect();
    // The workers that a worker starts cannot start any.
    let of_second: Vec<String> = usable.iter().filter(|name| *name != WORKER_DELEGATION).cloned().collect();
    let mut of_workers = defs[at].clone();
    of_workers.parameters["properties"]["profile"] = profiles(settings, &of_second);
    if of_workers.parameters["properties"]["profile"]["enum"].as_array().is_none_or(Vec::is_empty) {
        defs.remove(at);
        return None;
    }
    defs[at].parameters["properties"]["profile"] = profiles(settings, &usable);
    Some(of_workers)
}

pub(super) fn profiles(settings: &Settings, usable: &[String]) -> Value {
    let (mut names, mut tools) = (Vec::new(), Vec::new());
    for (name, profile) in &settings.profiles {
        let of_profile: Vec<&str> =
            profile.tools.iter().filter(|tool| usable.contains(tool)).map(String::as_str).collect();
        if !of_profile.is_empty() {
            names.push(name.as_str());
            tools.push(format!("{name}: {}", of_profile.join(", ")));
        }
    }
    let default =
        if names.contains(&DEFAULT_PROFILE) { format!(" (default: {DEFAULT_PROFILE})") } else { String::new() };
    json!({
        "type": "string",
        "enum": names,
        "description": format!("Which tools the worker has{default}. {}.", tools.join("; ")),
    })
}

/// The answer to a call that has started this worker, also when it is made again.
pub(super) fn started(worker: i64) -> String {
    format!(
        "Worker {worker} will run in the background. Its result comes by itself as a message; do not wait for it and \
         do not guess it."
    )
}

impl Toolbox {
    pub(super) async fn worker_delegation(&self, args: &Map<String, Value>, caller: Caller<'_>) -> ToolOutput {
        self.delegate(args, caller).await.unwrap_or_else(|refusal| refusal.told(caller.run, NOT_POSSIBLE))
    }

    async fn delegate(&self, args: &Map<String, Value>, caller: Caller<'_>) -> Result<ToolOutput, Refusal> {
        let now = OffsetDateTime::now_utc();
        let asked = Asked::read(args, now, &self.timezone)?;
        let thread = self.chat_thread(caller).await?;
        let asker = caller.scope.worker.as_ref().map_or(Asker::Chat(thread), |worker| Asker::Worker(worker.run.id));
        let known = self.store.known_workers(asker).await?;
        match asked {
            Asked::Spawn(order) => self.spawn(order, caller, thread, &known).await,
            Asked::Status => Ok(status(&known, now, &self.texts)),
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
        if caller.scope.hops >= MOST_HOPS {
            return Err(TOO_MANY_HOPS.into());
        }
        let offered = self.offered_profiles(caller.scope.depth, WORKER_DELEGATION);
        if !offered.contains(&order.profile.as_str()) {
            let (profile, offered) = (order.profile, offered.join(", "));
            return Err(format!("A worker with the profile {profile} would have no tool; use one of {offered}.").into());
        }
        if self.store.open_worker_count(thread).await? >= MOST_OPEN {
            return Err(TOO_MANY_OPEN.into());
        }
        let mut needs = order.depends_on;
        if let Some(unknown) = needs.iter().find(|need| known.iter().all(|known| known.worker != **need)) {
            let names: Vec<String> = recent(known).iter().map(|known| known.worker.to_string()).collect();
            let hint = if names.is_empty() { String::new() } else { format!("use one of {}, or ", names.join(", ")) };
            return Err(
                format!("There is no worker {unknown} in this conversation; {hint}leave depends_on out.").into()
            );
        }
        if order.depends_on_previous {
            let described = self.store.described_with(caller.run, caller.call).await?;
            let among = described.as_deref();
            if let Some(step) = self.store.refused_spawn(caller.run, WORKER_DELEGATION, INTERRUPTED, among).await? {
                return Err(if step == StepKind::Translation { UNKNOWN_BEFORE } else { REFUSED_BEFORE }.into());
            }
            let before = self.store.spawned_in(caller.run, caller.message, among).await?;
            if before.is_empty() {
                return Err(if among.is_some() { NONE_DESCRIBED } else { NONE_BEFORE }.into());
            }
            needs.extend(before);
        }
        let without_result = |worker: &&Known| worker.status.has_ended() && worker.status != RunStatus::Done;
        let failed = known.iter().filter(|worker| needs.contains(&worker.worker)).find(without_result);
        if let Some(Known { worker, status, .. }) = failed.filter(|_| !order.run_if_failed) {
            return Err(format!(
                "Worker {worker} has ended without a result ({}); set run_if_failed to true to start this one anyway, \
                 or leave {worker} out of depends_on.",
                state(*status)
            )
            .into());
        }
        let mut outside = caller.outside;
        let mut context = order.context.map(|context| if outside { marked("context", &context) } else { context });
        if caller.scope.worker.is_none()
            && let Some(said) = self.store.last_said(thread, caller.run).await?
        {
            // With its own marks around what came from elsewhere.
            let said_last =
                format!("The last message of the user, for background; your objective is above:\n{}", said.content);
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
        Ok(ToolOutput::done(started(worker)))
    }

    /// Those that the definition of this tool names.
    pub(super) fn offered_profiles(&self, depth: u8, tool: &str) -> Vec<&str> {
        let def = self.defs_at(depth).find(|def| def.name == tool);
        let names = def.and_then(|def| def.parameters["properties"]["profile"]["enum"].as_array());
        names.into_iter().flatten().filter_map(Value::as_str).collect()
    }

    /// `known` are the workers that the one who asks can name.
    pub(crate) async fn cancel(&self, which: Which, thread: i64, known: &[Known]) -> Result<ToolOutput, Refusal> {
        let running: Vec<i64> = known.iter().filter(|w| !w.status.has_ended()).map(|w| w.worker).collect();
        if let Which::One(worker) = which
            && let Some(ended) = known.iter().find(|known| known.worker == worker && known.status.has_ended())
        {
            return Err(format!("Worker {worker} has already ended ({}).", state(ended.status)).into());
        }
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

/// Those that have not ended and the last that have, in the order of their numbers.
fn recent(known: &[Known]) -> Vec<&Known> {
    let mut ended: Vec<&Known> = known.iter().filter(|worker| worker.status.has_ended()).collect();
    ended.sort_by_key(|worker| (worker.ended_at, worker.worker));
    let mut recent = ended.split_off(ended.len().saturating_sub(LAST_ENDED));
    recent.extend(known.iter().filter(|worker| !worker.status.has_ended()));
    recent.sort_by_key(|worker| worker.worker);
    recent
}

/// The open ones and the last that have ended.
pub(crate) fn status(known: &[Known], now: OffsetDateTime, texts: &WorkerTexts) -> ToolOutput {
    let recent = recent(known);
    if recent.is_empty() {
        return ToolOutput::done(NO_WORKERS);
    }
    let line = |worker: &&Known| {
        let objective = without_marks(&one_line(&worker.objective));
        format!(
            "Worker {}, {}, asked for {} ago: {objective}",
            worker.worker,
            result(worker, texts),
            age(now - worker.created_at)
        )
    };
    let lines: Vec<String> = recent.iter().map(line).collect();
    // An objective may have been written with outside content in view.
    let outside = recent.iter().any(|worker| worker.outside);
    ToolOutput { text: lines.join("\n"), ok: true, outside, file: None }
}

/// As [`state`], with what the check of the result has found. The words in capitals are those of the reports.
fn result(worker: &Known, texts: &WorkerTexts) -> String {
    if worker.status != RunStatus::Done {
        return state(worker.status).to_owned();
    }
    let reason =
        worker.reason.as_deref().map(|reason| format!(" ({})", without_marks(flat(reason).trim_end_matches('.'))));
    let reason = reason.unwrap_or_default();
    match worker.verdict {
        Verdict::Unknown if texts.checks => "done, NOT CHECKED".to_owned(),
        Verdict::Met | Verdict::Unknown => "done".to_owned(),
        Verdict::NotMet => format!("NOT CONFIRMED{reason}"),
        Verdict::Blocked => format!("BLOCKED{reason}"),
    }
}

fn state(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Held => "not started yet",
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::Waiting => "waiting",
        RunStatus::Done => "done",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Skipped => "skipped",
    }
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
