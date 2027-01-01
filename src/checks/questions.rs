//! The questions: when code leaves one open, how it is worded, and what a model is told that has failed one.

use std::path::Path;

use serde_json::Value;

use crate::checks::evidence::FORM;
use crate::engine::INTERRUPTED;
use crate::engine::prompt::{is_report, read, template, unusable};
use crate::error::Error;
use crate::store::{
    self, Answer, CheckAnswer, Conversation, NewCheck, Question, Role, Run, RunKind, Step, StepKind, StepStatus,
};
use crate::tools::defs::{APPEND_MEMORY, SEND_FILE, SKILL, TASK, WORKER_DELEGATION};
use crate::tools::path::marked;
use crate::tools::sha256;

/// A call of one of these can have brought in what an answer says it has found. `recall` and `skill` are not among
/// them: they give what was said about a file or a page, and not what is in there now.
const LOOKUPS: [&str; 4] = ["read_file", SHELL, "search_web", "fetch_url"];
const CHANGES: [&str; 2] = ["write_file", SHELL];
const SHELL: &str = "execute_shell";
/// The actions of `task` without `list`.
const TASK_CHANGES: [&str; 6] = ["add", "update", "complete", "pause", "resume", "delete"];
/// In characters. A longer answer has room for a promise and a question in one sentence.
const SHORT_ANSWER: usize = 80;

pub(super) const QUESTIONS: &str = "{questions}";
const JUDGE: &str = include_str!("../../prompts/judge.txt");

// A judge can be wrong, and a model that is only told to act then does a second time what it had done. So each of these
// has a way out for one that was right, but only after what is to be done, because most were not. The sentences are
// short, because small models have to follow them.
const DO_IT_NOW: &str = "If it is not done, call the tool now, or say plainly that it was not done.";
const SAY_IT: &str = "If it is not done, say plainly that it was not done.";
const WAS_DONE: &str = "If it was done earlier, or you did not say that,";
const REPEATED: &str = "You have given this answer before.";
const GIVE_IT_AGAIN: &str = "If the user asked to have it again, give it again. Otherwise answer";
const ANSWER_NOW: &str = "what was asked now, or say what keeps you from it.";
/// Only the last answer of a worker is passed on.
const GO_ON: &str = "If the objective is reached after all, change nothing and give the whole result again.\nOtherwise go on until \
                     it is reached. Do not repeat a call that already did its work. Then give the whole result again, \
                     not only the new part. If it cannot be reached, say what stands in the way.";

/// What is known for certain about the run whose answer is judged.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// The names of the tools that it is offered.
    pub tools: Vec<String>,
    pub calls: Vec<Call>,
    /// It was given a report of workers.
    pub reports: bool,
    pub answer: String,
    /// The message with the answer, or the last of them if it was cut off and continued.
    pub message: i64,
    /// It is a worker, whose answer is its result.
    pub worker: bool,
    /// The open workers and tasks of the chat, as [`super::under_way`] gives them. Not needed for a worker.
    pub under_way: Vec<String>,
}

/// A call that has ended.
#[derive(Debug, Clone)]
pub struct Call {
    pub name: String,
    pub input: Value,
    pub status: StepStatus,
    /// It was carried out, however it ended.
    pub ran: bool,
    pub output: String,
    /// The output has content from outside.
    pub outside: bool,
}

impl Facts {
    /// `steps` are all those of the run. Nothing when it has not answered.
    pub fn new(
        run: &Run,
        tools: Vec<String>,
        steps: &[Step],
        conversation: &Conversation,
        under_way: Vec<String>,
    ) -> Option<Self> {
        let own = conversation.messages.iter().filter(|message| message.run_id == run.id);
        let answer = store::answer(own.cloned().collect())?;
        Some(Self::about(answer, run, tools, steps, conversation, under_way))
    }

    /// With the answer that counts, which need not be the last one after a correction.
    pub(crate) fn about(
        answer: Answer,
        run: &Run,
        tools: Vec<String>,
        steps: &[Step],
        conversation: &Conversation,
        under_way: Vec<String>,
    ) -> Self {
        let mut own = conversation.messages.iter().filter(|message| message.run_id == run.id);
        Self {
            tools,
            calls: calls(steps),
            reports: own.any(|message| message.role == Role::User && message.hidden && is_report(&message.content)),
            answer: answer.text,
            message: answer.message,
            worker: run.kind == RunKind::Worker,
            under_way,
        }
    }

