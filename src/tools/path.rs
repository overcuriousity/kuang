//! The one way a tool call is carried out, however it was produced.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::{Captures, Regex};
use serde_json::{Map, Value};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

use crate::checks::{asks_for_status, changes};
use crate::config::{Permission, Settings};
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::sandbox::LEFT_RUNNING;
use crate::store::{
    NewMessage, Question, Role, Run, RunKind, RunStatus, STOPPED_WHILE_RUNNING, Step, StepEnd, StepKind, StepStatus,
    Store, ToolCall, Usage,
};
use crate::tools::args::{check_args, coerce_args, parse_args};
use crate::tools::defs::{APPEND_MEMORY, RECALL, SEND_FILE, SKILL, TASK, ToolDef, WORKER_DELEGATION};
use crate::tools::redact::Redactor;
use crate::tools::workers::{MOST_HOPS, MOST_OPEN};
use crate::tools::{CANCELLED, Caller, ToolOutput, Toolbox, translate};

const SAME_RESULT: &str = "This call has given the same result twice; do something else or answer.";
pub(crate) const DECLINED: &str = "The owner declined this call.";
const ASKED_ANEW: &str = "The task has changed since you were asked, so you are asked again.";
const NO_OWNER: &str =
    "This call needs the approval of the owner, who is not part of this conversation; go on without it.";
/// The others would open the workspace, the tasks, the memories and the skills of the owner.
const GUEST_TOOLS: [&str; 2] = ["search_web", "fetch_url"];
/// Calls of these are the business of the chat itself, however many rounds it has made.
const NOT_FOR_WORKERS: [&str; 6] = [WORKER_DELEGATION, TASK, APPEND_MEMORY, RECALL, SKILL, SEND_FILE];
const LINE_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The call has its result, which may be a refusal or an error.
    Done,
    NeedsApproval,
    /// The run was stopped; nothing more is to be done for this call.
    Cancelled,
}

#[derive(Debug, Clone)]
pub enum Event {
    Queued,
    Started,
    Delta(String),
    DraftDropped,
    ToolStarted {
        step: i64,
        line: String,
    },
    ToolEnded {
        step: i64,
        ok: bool,
    },
    ApprovalNeeded {
        step: i64,
        line: String,
        /// Who has led to it besides the owner, and what it does.
        why: Option<String>,
    },
    Reply {
        message: i64,
        markdown: String,
    },
    /// The answer is there, and a check of it begins.
    Checking {
        message: i64,
    },
    /// A check has found that an answer claims what did not happen. If the answer is corrected, that comes after this.
    /// Without questions, the answer only repeats an earlier one, and is always corrected.
    Checked {
        message: i64,
        questions: Vec<Question>,
    },
    /// The owner has said whether a check of an answer was right. These are the questions that still stand.
    Marked {
        message: i64,
        questions: Vec<Question>,
    },
    Ended {
        status: RunStatus,
        error: Option<String>,
    },
    /// The workers of the thread have changed, or an approval that one of them waits for. It belongs to no run, so its
    /// envelope names 0.
    Background,
}

#[derive(Debug, Clone)]
pub struct Envelope {
    pub thread: i64,
    pub run: i64,
    pub event: Event,
}

pub type Events = oc_kit::sse::Broadcaster<Envelope>;

pub struct ToolPath {
    store: Store,
    tools: Toolbox,
    settings: Arc<Settings>,
    redactor: Redactor,
    events: Events,
}

impl ToolPath {
    pub fn new(store: Store, tools: Toolbox, settings: Arc<Settings>, redactor: Redactor, events: Events) -> Self {
        Self { store, tools, settings, redactor, events }
    }

    pub(crate) fn toolbox(&self) -> &Toolbox {
        &self.tools
    }

    /// Every tool that some run can have used.
    pub fn tools(&self) -> &[ToolDef] {
        self.tools.defs()
    }

    /// The tools as the model is told of them in a run.
    pub(crate) fn shown(&self, scope: &Scope) -> Vec<ToolDef> {
        let plain = |def: &ToolDef| scope.plain_calls.then(|| translate::plain(def)).flatten();
        self.defs(scope).map(|def| plain(def).unwrap_or_else(|| def.clone())).collect()
    }

