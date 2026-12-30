//! What a call of the tool `task` does, for the owner or a judge who is asked about it.

use crate::background::schedule::Schedule;
use crate::store::{Run, RunKind, Task, TaskChange, TaskMode, TaskStatus};
use crate::tools::path::flat;
use crate::tools::tasks::{Draft, mode_name};
use crate::tools::workers::DEFAULT_PROFILE;

pub(super) enum Effect {
    Lists,
    Adds(Draft),
    Resumes(Task),
    Changes(Task, TaskChange),
    Pauses(Task),
    Completes(Task),
    Deletes(Task),
    /// The task is this already.
    Nothing(i64, &'static str),
}

/// What a worker is to do by itself.
pub(super) struct Work {
    pub(super) content: String,
    pub(super) prompt: Option<String>,
    schedule: Option<Schedule>,
    profile: String,
    /// If it is another one than now.
    profile_before: Option<String>,
}

impl Effect {
    /// The task as it will be, for a judge. Nothing if no worker does more than before.
    pub(super) fn work(self) -> Option<Work> {
        let (task, change) = match self {
            Self::Adds(Draft { content, schedule, mode, prompt, profile }) => {
                let profile = profile.unwrap_or_else(|| DEFAULT_PROFILE.to_owned());
                let work = Work { content, prompt, schedule, profile, profile_before: None };
                return (mode != TaskMode::Reminder).then_some(work);
            }
            Self::Resumes(task) => (task, TaskChange::default()),
            Self::Changes(task, change) => (task, change),
            Self::Lists | Self::Pauses(_) | Self::Completes(_) | Self::Deletes(_) | Self::Nothing(..) => return None,
        };
        let profile = profile_after(&task, &change)?.to_owned();
        let profile_before = profile_of(&task).filter(|before| *before != profile).map(str::to_owned);
        Some(Work {
            content: change.content.unwrap_or(task.content),
            prompt: change.prompt.unwrap_or(task.prompt),
            schedule: change.schedule.unwrap_or(task.schedule),
            profile,
            profile_before,
        })
    }

    pub(super) fn told(&self, timezone: &str) -> String {
        let when = |schedule: &Option<Schedule>| {
            schedule.as_ref().map(|schedule| format!(", {}", schedule.describe(timezone))).unwrap_or_default()
        };
        let which = |task: &Task| format!("task {}, which is: {}", task.id, in_full(task, timezone));
        match self {
            Self::Lists => "It lists tasks and changes none.".into(),
            Self::Adds(draft) if draft.mode == TaskMode::Reminder => {
                format!("It adds a reminder{}.", when(&draft.schedule))
            }
            Self::Adds(draft) => {
                let profile = draft.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
                let when = when(&draft.schedule);
                format!("It adds a task that a worker with the profile {profile} does by itself{when}.")
            }
            Self::Resumes(task) if task.mode == TaskMode::Reminder => format!("It resumes {}.", which(task)),
            Self::Resumes(task) => {
                format!("It has a worker do task {} by itself again, which is: {}.", task.id, in_full(task, timezone))
            }
            Self::Changes(task, change) => changes(task, change, timezone),
            Self::Pauses(task) => format!("It pauses {}.", which(task)),
            Self::Completes(task) => format!("It completes {}.", which(task)),
            Self::Deletes(task) => format!("It deletes {}.", which(task)),
            Self::Nothing(id, state) => format!("It changes nothing, because task {id} is {state} already."),
        }
    }
}

impl Work {
    pub(super) fn told(&self, timezone: &str) -> String {
        let Self { content, prompt, schedule, profile, profile_before } = self;
        let when = schedule.as_ref().map(|schedule| format!(", {}", schedule.describe(timezone))).unwrap_or_default();
        let before = profile_before.as_ref().map(|before| format!(", before that {before},")).unwrap_or_default();
        let prompt = flat(prompt.as_ref().unwrap_or(content));
        let name = flat(content);
        format!(
            "A worker with the profile {profile}{before} is to do this by itself{when}: {prompt} (The name of the task: \
             {name})"
        )
    }
}

fn changes(task: &Task, change: &TaskChange, timezone: &str) -> String {
    let (id, now) = (task.id, in_full(task, timezone));
    let (before, after) = (profile_of(task), profile_after(task, change));
    let mut text = match (before, after) {
        (None, Some(profile)) => {
            format!("It has a worker with the profile {profile} do task {id} by itself, which is a reminder: {now}.")
        }
        (None, None) => format!("It changes task {id}, which is a reminder: {now}."),
        (Some(_), _) => format!("It changes task {id}, which a worker does by itself and is: {now}."),
    };
    if let Some(Some(schedule)) = &change.schedule {
        text.push_str(&format!(" The new time is: {}.", schedule.describe(timezone)));
    }
    match (before, after) {
        (Some(before), Some(after)) if before != after => text.push_str(&format!(" The new profile is: {after}.")),
        (Some(_), None) => text.push_str(" It becomes a reminder."),
        _ => {}
    }
    text
}

/// Of its worker, if one does it.
fn profile_of(task: &Task) -> Option<&str> {
    (task.mode != TaskMode::Reminder).then(|| task.profile.as_deref().unwrap_or(DEFAULT_PROFILE))
}

fn profile_after<'a>(task: &'a Task, change: &'a TaskChange) -> Option<&'a str> {
    let profile = change.profile.as_ref().unwrap_or(&task.profile);
    let acts = change.mode.unwrap_or(task.mode) != TaskMode::Reminder;
    acts.then(|| profile.as_deref().unwrap_or(DEFAULT_PROFILE))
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
    if let Some(profile) = profile_of(task) {
        let prompt = flat(task.prompt.as_deref().unwrap_or(&task.content));
        text.push_str(&format!("; {}, profile {profile}, ai_prompt: {prompt}", mode_name(task.mode)));
    }
    text.trim_end_matches('.').to_owned()
}

/// What a task does, for a judge.
pub(crate) fn told_to_judge(task: &Task, timezone: &str) -> String {
    let work = Effect::Resumes(task.clone()).work();
    work.map_or_else(|| flat(&task.content), |work| work.told(timezone))
}

/// Who has led to the run besides the owner. Nothing if the owner alone has.
pub(super) fn led_by(run: &Run) -> Option<&'static str> {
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