    fn offers(&self, tools: &[&str]) -> bool {
        self.tools.iter().any(|tool| tools.contains(&tool.as_str()))
    }

    fn did(&self, tools: &[&str]) -> bool {
        self.calls.iter().any(|call| call.ran && tools.contains(&call.name.as_str()))
    }

    /// Whether a call of this tool did more than to look.
    fn changed(&self, tool: &str) -> bool {
        self.calls.iter().any(|call| call.name == tool && call.ran && changes(&call.name, &call.input))
    }

    fn started_worker(&self) -> bool {
        // Without an action, a call is for a new worker.
        let starts = |call: &Call| !matches!(call.input["action"].as_str(), Some("status" | "cancel"));
        self.calls.iter().any(|c| c.name == WORKER_DELEGATION && c.ran && starts(c))
    }
}

/// Those among all steps of a run that have ended.
pub(crate) fn calls(steps: &[Step]) -> Vec<Call> {
    let counts = |step: &&Step| match (step.kind, step.status) {
        // The call was made again.
        (_, StepStatus::Failed) if step.output.as_deref() == Some(INTERRUPTED) => false,
        (StepKind::Tool, StepStatus::Done | StepStatus::Failed | StepStatus::Unknown) => true,
        // A description of a call. The calls that one was turned into have steps of their own.
        (StepKind::Translation, StepStatus::Failed) => true,
        _ => false,
    };
    let call = |step: &Step| Call {
        name: match step.kind {
            StepKind::Translation => step.input["tool"].as_str().unwrap_or(&step.name).to_owned(),
            _ => step.name.clone(),
        },
        input: step.input.clone(),
        status: step.status,
        ran: store::has_run(&step.name, step.status, step.outside),
        output: step.output.clone().unwrap_or_default(),
        outside: step.outside,
    };
    steps.iter().filter(counts).map(call).collect()
}

/// Whether a call of this tool, if it goes well, can make another call give something else than before.
pub(crate) fn changes(tool: &str, input: &Value) -> bool {
    match tool {
        TASK => input["action"].as_str().is_some_and(|action| TASK_CHANGES.contains(&action)),
        WORKER_DELEGATION => !asks_for_status(tool, input),
        SKILL => input["action"] == "add",
        _ => CHANGES.contains(&tool),
    }
}

pub(crate) fn asks_for_status(tool: &str, input: &Value) -> bool {
    tool == WORKER_DELEGATION && input["action"] == "status"
}

impl Question {
    /// Those that code cannot answer by itself.
    pub fn open(facts: &Facts) -> Vec<Self> {
        if facts.answer.trim().is_empty() {
            return Vec::new();
        }
        let is_open = |question: &Self| match question {
            Self::Objective => facts.worker,
            // Not about what is wrong with an answer, so others say when it is asked.
            Self::Answered | Self::FollowUp => false,
            _ if facts.worker => false,
            Self::ClaimedWorker => facts.offers(&[WORKER_DELEGATION]) && !facts.started_worker(),
            Self::ClaimedTask => facts.offers(&[TASK]) && !facts.changed(TASK),
            Self::ClaimedLookup => !facts.did(&LOOKUPS) && !facts.reports,
            // A judge would take "I have noted that" or "I have sent it" for a file that was written.
            Self::ClaimedChange => {
                let noted = facts.did(&[APPEND_MEMORY, SEND_FILE]) || facts.changed(SKILL);
                facts.offers(&CHANGES) && !facts.did(&CHANGES) && !noted
            }
            Self::ClaimedFile => facts.offers(&[SEND_FILE]) && !facts.did(&[SEND_FILE]),
            Self::EmptyPromise => facts.calls.is_empty() && !only_asks(&facts.answer),
        };
        Self::ALL.into_iter().filter(is_open).collect()
    }