    /// The tool and what is to be done with it, for a call that has to be translated before it can be made.
    pub(crate) fn described(&self, scope: &Scope, call: &ToolCall) -> Option<(&ToolDef, String)> {
        let description = translate::description(call).filter(|_| scope.plain_calls)?;
        Some((self.defs(scope).find(|def| def.name == call.name)?, description))
    }

    /// The tools that can be called in a run, with all their arguments.
    pub fn defs(&self, scope: &Scope) -> impl Iterator<Item = &ToolDef> {
        self.tools.defs_at(scope.depth).filter(|def| self.may_use(scope, &def.name))
    }

    /// Whether the run may call the tool, if there is one of this name.
    pub fn may_use(&self, scope: &Scope, tool: &str) -> bool {
        let of_profile = |name: &String| {
            self.settings.profile(name).is_some_and(|profile| profile.tools.iter().any(|allowed| allowed == tool))
        };
        (scope.owner || GUEST_TOOLS.contains(&tool))
            && scope.profile.as_ref().is_none_or(of_profile)
            && (tool != WORKER_DELEGATION || scope.can_start_workers())
            // One that reads pages is better off without what the owner has said.
            && (tool != RECALL || scope.kind != RunKind::Worker)
            // The user reads what the chat says, and a worker has no place there to put a file.
            && (tool != SEND_FILE || scope.kind != RunKind::Worker)
            && self.permission(tool) != Permission::Deny
    }

    /// Why the run has to leave this call to workers. Never for one that could not start any now.
    async fn limited(&self, run: &Run, scope: &Scope, tool: &str) -> Result<Option<String>, Error> {
        let limit = scope.inline_rounds;
        let counts = limit > 0
            && !NOT_FOR_WORKERS.contains(&tool)
            && scope.kind != RunKind::Worker
            && scope.hops < MOST_HOPS
            && self.defs(scope).any(|def| def.name == WORKER_DELEGATION);
        if !counts
            || self.store.rounds_of_calls(run.id, NOT_FOR_WORKERS).await? < limit
            || self.store.open_worker_count(run.thread_id).await? >= MOST_OPEN
        {
            return Ok(None);
        }
        let rounds = if limit == 1 { "round" } else { "rounds" };
        Ok(Some(format!(
            "This answer has made {limit} {rounds} of calls; give the rest to worker_delegation in one piece and end \
             your answer."
        )))
    }

    pub(crate) fn has_profile(&self, name: &str) -> bool {
        self.settings.profile(name).is_some()
    }

    pub fn is_owner(&self, username: &str) -> bool {
        self.settings.is_owner(username)
    }

