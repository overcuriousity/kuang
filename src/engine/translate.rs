//! Has a model turn a call in plain words into calls with arguments, before anything is done with it.

use std::time::Instant;

use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::engine::advance::{Advance, CANCELLED, Engine};
use crate::engine::compact::question;
use crate::engine::known::PART_FOR_SKILLS;
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::llm::{Finish, LlmError, Request};
use crate::store::skills::SkillFilter;
use crate::store::{
    Asker, Message, NewMessage, Role, Run, StepEnd, StepKind, StepStatus, TaskFilter, TaskMode, TaskStatus, ToolCall,
    Usage,
};
use crate::tools::defs::{SKILL, TASK, ToolDef};
use crate::tools::invented::invented;
use crate::tools::translate::{Translated, calls, list_of_tasks, read, with_given};

/// How many names of skills the prompt has at most.
const MOST_NAMES: u32 = 100;
/// How often a model is asked for one description.
const ATTEMPTS: u32 = 2;
const AGAIN: &str = "That cannot be used. Answer with the JSON only: one object with the arguments of a call, or an \
array of such objects.";
/// Before what the text of a skill has in it that its description does not.
const NOT_SAID: &str = "The description does not have this:";
const NOT_UNDERSTOOD: &str = "This call could not be understood; make it again in simpler words, with one thing in each \
call.";
const ONLY_WHAT_IS_SAID: &str = "Answer again with the JSON only, and with no number, path, option or command that the \
description does not have, word for word.";
/// Between the names of skills.
const SEPARATOR: &str = ", ";
const TOO_LONG: &str = "This description is too long to be translated; say it in fewer words.";

struct Translation {
    /// The arguments of the calls, or the answer to the call that was described.
    made: Result<Vec<Map<String, Value>>, String>,
    backend: Option<String>,
    usage: Usage,
}

impl Engine {
    /// The step that puts calls with arguments in the place of `call`, or answers it when that cannot be done.
    /// `message` holds the call.
    #[expect(clippy::too_many_arguments, reason = "all of them say which call it is")]
    pub(super) async fn translate(
        &self,
        run: &Run,
        scope: &Scope,
        message: &Message,
        call: &ToolCall,
        tool: &ToolDef,
        description: &str,
        cancel: &CancellationToken,
    ) -> Result<Advance, Error> {
        let (store, redactor) = (&self.parts.store, &self.parts.redactor);
        // Reading the JSON can have uncovered one that was written with escapes.
        let description = redactor.clean(description);
        let input = json!({"tool": tool.name, "description": description});
        let (kind, started) = (StepKind::Translation, StepStatus::Started);
        let step = store.begin_step(run.id, kind, started, "translation", Some(&call.id), &input).await?;
        let began = Instant::now();
        let translated = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            translated = self.translation(run, scope, tool, &description) => Some(translated?),
        };
        let mut end = StepEnd {
            status: StepStatus::Failed,
            output: CANCELLED.to_owned(),
            backend: None,
            usage: Usage::default(),
            outside: false,
            elapsed: began.elapsed(),
        };
        let Some(Translation { made, backend, usage }) = translated else {
            store.end_step(step.id, end, Vec::new()).await?;
            return self.standing(run.id).await;
        };
        (end.backend, end.usage) = (backend, usage);
        match made {
            Ok(arguments) => {
                let arguments = with_given(call, arguments)
                    .into_iter()
                    .map(|args| redactor.clean(&Value::Object(args).to_string()));
                let calls = calls(call, arguments.collect(), &message.tool_calls, |id| redactor.clean(id));
                end.status = StepStatus::Done;
                // `Store::described_with` looks for the ids.
                end.output = Value::from_iter(calls.iter().map(shown)).to_string();
                store.replace_call(step.id, end, message.id, call, &calls).await?;
            }
            Err(sentence) => {
                let sentence = redactor.clean(&sentence);
                end.output.clone_from(&sentence);
                store.end_step(step.id, end, vec![result(call, sentence)]).await?;
            }
        }
        self.standing(run.id).await
    }

    async fn translation(
        &self,
        run: &Run,
        scope: &Scope,
        tool: &ToolDef,
        description: &str,
    ) -> Result<Translation, Error> {
        let mut usage = Usage::default();
        if let Some(args) = list_of_tasks(&tool.name, description) {
            return Ok(Translation { made: Ok(vec![args]), backend: None, usage });
        }
        let parts = &self.parts;
        let numbers = self.numbers(run, scope, tool, description).await?;
        let now = OffsetDateTime::now_utc();
        let prompt = parts.prompts.translation(tool, &numbers, now, &parts.timezone, description);
        let mut messages = vec![question(prompt.ok_or(Error::Impossible)?)];
        let mut backend = None;
        let backends = self.role(&parts.translation, scope);
        let mut refusal = NOT_UNDERSTOOD.to_owned();
        for _ in 0..ATTEMPTS {
            let max_tokens = backends.primary().max_tokens;
            let request = Request { system: "", messages: &messages, tools: &[], max_tokens, schema: None };
            let (completion, name) = match backends.call(&request, &mut |_| {}).await {
                Ok(answered) => answered,
                Err(error) => {
                    let sentence = match error.error {
                        // Its own sentence is about the conversation.
                        LlmError::ContextTooLarge => TOO_LONG.to_owned(),
                        _ => format!("The call could not be translated. {error}"),
                    };
                    let backend = Some(error.backend).filter(|name| !name.is_empty());
                    return Ok(Translation { made: Err(sentence), backend, usage });
                }
            };
            backend = Some(name);
            usage.input = usage.input.saturating_add(completion.usage.input);
            usage.output = usage.output.saturating_add(completion.usage.output);
            // One that was cut off can lack calls, however complete it looks.
            let again = match read(&completion.content).filter(|_| completion.finish != Finish::Length) {
                Some(Translated::Calls(calls)) => {
                    let of_skills = calls.iter().filter(|_| tool.name == SKILL);
                    match of_skills.filter_map(|args| invented(args, description)).next() {
                        None => return Ok(Translation { made: Ok(calls), backend, usage }),
                        Some(piece) => {
                            refusal = format!(
                                "The skill could not be written down without this, which the description does not \
                                 have: {piece}\nIf it belongs there, describe it again with every command, path and \
                                 number, word for word."
                            );
                            format!("{NOT_SAID} {piece}\n{ONLY_WHAT_IS_SAID}")
                        }
                    }
                }
                Some(Translated::Refused(sentence)) => {
                    return Ok(Translation { made: Err(sentence), backend, usage });
                }
                None => {
                    NOT_UNDERSTOOD.clone_into(&mut refusal);
                    AGAIN.to_owned()
                }
            };
            messages.push(Message { role: Role::Assistant, ..question(parts.redactor.clean(&completion.content)) });
            messages.push(question(parts.redactor.clean(&again)));
        }
        Ok(Translation { made: Err(refusal), backend, usage })
    }

    /// A sentence with the numbers of the tasks or workers that a call of the run may name, or with the names of skills.
    async fn numbers(&self, run: &Run, scope: &Scope, tool: &ToolDef, description: &str) -> Result<String, Error> {
        let store = &self.parts.store;
        if tool.name == SKILL {
            return self.names_of_skills(scope, description).await;
        }
        let (what, numbers): (_, Vec<String>) = if tool.name == TASK {
            let thread = scope.worker.as_ref().map_or(run.thread_id, |worker| worker.thread);
            let tasks = store.tasks_in(thread, TaskFilter::Only(TaskStatus::Active)).await?;
            // The text of a task can be from outside, so only its kind is told.
            let kind = |mode| if mode == TaskMode::Reminder { "reminder" } else { "autonomous" };
            ("active tasks", tasks.iter().map(|task| format!("{} ({})", task.id, kind(task.mode))).collect())
        } else {
            let asker = if scope.worker.is_some() { Asker::Worker(run.id) } else { Asker::Chat(run.thread_id) };
            let known = store.known_workers(asker).await?;
            let open = known.iter().filter(|worker| !worker.status.has_ended());
            ("open workers", open.map(|worker| worker.worker.to_string()).collect())
        };
        if numbers.is_empty() {
            return Ok(format!("There are no {what}."));
        }
        Ok(format!("Numbers of the {what}: {}.", numbers.join(", ")))
    }
}

