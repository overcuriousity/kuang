//! Which changes of tasks need the owner's yes whatever the settings say.
//!
//! A task that has a worker act goes on without anybody there. A run that nobody but a worker, a task or a text from
//! elsewhere may have led to could otherwise keep itself going, or have done later what it may not do now.

use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::engine::scope::Scope;
use crate::store::{Run, RunKind, Task, TaskMode, TaskStatus};
use crate::tools::path::flat;
use crate::tools::tasks::{Act, Asked, NOT_POSSIBLE, mode_name, standing};
use crate::tools::workers::DEFAULT_PROFILE;
use crate::tools::{Refusal, Toolbox};

impl Toolbox {
    /// Why the owner has to be asked about this call of `task`, or nothing if the settings decide. An `Err` is the
    /// answer to a call that cannot be done, about which nobody should be asked. `run` is as it is now.
    pub(super) async fn needs_consent(
        &self,
        args: &Map<String, Value>,
        run: &Run,
        scope: &Scope,
    ) -> Result<Option<String>, String> {
        let Some(origin) = origin(run) else { return Ok(None) };
        let effect = self.effect_to_allow(args, run, scope).await;
        let effect = effect.map_err(|refusal| refusal.told(run.id, NOT_POSSIBLE).text)?;
        Ok(effect.map(|effect| format!("{origin} {effect}")))
    }

    /// What the call does to a task that has a worker act, or would have one.
    async fn effect_to_allow(
        &self,
        args: &Map<String, Value>,
        run: &Run,
        scope: &Scope,
    ) -> Result<Option<String>, Refusal> {
        let now = OffsetDateTime::now_utc();
        let (id, act) = match Asked::read(args, now, &self.timezone)? {
            Asked::Add(draft) if draft.mode != TaskMode::Reminder => {
                self.usable_profile(draft.profile.as_deref())?;
                return Ok(Some("It adds a task that a worker does by itself.".into()));
            }
            Asked::To(id, act @ (Act::Update(_) | Act::Resume)) => (id, act),
            // These add only a text to be shown, or have less done.
            Asked::Add(_) | Asked::List(_) | Asked::To(_, Act::Complete(_) | Act::Pause | Act::Delete) => {
                return Ok(None);
            }
        };
        let thread = scope.worker.as_ref().map_or(run.thread_id, |worker| worker.thread);
        let task = self.task_in(thread, id, false).await?;
        let acts = task.mode != TaskMode::Reminder;
        Ok(match (act, task.status) {
            (Act::Resume, TaskStatus::Paused) if acts => {
                Some(format!("It has a worker do task {id} by itself again, which is: {}.", self.in_full(&task)))
            }
            (Act::Update(edit), TaskStatus::Active | TaskStatus::Paused) => {
                let change = self.usable_change(edit, &task, now)?;
                let will_act = change.mode.unwrap_or(task.mode) != TaskMode::Reminder;
                (acts || will_act).then(|| match acts {
                    true => {
                        format!("It changes task {id}, which a worker does by itself and is: {}.", self.in_full(&task))
                    }
                    false => {
                        format!("It has a worker do task {id} by itself, which is a reminder: {}.", self.in_full(&task))
                    }
                })
            }
            // The tool says where such a task stands and does nothing.
            _ => None,
        })
    }

    /// Not shortened, because it is what the owner says yes to.
    fn in_full(&self, task: &Task) -> String {
        let mut text = format!("{}{}", flat(&task.content), standing(task, &self.timezone));
        if task.mode != TaskMode::Reminder {
            let profile = task.profile.as_deref().unwrap_or(DEFAULT_PROFILE);
            let prompt = flat(task.prompt.as_deref().unwrap_or(&task.content));
            text.push_str(&format!("; {}, profile {profile}, ai_prompt: {prompt}", mode_name(task.mode)));
        }
        text.trim_end_matches('.').to_owned()
    }
}

/// Who has led to the run besides the owner. Nothing if he alone has.
fn origin(run: &Run) -> Option<&'static str> {
    Some(match (run.kind == RunKind::Worker, run.is_unasked(), run.outside) {
        (true, _, false) => "A worker asks for this and not you.",
        (true, _, true) => "A worker that has read text from elsewhere asks for this and not you.",
        (false, true, false) => "Work in the background has led to this and no message of yours.",
        (false, true, true) => {
            "Work in the background and text from elsewhere have led to this and no message of yours."
        }
        (false, false, true) => "Kuang has read text from elsewhere in this conversation, which may have led to this.",
        (false, false, false) => return None,
    })
}
