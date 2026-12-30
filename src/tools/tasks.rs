//! The tool `task`: what it may be asked for, what it does and what it answers.

use jiff::civil::{Time, Weekday};
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::background::schedule::{LONGEST_INTERVAL, SHORTEST_INTERVAL, Schedule};
use crate::background::when::{clock, moment};
use crate::config::Settings;
use crate::engine::prompt::{WorkerTexts, quoted, shown, zoned};
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::store::decisions::{About, Judged};
use crate::store::{
    Added, AskedBy, Finding, NewTask, Run, RunKind, Task, TaskChange, TaskFilter, TaskMode, TaskStatus,
};
use crate::tools::args::{coerce_args, wrong_args};
use crate::tools::defs::{TASK, ToolDef};
use crate::tools::path::{flat, without_headings, without_marks};
use crate::tools::planted::PLANTED;
use crate::tools::workers::{DEFAULT_PROFILE, profiles};
use crate::tools::{Caller, MAX_CHARS, Refusal, ToolOutput, Toolbox, and, shorten, text_arg};

const TIMING: [&str; 7] =
    ["schedule_type", "at", "day_of_week", "day_of_month", "interval_seconds", "window_start", "window_end"];
const DAYS: [(&str, Weekday); 7] = [
    ("mon", Weekday::Monday),
    ("tue", Weekday::Tuesday),
    ("wed", Weekday::Wednesday),
    ("thu", Weekday::Thursday),
    ("fri", Weekday::Friday),
    ("sat", Weekday::Saturday),
    ("sun", Weekday::Sunday),
];
/// In one answer. As many as can be active.
const MOST_LISTED: usize = 100;
/// Of each text of a task in a list, if there is room for as much.
const TEXT_CHARS: usize = 1_000;
const FEWEST_CHARS: usize = 15;

const NO_ACTION: &str = "Give action as one of add, update, complete, pause, resume, delete or list.";
const NO_TASK_ID: &str = "Give task_id as the number of a task, such as 7.";
const NO_CONTENT: &str = "Give content that says what the task is.";
const NO_REASON: &str = "Say in reason how you know that the task is finished.";
/// In characters. A shorter one, such as `done`, says nothing.
const SHORTEST_REASON: usize = 10;
const NO_CHANGE: &str = "Say what is to change; give content, a time, execution_mode, ai_prompt or profile.";
const NO_STATUS: &str = "Give status as one of active, paused, completed or all.";
const NO_MODE: &str = "Give execution_mode as one of reminder, autonomous_notify or autonomous_silent.";
const EMPTY_PROMPT: &str =
    "ai_prompt is empty; leave it out to keep it, or set execution_mode to reminder to take it away.";
const STATUS_IN_UPDATE: &str = "An update does not change the status; use the action complete, pause or resume.";
const HALF_A_WINDOW: &str = "Give window_start and window_end together, or neither of them.";
const NO_SCHEDULE_TYPE: &str = "Give schedule_type as one of once, daily, weekly, monthly or interval.";
const JUST_CHANGED: &str = "The task was changed at the same moment; look at it again before you repeat this.";
const SWITCHED_OFF: &str =
    "The tool task is switched off in app.tools, so no task can be added or changed; allow it there first.";
const NOT_POSSIBLE: &str = "The tasks cannot be reached because of an internal error; try again later.";

/// What the arguments of a call ask for. They have passed `check_args`.
#[derive(Debug, Clone, PartialEq)]
pub enum Asked {
    Add(Draft),
    List(TaskFilter),
    /// Something is to happen to this task.
    To(i64, Act),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Act {
    Update(Edit),
    /// With the reason.
    Complete(String),
    Pause,
    Resume,
    Delete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub content: String,
    pub schedule: Option<Schedule>,
    pub mode: TaskMode,
    pub prompt: Option<String>,
    pub profile: Option<String>,
}

/// What an update gives. Whether it can be done depends on the task, see [`Edit::change`].
#[derive(Debug, Clone, PartialEq)]
pub struct Edit {
    content: Option<String>,
    /// The arguments about the time, as they were given.
    timing: Map<String, Value>,
    mode: Option<TaskMode>,
    prompt: Option<String>,
    profile: Option<String>,
}

/// What a call does to a task that a worker does by itself, or would do.
enum Effect {
    Adds(Draft),
    Resumes(Task),
    Changes(Task, TaskChange),
}

/// Who has led to a change of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum By {
    /// Themselves, or with their own request in a chat that has nothing from outside in view.
    Owner,
    /// A worker, or a run that nobody has asked for.
    Work,
    /// Maybe a text from outside.
    Outside,
}