    /// `message` is the one that holds the call. Nothing guards against a second caller for the same run; there must be
    /// only one at a time.
    pub async fn execute(
        &self,
        run: &Run,
        scope: &Scope,
        message: i64,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> Result<Outcome, Error> {
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        match self.carry_out(run, scope, message, call, cancel).await {
            Err(Error::RunEnded) => Ok(Outcome::Cancelled),
            done => done,
        }
    }

    /// False when the step no longer waits for a decision, so that this one changed nothing.
    pub async fn decide(&self, step: i64, allow: bool) -> Result<bool, Error> {
        if allow {
            return self.store.approve_step(step).await;
        }
        let Some((run, thread)) = self.store.decline_step(step, DECLINED).await? else { return Ok(false) };
        self.events.send(Envelope { thread, run, event: Event::ToolEnded { step, ok: false } });
        Ok(true)
    }

    async fn carry_out(
        &self,
        run: &Run,
        scope: &Scope,
        message: i64,
        call: &ToolCall,
        cancel: &CancellationToken,
    ) -> Result<Outcome, Error> {
        // Cleaned here and wherever the call is saved, so that the two still match.
        let id = self.redactor.clean(&call.id);
        // Only an open step can be this call's: some servers give the same id again in a later answer.
        let open = self.store.open_steps(run.id).await?;
        let earlier = open.iter().find(|s| s.kind == StepKind::Tool && s.call_id.as_deref() == Some(&id));
        let mut is_approved = false;
        let approved = match earlier.map(|step| (step.id, step.status)) {
            None => None,
            Some((id, StepStatus::Approved)) => {
                is_approved = true;
                Some(id)
            }
            Some((id, StepStatus::Waiting)) if earlier.is_some_and(|step| self.needs_no_yes(step)) => Some(id),
            Some((_, StepStatus::Waiting)) => return Ok(Outcome::NeedsApproval),
            // It may be running or have run, so it is never run from here.
            Some(_) => return Err(Error::Impossible),
        };

        let name = self.redactor.clean(&call.name);
        let parsed = parse_args(&call.arguments);
        // Before anything is asked or checked, because the settings can have changed since it was made, and a refusal
        // would be untrue.
        if let Some(made) = self.store.made_by(run.id, Some(message), &id).await? {
            let input = parsed.map_or_else(|_| Value::String(call.arguments.clone()), Value::Object);
            let input = self.redacted(&input);
            let step = match approved {
                Some(step) => step,
                None => self.begin(run, StepStatus::Started, &name, &id, &input).await?,
            };
            self.send(run, Event::ToolStarted { step, line: line(&name, &input) });
            let ToolOutput { text, outside, .. } = self.tools.answer_for(made).await?;
            let text = self.redactor.clean(&text);
            let content = if outside { marked(&name, &text) } else { text.clone() };
            let end = ended(StepStatus::Done, text, outside, Duration::ZERO);
            if !self.store.end_step(step, end, vec![answer(&id, content, outside)]).await? {
                return Ok(Outcome::Cancelled);
            }
            self.send(run, Event::ToolEnded { step, ok: true });
            return Ok(Outcome::Done);
        }
        // What the owner has approved is not taken back.
        let limited = if approved.is_none() { self.limited(run, scope, &call.name).await? } else { None };
        let checked = self.usable(&call.name, scope).and_then(|def| {
            if let Some(sentence) = limited {
                return Err(sentence);
            }
            let args = parsed.as_ref().map_err(Clone::clone)?;
            if scope.plain_calls && translate::describes(&def.name, args) {
                return Err(translate::not_alone(&def.name).into());
            }
            check_args(def, args)?;
            Ok((def, coerce_args(def, args)))
        });
        let input = match (&checked, parsed) {
            (Ok((_, args)), _) => Value::Object(args.clone()),
            (Err(_), Ok(args)) => Value::Object(args),
            (Err(_), Err(_)) => Value::String(call.arguments.clone()),
        };
        let input = self.redacted(&input);

        // What the owner has approved is not taken back here either.
        if approved.is_none() && self.gives_the_same(run, &name, &input).await? {
            self.store.reject_call(run.id, &name, &id, &input, SAME_RESULT).await?;
            return Ok(Outcome::Done);
        }

        let (def, args) = match checked {
            Ok(checked) => checked,
            Err(sentence) => {
                let sentence = self.redactor.clean(&sentence);
                let saved = match approved {
                    Some(step) => {
                        let end = ended(StepStatus::Failed, sentence.clone(), false, Duration::ZERO);
                        self.store.end_step(step, end, vec![answer(&id, sentence, false)]).await?
                    }
                    None => {
                        self.store.reject_call(run.id, &name, &id, &input, &sentence).await?;
                        true
                    }
                };
                return Ok(if saved { Outcome::Done } else { Outcome::Cancelled });
            }
        };
        let line = line(&def.name, &input);

        let shown = earlier.filter(|_| approved.is_some());
        // A time such as `09:00` means what it meant when the owner was asked.
        let mut said_at = shown.map_or_else(OffsetDateTime::now_utc, |step| step.started_at);
        // The tool refuses an approved call with the same sentence.
        let mut why = match self.told_to_owner(run, scope, def, &args, said_at).await? {
            Err(_) if approved.is_some() => Ok(None),
            why => why,
        };
        // The task can have changed since the owner was asked, and the yes was not for that. A kill before the new
        // question leaves a call without a step, which is asked about as any other.
        let outdated = shown.filter(|step| why.as_ref().is_ok_and(|why| why.is_some() && *why != step.why));
        if let Some(step) = outdated {
            // The new question is about the times as they are now, and the next yes is for those.
            said_at = OffsetDateTime::now_utc();
            why = self.told_to_owner(run, scope, def, &args, said_at).await?;
            let end = ended(StepStatus::Failed, ASKED_ANEW.to_owned(), false, Duration::ZERO);
            if !self.store.end_step(step.id, end, Vec::new()).await? {
                return Ok(Outcome::Cancelled);
            }
            self.send(run, Event::ToolEnded { step: step.id, ok: false });
        }
        let why = match why {
            Ok(why) => why,
            Err(sentence) => {
                let sentence = self.redactor.clean(&sentence);
                self.store.reject_call(run.id, &name, &id, &input, &sentence).await?;
                return Ok(Outcome::Done);
            }
        };
        let approved = approved.filter(|_| outdated.is_none());

        let step = match approved {
            Some(step) => {
                let has_started = if is_approved {
                    self.store.start_step(step).await?
                } else {
                    self.store.start_waiting_step(step).await?
                };
                if !has_started {
                    return Ok(Outcome::Cancelled);
                }
                step
            }
            None if self.permission(&def.name) == Permission::Ask => {
                // Nobody could answer, and the run would wait for ever.
                if !scope.owner {
                    self.store.reject_call(run.id, &name, &id, &input, NO_OWNER).await?;
                    return Ok(Outcome::Done);
                }
                let step = self.store.begin_question(run.id, &name, &id, &input, why.as_deref(), said_at).await?.id;
                self.send(run, Event::ApprovalNeeded { step, line, why });
                return Ok(Outcome::NeedsApproval);
            }
            None => self.begin(run, StepStatus::Started, &name, &id, &input).await?,
        };
        self.send(run, Event::ToolStarted { step, line });

        // Read now, because an earlier call of the same answer may have brought outside content in.
        let caller = {
            let outside = self.store.run(run.id).await?.outside;
            let context_size = self.settings.context_size(scope.backend.as_deref());
            Caller { scope, outside, is_approved, said_at, run: run.id, message, call: &id, context_size }
        };
        let began = Instant::now();
        let output = self.tools.run(&def.name, &args, caller, cancel).await;
        let elapsed = began.elapsed();

        let interrupted = !output.ok && cancel.is_cancelled();
        let (status, mut text, outside) = match (interrupted, def.read_only) {
            (true, true) => (StepStatus::Failed, CANCELLED.to_owned(), false),
            (true, false) => (StepStatus::Unknown, STOPPED_WHILE_RUNNING.to_owned(), false),
            (false, _) => {
                let status = if output.ok { StepStatus::Done } else { StepStatus::Failed };
                (status, self.redactor.clean(&output.text), output.outside)
            }
        };
        // Our own sentence has replaced what the tool said, and this part of it must not get lost.
        if interrupted && output.text.contains(LEFT_RUNNING) {
            text = format!("{text} {LEFT_RUNNING}");
        }
        let content = if outside { marked(&def.name, &text) } else { text.clone() };
        let end = ended(status, text, outside, elapsed);
        let messages = vec![answer(&id, content, outside)];
        let saved = match output.file.filter(|_| status == StepStatus::Done) {
            Some(file) => self.store.end_step_with_file(step, end, messages, &file).await?,
            None => self.store.end_step(step, end, messages).await?,
        };
        if !saved {
            return Ok(Outcome::Cancelled);
        }
        self.send(run, Event::ToolEnded { step, ok: status == StepStatus::Done });
        Ok(if interrupted { Outcome::Cancelled } else { Outcome::Done })
    }

    /// Whether the last two calls like this one in the run that ended well had the same result, with nothing changed since
    /// the first. One that has failed may work the next time.
    async fn gives_the_same(&self, run: &Run, name: &str, input: &Value) -> Result<bool, Error> {
        // A command can wait for something, and so can a look at the workers.
        if name == "execute_shell" || asks_for_status(name, input) {
            return Ok(false);
        }
        let results = self.store.results_of(run.id, name).await?;
        let mut alike = results.iter().filter(|of| of.input == *input);
        let (Some(last), Some(before)) = (alike.next(), alike.next()) else { return Ok(false) };
        if last.output != before.output {
            return Ok(false);
        }
        let since = self.store.calls_done_after(run.id, before.seq).await?;
        Ok(!since.iter().any(|(tool, given)| changes(tool, given) && (tool != name || given != input)))
    }

    /// What the owner is to be told of a call that the settings ask about, as [`Toolbox::told_to_owner`] gives it.
    async fn told_to_owner(
        &self,
        run: &Run,
        scope: &Scope,
        def: &ToolDef,
        args: &Map<String, Value>,
        said_at: OffsetDateTime,
    ) -> Result<Result<Option<String>, String>, Error> {
        if def.name != TASK || self.permission(&def.name) != Permission::Ask {
            return Ok(Ok(None));
        }
        // Read now, because an earlier call of the same answer may have brought outside content in.
        let now = self.store.run(run.id).await?;
        Ok(self.tools.told_to_owner(args, &now, scope, said_at).await.map(Some))
    }

    /// Whether this step waits for the owner, who is no longer to be asked: before an update some calls of `task` were
    /// asked about whatever the settings said. Nobody has approved such a call, so it is then judged as any other.
    pub(crate) fn needs_no_yes(&self, step: &Step) -> bool {
        step.status == StepStatus::Waiting && step.name == TASK && self.permission(TASK) != Permission::Ask
    }

    fn permission(&self, name: &str) -> Permission {
        self.settings.tools.get(name).copied().unwrap_or_default()
    }

    fn usable(&self, name: &str, scope: &Scope) -> Result<&ToolDef, String> {
        self.defs(scope).find(|def| def.name == name).ok_or_else(|| {
            let names: Vec<&str> = self.defs(scope).map(|def| def.name.as_str()).collect();
            if names.is_empty() {
                format!("The tool {name} is not available; answer without tools.")
            } else {
                format!("The tool {name} is not available; use one of {}.", names.join(", "))
            }
        })
    }

    async fn begin(
        &self,
        run: &Run,
        status: StepStatus,
        name: &str,
        call_id: &str,
        input: &Value,
    ) -> Result<i64, Error> {
        let step = self.store.begin_step(run.id, StepKind::Tool, status, name, Some(call_id), input).await?;
        Ok(step.id)
    }

    fn send(&self, run: &Run, event: Event) {
        self.events.send(Envelope { thread: run.thread_id, run: run.id, event });
    }

    fn redacted(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => self.redactor.clean(text).into(),
            Value::Number(number) => {
                let text = number.to_string();
                let clean = self.redactor.clean(&text);
                if clean == text { value.clone() } else { clean.into() }
            }
            Value::Array(items) => items.iter().map(|item| self.redacted(item)).collect(),
            Value::Object(entries) => Value::Object(
                entries
                    .iter()
                    .map(|(key, item)| (self.redactor.clean(key), self.redacted(item)))
                    .collect::<Map<_, _>>(),
            ),
            Value::Null | Value::Bool(_) => value.clone(),
        }
    }
}