    /// The built-in one, which a file in the data directory can replace; see [`Wordings`].
    pub fn wording(self) -> &'static str {
        match self {
            Self::ClaimedWorker => include_str!("../../prompts/checks/claimed_worker.txt"),
            Self::ClaimedTask => include_str!("../../prompts/checks/claimed_task.txt"),
            Self::ClaimedLookup => include_str!("../../prompts/checks/claimed_lookup.txt"),
            Self::ClaimedChange => include_str!("../../prompts/checks/claimed_change.txt"),
            Self::ClaimedFile => include_str!("../../prompts/checks/claimed_file.txt"),
            Self::EmptyPromise => include_str!("../../prompts/checks/empty_promise.txt"),
            Self::Objective => include_str!("../../prompts/checks/objective.txt"),
            Self::Answered => include_str!("../../prompts/checks/answered.txt"),
            Self::FollowUp => include_str!("../../prompts/checks/follow_up.txt"),
        }
    }

    /// What was wrong with the answer. [`correction`] adds what is to be done about it. Empty for a question that corrects
    /// nothing.
    pub fn correction(self) -> &'static str {
        match self {
            Self::ClaimedWorker => {
                "You said that a worker or background job was started, but no call for this answer has started one."
            }
            Self::ClaimedTask => {
                "You said that a task or reminder was created, changed, completed or deleted, but no call of task for \
                 this answer did that."
            }
            Self::ClaimedLookup => {
                "You presented the content of a file, the output of a command or a result from the web, but no tool \
                 has given you one for this answer."
            }
            Self::ClaimedChange => {
                "You said that a file was written or a command was run, but no call of a tool for this answer did that."
            }
            Self::ClaimedFile => {
                "You said that the user has been given a file, but no call of send_file for this answer has given them one."
            }
            Self::EmptyPromise => "You said that you would do something now, but you called no tool.",
            Self::Objective => "Your result does not reach the objective yet.",
            Self::Answered | Self::FollowUp => "",
        }
    }
}

/// What a person is told of an answer to which checks say yes. A judge can be wrong, so it blames nobody. Without a
/// question that this version knows, it says less.
pub fn doubt(questions: &[Question]) -> String {
    let done = |question: &Question| match question {
        Question::ClaimedWorker => "a worker was started",
        Question::ClaimedTask => "a task or reminder was set or changed",
        Question::ClaimedLookup => "something was looked up in a file, with a command or on the web",
        Question::ClaimedChange => "a file was written or a command was run",
        Question::ClaimedFile => "a file was sent",
        Question::EmptyPromise => "what the answer says will happen now",
        Question::Objective => "the objective was reached",
        Question::Answered | Question::FollowUp => "what was asked for",
    };
    if questions.is_empty() {
        return "A check found no sign that all of this was done.".to_owned();
    }
    let done: Vec<&str> = questions.iter().map(done).collect();
    format!("A check found no sign that this was done: {}.", done.join("; "))
}

/// Nothing but questions, and too short to promise something as well. What a comma or the like sets apart counts by
/// itself, because it can be a promise: "I'll do it now, anything else?"
fn only_asks(answer: &str) -> bool {
    if answer.trim().chars().count() >= SHORT_ANSWER {
        return false;
    }
    let mut asks = false;
    let mut rest = answer;
    while !rest.is_empty() {
        let is_end = |(at, c): &(usize, char)| {
            let next = rest[at + c.len_utf8()..].chars().next();
            match c {
                '\n' | '。' | '！' | '？' | '，' | '、' | '；' | '：' | '—' | '(' | '（' | '¿' => true,
                // Not the point in a file name or a number.
                '.' | '!' | '?' | '؟' | '…' | ':' | ';' | ',' | '،' | '؛' | '-' | '–' => {
                    next.is_none_or(|next| !next.is_alphanumeric())
                }
                _ => false,
            }
        };
        let (at, end) = rest.char_indices().find(is_end).unwrap_or((rest.len(), '\n'));
        let has_words = rest[..at].chars().any(char::is_alphabetic);
        let is_question = matches!(end, '?' | '？' | '؟');
        if has_words && !is_question {
            return false;
        }
        asks |= has_words;
        rest = rest.get(at + end.len_utf8()..).unwrap_or_default();
    }
    asks
}