impl Asked {
    /// The sentence of an `Err` is for whoever wrote the arguments.
    pub fn read(args: &Map<String, Value>, now: OffsetDateTime, timezone: &str) -> Result<Self, String> {
        let action = text_arg(args, "action");
        let empty = |name: &str| args.get(name).and_then(Value::as_str).is_some_and(blank);
        if action == "update" && empty("content") {
            return Err(NO_CONTENT.into());
        }
        if action == "update" && empty("ai_prompt") {
            return Err(EMPTY_PROMPT.into());
        }
        // Some models fill in every argument, and a blank one says that it is not wanted.
        let mut args = args.clone();
        args.retain(|_, value| !value.as_str().is_some_and(blank));

        if action == "update" && args.contains_key("status") {
            return Err(STATUS_IN_UPDATE.into());
        }
        let of_content = ["content", "execution_mode", "ai_prompt", "profile"];
        let taken: &[&[&str]] = match action {
            "add" => &[&of_content, &TIMING],
            "update" => &[&["task_id"], &of_content, &TIMING],
            "complete" => &[&["task_id", "reason"]],
            "pause" | "resume" | "delete" => &[&["task_id"]],
            "list" => &[&["status"]],
            _ => return Err(NO_ACTION.into()),
        };
        let others: Vec<&str> = args
            .keys()
            .map(String::as_str)
            .filter(|name| *name != "action" && !taken.concat().contains(name))
            .collect();
        if !others.is_empty() {
            return Err(format!("The action {action} does not take {}; leave {} out.", and(&others), them(&others)));
        }

        let text = |name: &str| args.get(name).and_then(Value::as_str).map(|text| text.trim().to_owned());
        let mode = text("execution_mode").map(|mode| mode_named(&mode).ok_or(NO_MODE)).transpose()?;
        if action == "add" {
            let draft = Draft {
                content: text("content").ok_or(NO_CONTENT)?,
                schedule: schedule(&args, now, timezone)?,
                mode: mode.unwrap_or(TaskMode::Reminder),
                prompt: text("ai_prompt"),
                profile: text("profile"),
            };
            agree(draft.mode, draft.prompt.is_some(), draft.profile.is_some(), draft.schedule.is_some())?;
            return Ok(Self::Add(draft));
        }
        if action == "list" {
            return Ok(Self::List(match args.get("status").and_then(Value::as_str) {
                None | Some("active") => TaskFilter::Only(TaskStatus::Active),
                Some("paused") => TaskFilter::Only(TaskStatus::Paused),
                Some("completed") => TaskFilter::Only(TaskStatus::Completed),
                Some("all") => TaskFilter::All,
                Some(_) => return Err(NO_STATUS.into()),
            }));
        }
        let task = args.get("task_id").and_then(Value::as_i64).ok_or(NO_TASK_ID)?;
        let act = match action {
            "update" => {
                let mut timing = args.clone();
                timing.retain(|name, _| TIMING.contains(&name.as_str()));
                let (content, prompt, profile) = (text("content"), text("ai_prompt"), text("profile"));
                let edit = Edit { content, timing, mode, prompt, profile };
                if edit.is_empty() {
                    return Err(NO_CHANGE.into());
                }
                Act::Update(edit)
            }
            "complete" => {
                let reason = text("reason").filter(|reason| reason.chars().count() >= SHORTEST_REASON);
                Act::Complete(reason.ok_or(NO_REASON)?)
            }
            "pause" => Act::Pause,
            "resume" => Act::Resume,
            _ => Act::Delete,
        };
        Ok(Self::To(task, act))
    }
}

impl Edit {
    fn is_empty(&self) -> bool {
        let Self { content, timing, mode, prompt, profile } = self;
        content.is_none() && timing.is_empty() && mode.is_none() && prompt.is_none() && profile.is_none()
    }

    /// What it does to this task. Without `schedule_type`, the given parts of the time replace those of its schedule.
    pub fn change(self, task: &Task, now: OffsetDateTime, timezone: &str) -> Result<TaskChange, String> {
        let mut timing = self.timing;
        let new_time = !timing.is_empty();
        if let Some(schedule) = task.schedule.as_ref().filter(|_| new_time) {
            complete_timing(&mut timing, schedule, timezone)?;
        }
        let schedule = schedule(&timing, now, timezone)?;
        let scheduled = schedule.is_some() || task.schedule.is_some();
        let mode = self.mode.unwrap_or(task.mode);
        let (prompt, profile) = if mode == TaskMode::Reminder {
            agree(mode, self.prompt.is_some(), self.profile.is_some(), scheduled)?;
            (Some(None), Some(None))
        } else {
            agree(mode, self.prompt.is_some() || task.prompt.is_some(), true, scheduled)?;
            (self.prompt.map(Some), self.profile.map(Some))
        };
        Ok(TaskChange {
            content: self.content,
            schedule: new_time.then_some(schedule),
            mode: self.mode,
            prompt,
            profile,
            outside: false,
            by_owner: false,
        })
    }
}

/// Adds to the timing of an update what the schedule of the task says and the update does not.
fn complete_timing(timing: &mut Map<String, Value>, schedule: &Schedule, timezone: &str) -> Result<(), String> {
    let old = written(schedule);
    let kind = text_arg(&old, "schedule_type");
    if !timing.contains_key("schedule_type") {
        let others = not_for(timing, parts_of(kind).unwrap_or_default());
        if !others.is_empty() {
            return Err(format!(
                "{} {} not go with the {kind} schedule that the task has; to give it another kind, give schedule_type \
                 and everything that belongs to it.",
                and(&others),
                does(&others)
            ));
        }
        for (name, value) in &old {
            timing.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    // A clock time alone would mean today or tomorrow.
    let time = text_arg(timing, "at").trim().to_owned();
    if let Schedule::Once { at } = schedule
        && text_arg(timing, "schedule_type") == "once"
        && clock(&time).is_ok()
    {
        let date = zoned(*at, timezone).0.date();
        timing.insert("at".into(), format!("{date}T{time}").into());
    }
    Ok(())
}

/// The arguments that belong to a schedule of this kind.
pub(crate) fn parts_of(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "once" | "daily" => &["at"],
        "weekly" => &["at", "day_of_week"],
        "monthly" => &["at", "day_of_month"],
        "interval" => &["interval_seconds", "window_start", "window_end"],
        _ => return None,
    })
}