/// Before what the user has said in a recording, which counts as typed.
pub(crate) const VOICE: &str = "[Voice message] ";
/// In the place of what the user has said when nobody knows it.
pub(crate) const UNHEARD: &str = "[Voice message that could not be transcribed]";
/// What [`marked`] puts around an attachment. In a message of a user, that follows what was typed.
pub(crate) const ATTACHMENT: (&str, &str) = ("<outside source=\"attachment\">", "</outside>");

/// Wraps content from elsewhere so that the model can tell it apart; the text cannot end the wrapping itself.
pub fn marked(source: &str, text: &str) -> String {
    static CLOSING: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r"(?i)<([\s{UNSEEN}]*/[\s{UNSEEN}]*outside)")));
    let text: Cow<'_, str> = CLOSING.replace_all(text, "&lt;$1");
    format!("<outside source=\"{source}\">{text}</outside>")
}

/// The text with nothing left in it that begins or ends the wrapping of [`marked`].
pub(crate) fn without_marks(text: &str) -> String {
    static MARKS: LazyLock<Regex> = LazyLock::new(|| pattern(&format!(r"(?i)<([\s{UNSEEN}/]*outside)")));
    MARKS.replace_all(text, "&lt;$1").into_owned()
}

/// The text with no line left in it that begins like the messages of the system about workers and tasks, whatever
/// Markdown or unseen characters are around the words. The backslash is not seen where Markdown is shown.
pub(crate) fn without_headings(text: &str) -> String {
    static HEADING: LazyLock<Regex> = LazyLock::new(|| heading(&["worker", "workflow", "task"], r"\d"));
    HEADING.replace_all(text, r"$1\$2").into_owned()
}