impl Engine {
    /// A sentence with the names of all skills if there is room for them, or else first with those that have to do with
    /// the description.
    async fn names_of_skills(&self, scope: &Scope, description: &str) -> Result<String, Error> {
        let store = &self.parts.store;
        let filter = SkillFilter { usable: true, limit: Some(MOST_NAMES + 1), state: None };
        let skills = store.skills(&filter).await?;
        if skills.is_empty() {
            return Ok("There are no skills yet.".to_owned());
        }
        let room = self.role(&self.parts.translation, scope).primary().context_size / PART_FOR_SKILLS * 3;
        let length = |name: &str| name.len() + SEPARATOR.len();
        let all: usize = skills.iter().map(|skill| length(&skill.name)).sum();
        let mut names: Vec<String> = skills.into_iter().map(|skill| skill.name).collect();
        if names.len() <= MOST_NAMES as usize && all <= room as usize {
            return Ok(format!("Names of the skills there are: {}.", names.join(SEPARATOR)));
        }
        let mut ranked = Vec::new();
        for found in self.parts.search.skills(description, MOST_NAMES as usize).await? {
            ranked.extend(store.skill_with_id(found.item).await?.map(|skill| skill.name));
        }
        names.retain(|name| !ranked.contains(name));
        ranked.append(&mut names);
        let mut left = room as usize;
        ranked.retain(|name| {
            let fits = length(name) <= left;
            left -= if fits { length(name) } else { 0 };
            fits
        });
        ranked.truncate(MOST_NAMES as usize);
        Ok(format!("Names of some of the skills there are: {}.", ranked.join(SEPARATOR)))
    }
}

/// A call as the output of the step has it.
fn shown(call: &ToolCall) -> Value {
    let arguments = serde_json::from_str(&call.arguments).unwrap_or_else(|_| Value::from(call.arguments.as_str()));
    json!({"id": call.id, "arguments": arguments})
}

fn result(call: &ToolCall, content: String) -> NewMessage {
    NewMessage {
        role: Role::Tool,
        content,
        tool_calls: Vec::new(),
        call_id: Some(call.id.clone()),
        hidden: false,
        outside: false,
    }
}