/// The arguments about the time that are not among these.
fn not_for<'a>(args: &'a Map<String, Value>, parts: &[&str]) -> Vec<&'a str> {
    let names = args.keys().map(String::as_str);
    names.filter(|name| TIMING.contains(name) && *name != "schedule_type" && !parts.contains(name)).collect()
}

/// Whether these go together.
fn agree(mode: TaskMode, prompt: bool, profile: bool, scheduled: bool) -> Result<(), String> {
    let name = mode_name(mode);
    if mode == TaskMode::Reminder {
        return match [("ai_prompt", prompt), ("profile", profile)].into_iter().find(|(_, given)| *given) {
            None => Ok(()),
            Some((other, _)) => Err(format!(
                "{other} is not for a reminder; leave it out, or set execution_mode to autonomous_notify or \
                 autonomous_silent."
            )),
        };
    }
    if !prompt {
        return Err(format!("execution_mode {name} needs ai_prompt, which says what is to be done each time."));
    }
    if !scheduled {
        return Err(format!("execution_mode {name} needs a schedule_type, which says when it is to be done."));
    }
    Ok(())
}

fn schedule(args: &Map<String, Value>, now: OffsetDateTime, timezone: &str) -> Result<Option<Schedule>, String> {
    let kind = text_arg(args, "schedule_type");
    if kind.is_empty() {
        return match &not_for(args, &[])[..] {
            [] => Ok(None),
            names => Err(format!(
                "{} {} a schedule_type; give once, daily, weekly, monthly or interval.",
                and(names),
                if names.len() == 1 { "needs" } else { "need" }
            )),
        };
    }
    let others = not_for(args, parts_of(kind).ok_or(NO_SCHEDULE_TYPE)?);
    if !others.is_empty() {
        let (names, does, them) = (and(&others), does(&others), them(&others));
        return Err(format!("{names} {does} not go with schedule_type {kind}; leave {them} out."));
    }

    let missing = |name: &str, form: &str| format!("schedule_type {kind} needs {name}, {form}.");
    let text = |name: &str| args.get(name).and_then(Value::as_str);
    let number = |name: &str| args.get(name).and_then(Value::as_u64);
    let named = |name: &'static str| move |sentence: String| format!("{name}: {sentence}");
    let time = |name: &'static str| text(name).map(|text| clock(text).map_err(named(name))).transpose();
    let at = || time("at")?.ok_or_else(|| missing("at", "such as 09:00"));
    Ok(Some(match kind {
        "once" => {
            let at = text("at").ok_or_else(|| missing("at", "such as 2026-12-28T09:00"))?;
            Schedule::Once { at: moment(at, now, timezone).map_err(named("at"))? }
        }
        "daily" => Schedule::Daily { at: at()? },
        "weekly" => {
            let day = text("day_of_week").and_then(|given| DAYS.iter().find(|(name, _)| *name == given));
            let (_, day) = day.ok_or_else(|| missing("day_of_week", "such as mon"))?;
            Schedule::Weekly { day: *day, at: at()? }
        }
        "monthly" => {
            let day =
                number("day_of_month").and_then(|day| u8::try_from(day).ok()).filter(|day| (1..=31).contains(day));
            Schedule::Monthly { day: day.ok_or_else(|| missing("day_of_month", "from 1 to 31"))?, at: at()? }
        }
        _ => {
            let seconds = number("interval_seconds").and_then(|seconds| u32::try_from(seconds).ok());
            let seconds = seconds.filter(|seconds| (SHORTEST_INTERVAL..=LONGEST_INTERVAL).contains(seconds));
            let window = match (time("window_start")?, time("window_end")?) {
                (Some(from), Some(to)) => Some((from, to)),
                (None, None) => None,
                _ => return Err(HALF_A_WINDOW.into()),
            };
            let seconds = seconds.ok_or_else(|| missing("interval_seconds", "at least 60"))?;
            Schedule::Interval { seconds, window }
        }
    }))
}

/// The arguments that give this schedule, in full.
pub(crate) fn given(schedule: &Schedule, timezone: &str) -> Map<String, Value> {
    let mut args = written(schedule);
    if let Schedule::Once { at } = schedule {
        let (local, _) = zoned(*at, timezone);
        args.insert("at".into(), local.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string().into());
    }
    args
}

/// The arguments that give this schedule. For one time there is no `at`, because an update has to bring a new one.
fn written(schedule: &Schedule) -> Map<String, Value> {
    let clock = |time: Time| Value::from(time.strftime("%H:%M").to_string());
    let mut args = Map::new();
    let mut put = |name: &str, value: Value| drop(args.insert(name.to_owned(), value));
    match *schedule {
        Schedule::Once { .. } => put("schedule_type", "once".into()),
        Schedule::Daily { at } => {
            put("schedule_type", "daily".into());
            put("at", clock(at));
        }
        Schedule::Weekly { day, at } => {
            put("schedule_type", "weekly".into());
            let name = DAYS.iter().find(|(_, of_name)| *of_name == day).map(|(name, _)| *name);
            put("day_of_week", name.into());
            put("at", clock(at));
        }
        Schedule::Monthly { day, at } => {
            put("schedule_type", "monthly".into());
            put("day_of_month", day.into());
            put("at", clock(at));
        }
        Schedule::Interval { seconds, window } => {
            put("schedule_type", "interval".into());
            put("interval_seconds", seconds.into());
            if let Some((from, to)) = window {
                put("window_start", clock(from));
                put("window_end", clock(to));
            }
        }
    }
    args
}