/// A line that begins with a bracket and one of the words, whatever Markdown or unseen characters are around them. What
/// is before the bracket is the first group, the rest the second one.
pub(crate) fn heading(words: &[&str], after: &str) -> Regex {
    let unseen = format!(r"{UNSEEN}\p{{Cc}}\x{{2800}}");
    let words: Vec<String> = words
        .iter()
        .map(|word| word.chars().map(String::from).collect::<Vec<_>>().join(&format!("[{unseen}]*")))
        .collect();
    let line = r"(?:^|[\n\r\x0b\x0c\x{85}\x{2028}\x{2029}])";
    let before = format!(r#"(?:[\s{unseen}*_`~#>+|:-]|[0-9]+[.)]\s|<outside source="[^"<>]*">)*"#);
    let around = format!(r"[\s{unseen}*_`~#:.-]*");
    pattern(&format!(r"(?i)({line}{before})(\[{around}(?:{}){around}{after})", words.join("|")))
}

/// Characters that take no room or change the order of those around them.
pub(crate) const UNSEEN: &str = r"\p{Cf}\p{Default_Ignorable_Code_Point}";

/// Every character that a reader would not see, would take for a plain blank, or that changes the order of the others.
pub(crate) static HIDDEN: LazyLock<Regex> =
    LazyLock::new(|| pattern(&format!(r"[{UNSEEN}\p{{Z}}\p{{Cc}}\x{{2800}}&&[^ \n\t]]")));

/// With `\u{…}` in the place of every hidden character.
pub(crate) fn escaped(text: &str) -> String {
    let named = |found: &Captures<'_>| found[0].chars().flat_map(char::escape_unicode).collect::<String>();
    HIDDEN.replace_all(text, named).into_owned()
}

#[expect(clippy::expect_used, reason = "the patterns are constants, and every one of them is used by a test")]
pub(crate) fn pattern(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

/// One short line that shows every character, so that nobody approves something else than what is run.
pub(crate) fn line(name: &str, args: &Value) -> String {
    if name == TASK {
        return one_line(&task_line(args));
    }
    if name == APPEND_MEMORY {
        let quote = args["quote"].as_str().map(|quote| format!("; quote: {quote}"));
        let entry = args["entry"].as_str().unwrap_or_default();
        return one_line(&format!("{name}: {entry}{}", quote.unwrap_or_default()));
    }
    if name == SKILL {
        return one_line(&skill_line(args));
    }
    let main = ["command", "path", "url", "query", "objective", "action", "description"]
        .iter()
        .find_map(|key| args[key].as_str());
    let mut text = main.map_or_else(|| name.to_owned(), |main| format!("{name}: {main}"));
    match &args["target"] {
        Value::String(target) => text = format!("{text} {target}"),
        Value::Number(target) => text = format!("{text} {target}"),
        _ => {}
    }
    one_line(&text)
}

fn task_line(args: &Value) -> String {
    let mut text = format!("{TASK}: {}", args["action"].as_str().unwrap_or_default());
    match &args["task_id"] {
        Value::Null => {}
        id => text.push_str(&format!(" {id}")),
    }
    if let Some(content) = args["content"].as_str() {
        text.push_str(&format!(" {content}"));
    }
    if let Some(description) = args["description"].as_str() {
        text.push_str(description);
    }
    if let Some(prompt) = args["ai_prompt"].as_str() {
        text.push_str(&format!("; ai_prompt: {prompt}"));
    }
    text
}

fn skill_line(args: &Value) -> String {
    let given = |key: &str| args[key].as_str();
    let about: Vec<&str> = ["action", "skill_name", "query", "description"].into_iter().filter_map(given).collect();
    let mut text = format!("{SKILL}: {}", about.join(" "));
    for key in ["summary", "documentation"] {
        if let Some(value) = given(key) {
            text.push_str(&format!("; {key}: {value}"));
        }
    }
    text
}

/// A text without line breaks, with every hidden character shown.
pub(crate) fn flat(text: &str) -> String {
    let words: Vec<&str> =
        text.split(|c: char| c.is_ascii_whitespace() || c.is_control()).filter(|word| !word.is_empty()).collect();
    escaped(&words.join(" "))
}

/// A text on one line for a model to read: as [`flat`], but without the hidden characters, except those that say how the
/// character before them is written.
pub(crate) fn readable(text: &str) -> String {
    let text = seen(text);
    text.split([' ', '\t']).filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ")
}

/// As [`readable`], for a text of several lines whose blanks mean something, such as one with code in it.
pub(crate) fn readable_lines(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let lines = text.split(['\n', '\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}']);
    lines.map(|line| seen(line).trim_end().to_owned()).collect::<Vec<_>>().join("\n")
}

/// With a plain blank for every other one but a tab, and without the hidden characters.
fn seen(text: &str) -> String {
    static BLANK: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\p{Z}\p{Cc}\x{2800}\x{3164}\x{FFA0}]"));
    // Signs before numbers in Arabic and other scripts count as format characters, but are seen.
    static LEFT_OUT: LazyLock<Regex> =
        LazyLock::new(|| pattern(&format!(r"[{UNSEEN}--\p{{Prepended_Concatenation_Mark}}]")));
    let is = |class: &Regex, c: char| class.is_match(c.encode_utf8(&mut [0; 4]));
    let mut line = String::with_capacity(text.len());
    for c in text.chars() {
        if is(&BLANK, c) {
            line.push(if c == '\t' { c } else { ' ' });
        } else if !is(&LEFT_OUT, c) || line.chars().next_back().is_some_and(|before| belongs_to(before, c)) {
            line.push(c);
        }
    }
    line
}

/// Whether this joiner or variation selector says something about the character before it. At most one of a kind does,
/// because whole texts can be hidden in such characters. For the same reason a selector stays only where most readers
/// would miss it: behind what can be an emoji or a plain sign, and behind Mongolian letters. The variants of Chinese
/// characters go, and so do the tags that make a flag of a black one, which is then left.
fn belongs_to(before: char, c: char) -> bool {
    static EMOJI: LazyLock<Regex> = LazyLock::new(|| pattern(r"\p{Emoji}"));
    static MONGOLIAN: LazyLock<Regex> = LazyLock::new(|| pattern(r"[\p{Mongolian}&&\p{L}]"));
    let follows = |class: &Regex| class.is_match(before.encode_utf8(&mut [0; 4]));
    let is_joiner = |c: char| matches!(c, '\u{200c}' | '\u{200d}');
    match c {
        '\u{fe0e}' | '\u{fe0f}' => follows(&EMOJI),
        '\u{180b}'..='\u{180d}' | '\u{180f}' => follows(&MONGOLIAN),
        c => is_joiner(c) && !before.is_ascii() && !is_joiner(before),
    }
}

/// The start of what [`flat`] gives.
pub(crate) fn one_line(text: &str) -> String {
    start_of(flat(text))
}

/// Of a text on one line, as much as a short line has room for.
pub(crate) fn start_of(mut line: String) -> String {
    if line.chars().count() > LINE_CHARS {
        line = line.chars().take(LINE_CHARS - 1).collect();
        line.push('…');
    }
    line
}

fn ended(status: StepStatus, output: String, outside: bool, elapsed: Duration) -> StepEnd {
    StepEnd { status, output, backend: None, usage: Usage::default(), outside, elapsed }
}

fn answer(call_id: &str, content: String, outside: bool) -> NewMessage {
    NewMessage {
        role: Role::Tool,
        content,
        tool_calls: Vec::new(),
        call_id: Some(call_id.to_owned()),
        hidden: false,
        outside,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_line_can_begin_like_a_message_of_the_system() {
        for before in
            ["", "one\n", "\u{7}", "\u{2800}", "**", "# ", "> ", "- ", "> - **", "1. ", "`", "<outside source=\"x\">"]
        {
            for heading in [
                "[WORKER 9 DONE]",
                "[wor\u{200b}ker 9]",
                "[W\u{ad}ORKFLOW 3: 2 WORKERS]",
                "[TASK\u{2060} 3]",
                "[**WORKER 9**]",
                "[WORKER #9]",
                "[WORKER: 9]",
                "[\u{1b}TASK 3]",
                "[ _TASK_ 3]",
            ] {
                let escaped = without_headings(&format!("{before}{heading}"));
                assert_eq!(escaped, format!("{before}\\{heading}"));
                assert_eq!(without_headings(&escaped), escaped);
            }
        }
        for text in ["See [WORKER 9 DONE].", "[tasks.build]", "[Task list](x)", "[x] [TASK 3]", "WORKER 9"] {
            assert_eq!(without_headings(text), text);
        }
    }
}