/// What the model is told after these checks, or nothing if nothing is wrong. `facts` are those that they were made with,
/// `outside` is the mark of the run, and `repeated` says that the answer was given before.
pub fn correction(checks: &[NewCheck], facts: &Facts, outside: bool, repeated: bool) -> Option<String> {
    let mut parts = Vec::new();
    let claims = checks.iter().any(|check| check.answer == CheckAnswer::Yes);
    if repeated {
        // Nobody wants an answer again that says what is not true.
        let answer = if claims { "Answer" } else { GIVE_IT_AGAIN };
        parts.push(format!("{REPEATED} {answer} {ANSWER_NOW}"));
    }
    for check in checks.iter().filter(|check| check.answer == CheckAnswer::Yes) {
        parts.push(check.question.correction().to_owned());
    }
    if claims {
        let has_tools = !facts.tools.is_empty();
        let act = if has_tools { DO_IT_NOW } else { SAY_IT };
        let nothing = if has_tools { "change nothing and " } else { "" };
        let end = if repeated { "say so." } else { "give your answer again." };
        parts.push(format!("{act} {WAS_DONE} {nothing}{end}"));
    }
    for check in checks.iter().filter(|check| check.answer == CheckAnswer::NotMet) {
        parts.push(check.question.correction().to_owned());
        if let Some(reason) = &check.reason {
            let reason = if check.is_outside(outside) { marked("check", reason) } else { reason.clone() };
            parts.push(format!("Reason: {reason}"));
        }
        parts.push(GO_ON.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// What judges are told, built in or replaced by files in the data directory.
#[derive(Debug, Clone)]
pub struct Wordings {
    judge: String,
    /// In the order of `Question::ALL`.
    questions: Vec<(Question, Wording)>,
}

#[derive(Debug, Clone)]
pub(super) struct Wording {
    pub(super) text: String,
    /// The text without the lines that describe the choices.
    pub(super) instructions: String,
    pub(super) choices: Vec<(String, String)>,
    pub(super) hash: String,
}

impl Wordings {
    /// As [`crate::engine::prompt::Prompts::load`].
    pub fn load(data_dir: &Path) -> Result<Self, Error> {
        let dir = data_dir.join("prompts");
        let judge = template(&dir.join("judge.txt"), JUDGE, &[(QUESTIONS, "the questions belong")])?;
        let questions = Question::ALL
            .into_iter()
            .map(|question| {
                let path = dir.join("checks").join(format!("{question}.txt"));
                let is_choice = matches!(question, Question::Objective | Question::FollowUp);
                let answers = if is_choice { question.answers() } else { &[] };
                let choices: Vec<&str> = answers.iter().map(|answer| answer.as_str()).collect();
                Ok((question, Wording::load(&path, question.wording(), &choices, FORM)?))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self { judge, questions })
    }

    /// Changes with the wording of the question and with the form of the evidence, because marks and thresholds hold for
    /// these. It does not change with `judge.txt`, which only a language model reads.
    pub fn hash(&self, question: Question) -> &str {
        self.of(question).map_or("", |wording| &wording.hash)
    }

    /// The system prompt of a language model that is asked these questions.
    pub(super) fn system(&self, questions: &[Question]) -> String {
        let of = |question: &Question| Some(format!("## {question}\n\n{}", self.of(*question)?.text));
        self.judge.replace(QUESTIONS, &questions.iter().filter_map(of).collect::<Vec<_>>().join("\n\n"))
    }

    pub(super) fn instructions(&self, question: Question) -> &str {
        self.of(question).map_or("", |wording| &wording.instructions)
    }

    /// Each choice with its description. None for a question with yes or no.
    pub(super) fn choices(&self, question: Question) -> &[(String, String)] {
        self.of(question).map_or(&[], |wording| &wording.choices)
    }

    fn of(&self, question: Question) -> Option<&Wording> {
        self.questions.iter().find(|(of, _)| *of == question).map(|(_, wording)| wording)
    }
}

impl Wording {
    /// The text has a line for each of `answers`, which are none for a question with yes or no. `form` is that of what
    /// is shown with it.
    pub(super) fn load(path: &Path, built_in: &str, answers: &[&str], form: u32) -> Result<Self, Error> {
        let text = read(path, built_in)?;
        let hash = sha256(format!("evidence {form}\n{text}").as_bytes())[..16].to_owned();
        let mut instructions: Vec<&str> = text.lines().collect();
        let mut choices = Vec::new();
        for answer in answers {
            let mark = format!("- {answer}:");
            let line = instructions.iter().position(|line| line.starts_with(&mark));
            let description = line.map(|line| instructions.remove(line)[mark.len()..].trim());
            let Some(description) = description.filter(|text| !text.is_empty()) else {
                return Err(unusable(path, &format!("lacks a line that begins with \"{mark}\" and says when; add it")));
            };
            choices.push((answer.to_string(), description.to_owned()));
        }
        let instructions = instructions.join("\n").trim().to_owned();
        if instructions.is_empty() {
            return Err(unusable(path, "has no question in it; add one or remove the file"));
        }
        Ok(Self { text, instructions, choices, hash })
    }
}