/// Puts the configured profiles into the definition, or takes the argument out when no worker would have a tool.
pub(super) fn name_profiles(defs: &mut [ToolDef], settings: &Settings) {
    let usable: Vec<String> = defs.iter().map(|def| def.name.clone()).collect();
    let Some(def) = defs.iter_mut().find(|def| def.name == TASK) else { return };
    let mut profile = profiles(settings, &usable);
    if profile["enum"].as_array().is_none_or(Vec::is_empty) {
        if let Some(properties) = def.parameters["properties"].as_object_mut() {
            properties.shift_remove("profile");
        }
        return;
    }
    let tools = profile["description"].as_str().unwrap_or_default();
    profile["description"] = format!("Only for the autonomous modes. {tools}").into();
    def.parameters["properties"]["profile"] = profile;
}

impl Toolbox {
    pub(super) async fn task(&self, args: &Map<String, Value>, caller: Caller<'_>) -> ToolOutput {
        self.manage(args, caller).await.unwrap_or_else(|refusal| refusal.told(caller.run, NOT_POSSIBLE))
    }

    async fn manage(&self, args: &Map<String, Value>, caller: Caller<'_>) -> Result<ToolOutput, Refusal> {
        let asked = Asked::read(&self.cleaned(args), caller.said_at, &self.timezone)?;
        let thread = self.chat_thread(caller).await?;
        let judged = self.judged(&asked, thread, caller).await?;
        match asked {
            Asked::Add(draft) => self.add_task(draft, thread, judged.as_ref(), caller).await,
            Asked::List(filter) => {
                let tasks = self.store.tasks_in(thread, filter).await?;
                Ok(list(tasks, filter, &self.timezone, &self.texts))
            }
            Asked::To(id, act) => self.act(id, act, thread, judged.as_ref(), caller).await,
        }
    }

    /// What a judge has said about the call, if one is to be asked: a text from outside is in view, and the call has a
    /// worker act. Refuses what is only the order of such a text, and what cannot be done in any case.
    async fn judged(&self, asked: &Asked, thread: i64, caller: Caller<'_>) -> Result<Option<Judged>, Refusal> {
        if !caller.outside || caller.is_approved {
            return Ok(None);
        }
        let effect = self.effect(asked, thread, caller.said_at).await?;
        let Some(text) = effect.and_then(|effect| effect.to_be_done(&self.timezone)) else { return Ok(None) };
        let judged = self.is_planted(&text, &self.view(caller.run).await?).await;
        if let Some(judged) = judged.as_ref().filter(|judged| judged.decided.is_yes()) {
            let now = OffsetDateTime::now_utc();
            self.store.save_decision(judged, About::Task(None), Some(caller.run), now).await?;
            return Err(PLANTED.into());
        }
        Ok(judged)
    }

    /// Nothing for a call after which no worker does more than before. Refuses what the tool would, and with the same
    /// sentence, so that nobody is asked about it.
    async fn effect(&self, asked: &Asked, thread: i64, said_at: OffsetDateTime) -> Result<Option<Effect>, Refusal> {
        let (id, act) = match asked {
            Asked::List(_) => return Ok(None),
            Asked::Add(draft) => {
                let acts = draft.mode != TaskMode::Reminder;
                if acts {
                    self.usable_profile(draft.profile.as_deref())?;
                }
                self.store.check_add(thread).await?;
                return Ok(acts.then(|| Effect::Adds(draft.clone())));
            }
            Asked::To(id, act) => (*id, act),
        };
        let task = self.task_in(thread, id, *act == Act::Delete).await?;
        let acts = task.mode != TaskMode::Reminder;
        Ok(match (act, task.status) {
            (Act::Update(_) | Act::Resume | Act::Pause, TaskStatus::Completed) => return Err(completed(id)),
            (Act::Resume, TaskStatus::Paused) => {
                self.store.check_resume(id, OffsetDateTime::now_utc(), &self.timezone).await?;
                acts.then_some(Effect::Resumes(task))
            }
            (Act::Update(edit), TaskStatus::Active | TaskStatus::Paused) => {
                let change = self.usable_change(edit.clone(), &task, said_at)?;
                let will_act = change.mode.unwrap_or(task.mode) != TaskMode::Reminder;
                (acts || will_act).then_some(Effect::Changes(task, change))
            }
            // These have less done, or nothing at all because the task stands so already.
            _ => None,
        })
    }

    /// For the owner, whom the settings ask about each call: who else has led to it, and what it does. Nothing if the
    /// owner alone has, or if there is nothing to say of it. An `Err` is the answer to a call that cannot be done, about
    /// which nobody should be asked. `run` is as it is now, and the times of the call count from `said_at`. The text is
    /// the same again only for the same task, marks of the run and `said_at`: another moment can give a relative time
    /// another meaning.
    pub(super) async fn told_to_owner(
        &self,
        args: &Map<String, Value>,
        run: &Run,
        scope: &Scope,
        said_at: OffsetDateTime,
    ) -> Result<Option<String>, String> {
        let thread = scope.worker.as_ref().map_or(run.thread_id, |worker| worker.thread);
        let effect = match Asked::read(args, said_at, &self.timezone) {
            Ok(asked) => self.effect(&asked, thread, said_at).await,
            Err(sentence) => Err(sentence.into()),
        };
        let effect = effect.map_err(|refusal| refusal.told(run.id, NOT_POSSIBLE).text)?;
        Ok(led_by(run).zip(effect).map(|(led_by, effect)| format!("{led_by} {}", effect.told(&self.timezone))))
    }

    async fn add_task(
        &self,
        draft: Draft,
        thread: i64,
        judged: Option<&Judged>,
        caller: Caller<'_>,
    ) -> Result<ToolOutput, Refusal> {
        let asked = AskedBy { run: caller.run, message: caller.message, call: caller.call.to_owned() };
        let id = self.save_task(draft, thread, caller.outside, Some(asked), judged).await?;
        Ok(self.added(id).await?)
    }

    async fn save_task(
        &self,
        draft: Draft,
        thread: i64,
        outside: bool,
        asked: Option<AskedBy>,
        judged: Option<&Judged>,
    ) -> Result<i64, Refusal> {
        if draft.mode != TaskMode::Reminder {
            self.usable_profile(draft.profile.as_deref())?;
        }
        let Draft { content, schedule, mode, prompt, profile } = draft;
        let task = NewTask { thread, content, schedule, mode, prompt, profile, outside, asked };
        let (Added::New(id) | Added::Already(id)) =
            self.store.add_judged_task(task, judged, OffsetDateTime::now_utc(), &self.timezone).await?;
        Ok(id)
    }

    /// Adds a task to a chat thread for the user, who gives the arguments that the model would.
    pub(crate) async fn add_for_user(&self, thread: i64, args: Map<String, Value>) -> Result<i64, Refusal> {
        let now = OffsetDateTime::now_utc();
        match self.read_for_user("add", None, args, now)? {
            Asked::Add(draft) => self.save_task(draft, thread, false, None, None).await,
            Asked::List(_) | Asked::To(..) => Err(Error::Impossible.into()),
        }
    }

    /// As [`Toolbox::add_for_user`], for a change of a task that is the user's.
    pub(crate) async fn change_for_user(&self, task: &Task, args: Map<String, Value>) -> Result<(), Refusal> {
        let now = OffsetDateTime::now_utc();
        match self.read_for_user("update", Some(task.id), args, now)? {
            Asked::To(_, act) => self.apply(task, act, By::Owner, None, now).await.map(drop),
            Asked::Add(_) | Asked::List(_) => Err(Error::Impossible.into()),
        }
    }

    /// Checks the arguments in the way a call of the model is checked, but says what is wrong to a person.
    fn read_for_user(
        &self,
        action: &str,
        task: Option<i64>,
        mut args: Map<String, Value>,
        now: OffsetDateTime,
    ) -> Result<Asked, Refusal> {
        let def = self.defs_at(0).find(|def| def.name == TASK).ok_or(SWITCHED_OFF)?;
        if let Some(name) = ["action", "task_id"].into_iter().find(|name| args.contains_key(*name)) {
            return Err(format!("Leave {name} out; the address says what is to be done.").into());
        }
        if let Some(name) = ["status", "reason"].into_iter().find(|name| args.contains_key(*name)) {
            let sentence = "a task is paused, resumed and completed at addresses of their own";
            return Err(format!("Leave {name} out; {sentence}.").into());
        }
        args.insert("action".into(), action.into());
        if let Some(task) = task {
            args.insert("task_id".into(), task.into());
        }
        let wrong = wrong_args(def, &args)?;
        if !wrong.is_empty() {
            return Err(format!("Correct these fields: {}.", wrong.join("; ")).into());
        }
        if task.is_some()
            && let Some((name, value)) =
                args.iter().find(|(_, value)| value.is_null() || value.as_str().is_some_and(blank))
        {
            return Err(not_away(name, if value.is_null() { "null" } else { "empty" }).into());
        }
        Ok(Asked::read(&self.cleaned(&coerce_args(def, &args)), now, &self.timezone)?)
    }

    /// The answer to a call that has added this task, also when it is made again.
    pub(super) async fn added(&self, id: i64) -> Result<ToolOutput, Error> {
        let task = self.store.task(id).await?.ok_or(Error::Impossible)?;
        Ok(said("Added", &task, &standing(&task, &self.timezone)))
    }

    /// For the worker that a task will start.
    fn usable_profile(&self, profile: Option<&str>) -> Result<(), Refusal> {
        let profile = profile.unwrap_or(DEFAULT_PROFILE);
        let offered = self.offered_profiles(0, TASK);
        if offered.contains(&profile) {
            return Ok(());
        }
        let instead = if offered.is_empty() {
            "set execution_mode to reminder".to_owned()
        } else {
            format!("use one of {}", offered.join(", "))
        };
        Err(format!("A worker with the profile {profile} would have no tool; {instead}.").into())
    }

    async fn act(
        &self,
        id: i64,
        act: Act,
        thread: i64,
        judged: Option<&Judged>,
        caller: Caller<'_>,
    ) -> Result<ToolOutput, Refusal> {
        let task = self.task_in(thread, id, act == Act::Delete).await?;
        let judged = judged.map(|judged| (judged, caller.run));
        let by = if caller.outside {
            By::Outside
        } else if led_by(&self.store.run(caller.run).await?).is_none() {
            By::Owner
        } else {
            By::Work
        };
        self.apply(&task, act, by, judged, caller.said_at).await
    }

    /// The task of this number, if it belongs to the chat thread.
    async fn task_in(&self, thread: i64, id: i64, deleted_too: bool) -> Result<Task, Refusal> {
        let task = self.store.task(id).await?.filter(|task| task.thread_id == thread);
        match task.filter(|task| task.status != TaskStatus::Deleted || deleted_too) {
            Some(task) => Ok(task),
            None => Err(self.unknown(id, thread).await?),
        }
    }

    /// What the edit does to the task. Its worker will have a tool to work with.
    fn usable_change(&self, edit: Edit, task: &Task, now: OffsetDateTime) -> Result<TaskChange, Refusal> {
        let names_worker = edit.mode.is_some() || edit.profile.is_some();
        let change = edit.change(task, now, &self.timezone)?;
        if names_worker && change.mode.unwrap_or(task.mode) != TaskMode::Reminder {
            self.usable_profile(change.profile.as_ref().unwrap_or(&task.profile).as_deref())?;
        }
        Ok(change)
    }

    /// Does this to a task that the one who asks may change. `judged` is what a judge has said about it, and in which run.
    /// The times in it count from `said_at`.
    pub(crate) async fn apply(
        &self,
        task: &Task,
        act: Act,
        by: By,
        judged: Option<(&Judged, i64)>,
        said_at: OffsetDateTime,
    ) -> Result<ToolOutput, Refusal> {
        let now = OffsetDateTime::now_utc();
        let (store, timezone, id) = (&self.store, &self.timezone, task.id);
        let mut effect = String::new();
        if matches!(act, Act::Pause | Act::Complete(_) | Act::Delete)
            && let Some(worker) = store.open_worker_of(task.thread_id, id).await?
        {
            effect = format!(" Its worker {worker} goes on and may still report.");
        }
        // Said as done, because a call that was interrupted and is made again comes here too.
        let already = |state: &str| Ok(ToolOutput::done(format!("Task {id} {state} already.{effect}")));
        let (verb, done) = match (act, task.status) {
            (Act::Delete, TaskStatus::Deleted) => return already("has been deleted"),
            (Act::Delete, _) => ("Deleted", store.delete_task(id).await?),
            (Act::Complete(_), TaskStatus::Completed) => return already("has been completed"),
            (_, TaskStatus::Completed | TaskStatus::Deleted) => {
                return Err(completed(id));
            }
            (Act::Complete(reason), _) => ("Completed", store.complete_task(id, &reason, by == By::Outside).await?),
            (Act::Pause, TaskStatus::Paused) => return already("is paused"),
            (Act::Pause, TaskStatus::Active) => ("Paused", store.pause_task(id).await?),
            (Act::Resume, TaskStatus::Active) => return already("is active"),
            (Act::Resume, TaskStatus::Paused) => ("Resumed", store.resume_task(id, judged, now, timezone).await?),
            (Act::Update(edit), _) => {
                let (outside, by_owner) = (by == By::Outside, by == By::Owner);
                let change = TaskChange { outside, by_owner, ..self.usable_change(edit, task, said_at)? };
                effect = effects(&change, task);
                ("Changed", store.change_task(id, change, judged, now, timezone).await?)
            }
        };
        if !done {
            return Err(Refusal::State(JUST_CHANGED.into()));
        }
        let task = store.task(id).await?.ok_or(Error::Impossible)?;
        let standing = if matches!(verb, "Changed" | "Resumed") { standing(&task, timezone) } else { String::new() };
        let mut output = said(verb, &task, &standing);
        output.text.push_str(&effect);
        Ok(output)
    }

    async fn unknown(&self, id: i64, thread: i64) -> Result<Refusal, Error> {
        let mut known: Vec<i64> = Vec::new();
        for status in [TaskStatus::Active, TaskStatus::Paused] {
            known.extend(self.store.tasks_in(thread, TaskFilter::Only(status)).await?.iter().map(|task| task.id));
        }
        known.sort_unstable();
        // The newest ones, should there be very many.
        let known: Vec<String> =
            known.split_off(known.len().saturating_sub(MOST_LISTED)).iter().map(i64::to_string).collect();
        Ok(match &known[..] {
            [] => format!("There is no task {id} in this conversation, nor any other that is active or paused."),
            [one] => format!("There is no task {id} in this conversation; use {one}."),
            _ => format!("There is no task {id} in this conversation; use one of {}.", known.join(", ")),
        }
        .into())
    }
}

impl Effect {
    /// The task as it will be, for a judge. Nothing if it becomes a reminder, which only shows a text.
    fn to_be_done(&self, timezone: &str) -> Option<String> {
        let (content, prompt, schedule) = match self {
            Self::Adds(draft) => (&draft.content, &draft.prompt, &draft.schedule),
            Self::Resumes(task) => (&task.content, &task.prompt, &task.schedule),
            Self::Changes(task, change) => {
                if change.mode.unwrap_or(task.mode) == TaskMode::Reminder {
                    return None;
                }
                (
                    change.content.as_ref().unwrap_or(&task.content),
                    change.prompt.as_ref().unwrap_or(&task.prompt),
                    change.schedule.as_ref().unwrap_or(&task.schedule),
                )
            }
        };
        let when = schedule.as_ref().map(|schedule| format!(", {}", schedule.describe(timezone))).unwrap_or_default();
        let prompt = flat(prompt.as_ref().unwrap_or(content));
        Some(format!("A worker is to do this by itself{when}: {prompt} (The name of the task: {})", flat(content)))
    }

    fn told(&self, timezone: &str) -> String {
        let when = |schedule: &Schedule| schedule.describe(timezone);
        match self {
            Self::Adds(draft) => {
                let when = draft.schedule.as_ref().map(|schedule| format!(", {}", when(schedule)));
                format!("It adds a task that a worker does by itself{}.", when.unwrap_or_default())
            }
            Self::Resumes(task) => {
                format!("It has a worker do task {} by itself again, which is: {}.", task.id, in_full(task, timezone))
            }
            Self::Changes(task, change) => {
                let new = change.schedule.as_ref().and_then(Option::as_ref);
                let new = new.map(|new| format!(" The new time is: {}.", when(new))).unwrap_or_default();
                let (id, task_now) = (task.id, in_full(task, timezone));
                if task.mode == TaskMode::Reminder {
                    format!("It has a worker do task {id} by itself, which is a reminder: {task_now}.{new}")
                } else {
                    format!("It changes task {id}, which a worker does by itself and is: {task_now}.{new}")
                }
            }
        }
    }
}

/// Not shortened, because it is what the owner says yes to. When it is due next is left out: that changes each time it
/// was due, and the yes would never do.
fn in_full(task: &Task, timezone: &str) -> String {
    let mut text = flat(&task.content);
    if let Some(schedule) = &task.schedule {
        text.push_str(&format!(", {}", schedule.describe(timezone)));
    }
    if task.status == TaskStatus::Paused {
        text.push_str(", paused");
    }
    if task.mode != TaskMode::Reminder {
        let profile = task.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
        let prompt = flat(task.prompt.as_deref().unwrap_or(&task.content));
        text.push_str(&format!("; {}, profile {profile}, ai_prompt: {prompt}", mode_name(task.mode)));
    }
    text.trim_end_matches('.').to_owned()
}

/// Who has led to the run besides the owner. Nothing if the owner alone has.
fn led_by(run: &Run) -> Option<&'static str> {
    Some(match (run.kind == RunKind::Worker, run.is_unasked(), run.outside) {
        (true, _, false) => "A worker asks for this and not you.",
        (true, _, true) => "A worker that has read text from elsewhere asks for this and not you.",
        (false, true, false) => "Work in the background has led to this and no message of yours.",
        (false, true, true) => {
            "Work in the background and text from elsewhere have led to this and no message of yours."
        }
        // The list of tasks in the prompt marks a run too.
        (false, false, true) => {
            "Kuang has read text from elsewhere, in this conversation or in a task of this chat, which may have led to \
             this."
        }
        (false, false, false) => return None,
    })
}

/// Such a task can only be deleted.
fn completed(id: i64) -> Refusal {
    Refusal::State(format!("Task {id} has been completed; add a new one instead."))
}

fn blank(text: &str) -> bool {
    text.trim().is_empty()
}

/// For somebody who may have meant to take something away from a task.
fn not_away(name: &str, what: &str) -> String {
    let instead = match name {
        "ai_prompt" | "profile" => ", or set execution_mode to reminder to take ai_prompt and profile away",
        name if TIMING.contains(&name) => {
            ", or give schedule_type and everything that belongs to it for a new schedule"
        }
        _ => "",
    };
    format!("{name} cannot be {what}; leave it out to keep it{instead}.")
}

/// Marked if the text of the task may say what a text from outside wants.
fn said(verb: &str, task: &Task, standing: &str) -> ToolOutput {
    let content = quoted(&task.content);
    let text = format!("{verb} task {}: {}{standing}.", task.id, content.trim_end_matches('.'));
    ToolOutput { text, ok: true, outside: task.is_uncleared(), file: None }
}

/// What a change does besides what [`said`] shows of the task.
fn effects(change: &TaskChange, before: &Task) -> String {
    let mut effects = Vec::new();
    if let Some(mode) = change.mode {
        effects.push(format!("execution_mode is now {}", mode_name(mode)));
    }
    if let Some(Some(prompt)) = &change.prompt {
        effects.push(format!("ai_prompt is now: {}", quoted(prompt).trim_end_matches('.')));
    }
    if let Some(Some(profile)) = &change.profile {
        effects.push(format!("profile is now {profile}"));
    }
    let gone = [
        ("ai_prompt", change.prompt == Some(None) && before.prompt.is_some()),
        ("profile", change.profile == Some(None) && before.profile.is_some()),
    ];
    let gone: Vec<&str> = gone.into_iter().filter(|(_, gone)| *gone).map(|(name, _)| name).collect();
    if !gone.is_empty() {
        effects.push(format!("{} {} taken away", and(&gone), if gone.len() == 1 { "was" } else { "were" }));
    }
    if effects.is_empty() { String::new() } else { format!(" {}.", effects.join("; ")) }
}

/// When it is due, to be put after something else: `, daily at 09:00, next on Monday 2026-12-28 09:00`
pub(crate) fn standing(task: &Task, timezone: &str) -> String {
    let mut text =
        task.schedule.as_ref().map_or(String::new(), |schedule| format!(", {}", schedule.describe(timezone)));
    let is_once = matches!(task.schedule, Some(Schedule::Once { .. }));
    match (task.status, task.next_at) {
        // The time of one that is due once has been said.
        (TaskStatus::Active, Some(_)) if is_once => {}
        (TaskStatus::Active, Some(next)) => text.push_str(&format!(", next on {}", local(next, timezone))),
        (TaskStatus::Active, None) if is_once => text.push_str(", started and not ended yet"),
        (TaskStatus::Active, None) => {}
        (TaskStatus::Paused, _) => text.push_str(", paused"),
        (TaskStatus::Completed, _) => text.push_str(", completed since"),
        (TaskStatus::Deleted, _) => text.push_str(", deleted since"),
    }
    text
}

pub(crate) fn list(mut tasks: Vec<Task>, filter: TaskFilter, timezone: &str, texts: &WorkerTexts) -> ToolOutput {
    if tasks.is_empty() {
        let status = match filter {
            TaskFilter::All => String::new(),
            TaskFilter::Only(status) => format!("{} ", status_name(status)),
        };
        return ToolOutput::done(format!("There are no {status}tasks in this conversation."));
    }
    // Those that are open in the order in which they are due, then the ones that ended last.
    tasks.sort_by_key(|task| (task.ended_at.is_some(), std::cmp::Reverse(task.ended_at)));
    let more = tasks.len().saturating_sub(MOST_LISTED);
    tasks.truncate(MOST_LISTED);
    let mut chars = TEXT_CHARS;
    let text = loop {
        let mut lines: Vec<String> = tasks.iter().map(|task| listed(task, timezone, texts, chars)).collect();
        if more > 0 {
            lines.push(format!("… and {more} more."));
        }
        let text = lines.join("\n");
        if chars == FEWEST_CHARS || text.chars().count() <= MAX_CHARS {
            break text;
        }
        chars = (chars / 2).max(FEWEST_CHARS);
    };
    ToolOutput {
        text: shorten(&text, MAX_CHARS),
        ok: true,
        outside: tasks.iter().any(|task| task.is_uncleared() || task.result_outside),
        file: None,
    }
}

/// With so many characters of each of its texts.
fn listed(task: &Task, timezone: &str, texts: &WorkerTexts, chars: usize) -> String {
    let text = |text: &str| {
        let text = flat(text);
        let cut = text.char_indices().nth(chars).map(|(end, _)| format!("{}…", &text[..end]));
        without_marks(&cut.unwrap_or(text))
    };
    let timing = match task.status {
        TaskStatus::Active => standing(task, timezone),
        _ => task.schedule.as_ref().map_or(String::new(), |schedule| format!(", {}", schedule.describe(timezone))),
    };
    let status = status_name(task.status);
    let mark = if task.outside { ", from outside text" } else { "" };
    let mut lines = vec![format!("Task {}, {status}{mark}{timing}: {}", task.id, text(&task.content))];
    if task.mode != TaskMode::Reminder {
        let profile = task.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
        let prompt = text(task.prompt.as_deref().unwrap_or(&task.content));
        lines.push(format!("execution_mode {}, profile {profile}, ai_prompt: {prompt}", mode_name(task.mode)));
    }
    if let Some(last) = task.last_fired_at.filter(|_| task.fired > 0) {
        let times = if task.fired == 1 { "time" } else { "times" };
        lines.push(format!("Fired {} {times}, last on {}.", task.fired, local(last, timezone)));
    }
    if let Some(result) = &task.last_result {
        // The mark around the whole list is that of the reason too.
        let finding = task.finding.clone().map(|finding| Finding { outside: false, ..finding });
        let heading = finding.and_then(|finding| texts.heading(&finding));
        let heading = heading.map(|heading| format!("{heading} ")).unwrap_or_default();
        let result = format!("Last result: {heading}{}", without_headings(&text(result)));
        match lines.last_mut().filter(|_| task.fired > 0) {
            Some(line) => line.push_str(&format!(" {result}")),
            None => lines.push(result),
        }
    }
    lines.extend(task.reason.as_ref().map(|reason| format!("Reason: {}", text(reason))));
    lines.join("\n  ")
}

pub(super) fn local(time: OffsetDateTime, timezone: &str) -> String {
    shown(time, timezone, "%A %Y-%m-%d %H:%M")
}

fn status_name(status: TaskStatus) -> &'static str {
    match status {
        TaskStatus::Active => "active",
        TaskStatus::Paused => "paused",
        TaskStatus::Completed => "completed",
        TaskStatus::Deleted => "deleted",
    }
}

fn mode_name(mode: TaskMode) -> &'static str {
    match mode {
        TaskMode::Reminder => "reminder",
        TaskMode::AutonomousNotify => "autonomous_notify",
        TaskMode::AutonomousSilent => "autonomous_silent",
    }
}

fn mode_named(name: &str) -> Option<TaskMode> {
    [TaskMode::Reminder, TaskMode::AutonomousNotify, TaskMode::AutonomousSilent]
        .into_iter()
        .find(|mode| mode_name(*mode) == name)
}

fn does(names: &[&str]) -> &'static str {
    if names.len() == 1 { "does" } else { "do" }
}

fn them(names: &[&str]) -> &'static str {
    if names.len() == 1 { "it" } else { "them" }
}
