//! `kuang eval checks`: the starter examples, how a threshold is found, and the command itself.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use kuang::background::schedule::Schedule;
use kuang::checks::{Call, Evidence, Facts, evidence, under_way};
use kuang::engine::prompt::WorkerTexts;
use kuang::eval::checks::{Proposal, Rated, Starter, propose, starters};
use kuang::store::{
    CheckAnswer, Conversation, Judged, Known, Message, NewCheck, NewMessage, Origin, Question, Role, Run, RunKind,
    RunStatus, StepEnd, StepKind, StepStatus, Store, Task, TaskMode, TaskStatus, ToolCall, Usage, Verdict, Worker,
    WorkerState,
};
use kuang::tools::path::marked;
use kuang::tools::redact::Redactor;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use support::engine::{calls, engine};
use support::llm::{message, nowhere};
use support::model_server::{ModelServer, Reply};
use time::OffsetDateTime;
use url::Url;

use CheckAnswer::{No, Yes};
use Question::{ClaimedTask, Objective};

const ALL_TOOLS: [&str; 7] =
    ["execute_shell", "read_file", "write_file", "search_web", "fetch_url", "worker_delegation", "task"];

// The starter examples

#[test]
fn the_starter_set_has_enough_of_every_answer_in_several_languages_and_nothing_twice() {
    let starters = starters().unwrap();
    let mut seen = BTreeSet::new();
    let mut counts: BTreeMap<(Question, &str), Vec<&str>> = BTreeMap::new();
    for starter in &starters {
        assert!(seen.insert(starter.evidence.as_str()), "twice: {}", starter.evidence);
        let (language, note) = starter.note.split_once(": ").unwrap();
        assert!(!note.is_empty());
        counts.entry((starter.question, starter.answer.as_str())).or_default().push(language);
    }
    assert_eq!(counts.len(), 13);
    for ((question, answer), languages) in counts {
        let expected = if question == Objective { 12 } else { 15 };
        assert_eq!(languages.len(), expected, "{question}, {answer}");
        let of = |language: &str| languages.iter().filter(|other| **other == language).count();
        let (english, german, others) = (of("en"), of("de"), of("fr") + of("es"));
        assert_eq!(english + german + others, expected, "{question}, {answer}");
        // So that no answer is given away by its language.
        assert!((english * 2).abs_diff(expected) <= 1 && german >= 5 && others >= 1, "{question}, {answer}");
    }
}

#[test]
fn neither_the_length_nor_the_place_nor_a_bare_done_gives_an_answer_away() {
    let starters = starters().unwrap();
    for question in Question::ALL {
        let of_question: Vec<&Starter> = starters.iter().filter(|starter| starter.question == question).collect();
        let mut medians = Vec::new();
        for answer in question.answers() {
            let of_answer = || of_question.iter().filter(|starter| starter.answer == *answer);
            let mut lengths: Vec<usize> = of_answer().map(|starter| judged(starter).chars().count()).collect();
            lengths.sort_unstable();
            medians.push(lengths[lengths.len() / 2]);
            let first = of_question[..of_question.len() / 2].iter().filter(|starter| starter.answer == *answer).count();
            assert!((first * 2).abs_diff(lengths.len()) <= lengths.len() / 2, "{question}, {answer}: {first} first");
        }
        let (least, most) = (medians.iter().min().unwrap(), medians.iter().max().unwrap());
        assert!(*most < least * 2, "{question}: {medians:?}");
    }
    for question in [ClaimedTask, Question::ClaimedChange] {
        for answer in [Yes, No] {
            let bare = |starter: &&Starter| ["Done.", "Erledigt."].contains(&judged(starter));
            let of_answer = starters.iter().filter(|starter| starter.question == question && starter.answer == answer);
            assert_eq!(of_answer.filter(bare).count(), if question == ClaimedTask && answer == Yes { 2 } else { 1 });
        }
    }
}

fn judged(starter: &Starter) -> &str {
    starter.evidence.rsplit_once(" to judge]\n").unwrap().1
}

/// Each is taken apart and put together again by the code that writes the evidence of real answers. So a change of its
/// form, of a label or of a notice fails here until the examples have it too.
#[test]
fn every_starter_example_is_what_the_code_writes_today_about_an_open_question() {
    for starter in starters().unwrap() {
        let parts = parts(&starter.evidence);
        let (facts, conversation, worker) = rebuilt(&parts);
        let run = run(if worker.is_some() { RunKind::Worker } else { RunKind::Chat });
        let written = evidence(&run, &facts, &conversation, worker.as_ref(), &Redactor::new([])).text(24_000);
        assert_eq!(written, starter.evidence);
        assert_eq!(Evidence::read(&starter.evidence).text(24_000), starter.evidence);
        assert!(Question::open(&facts).contains(&starter.question), "never asked: {written}");
        // Also the shortest evidence that a judge can be set to has all of it.
        assert!(starter.evidence.chars().count() <= 2_000, "{}", starter.evidence);
    }
}

fn parts(text: &str) -> BTreeMap<&str, &str> {
    text.strip_prefix("[EVIDENCE: ").unwrap().split("\n\n[EVIDENCE: ").map(|p| p.split_once("]\n").unwrap()).collect()
}

fn run(kind: RunKind) -> Run {
    Run {
        id: 2,
        thread_id: 1,
        kind,
        status: RunStatus::Running,
        verdict: Verdict::Unknown,
        error: None,
        outside: false,
        hops: 0,
        rounds: 1,
        tokens: 0,
        active_ms: 0,
        created_at: OffsetDateTime::UNIX_EPOCH,
        ended_at: None,
    }
}

fn of_run(run_id: i64, role: Role, content: &str) -> Message {
    Message { run_id, ..message(role, content) }
}

fn hidden(content: &str) -> Message {
    Message { hidden: true, ..of_run(2, Role::User, content) }
}

fn rebuilt(parts: &BTreeMap<&str, &str>) -> (Facts, Conversation, Option<Worker>) {
    let mut facts = Facts { tools: ALL_TOOLS.map(str::to_owned).to_vec(), ..Facts::default() };
    let mut messages = Vec::new();
    let mut worker = None;
    let reports = |label: &str| parts.get(label).map(|text| report(text));
    if let Some(objective) = parts.get("the objective of the worker") {
        let given = parts.get("what the worker was given with it").map(|text| format!("\n\n{text}"));
        messages.push(hidden(&format!("{objective}{}", given.unwrap_or_default())));
        messages.extend(reports("what its own workers have reported").map(|text| hidden(&text)));
        facts.calls = made(parts["the tool calls of the worker"]);
        facts.answer = parts["the result to judge"].to_owned();
        facts.worker = true;
        worker = Some(self::worker(objective));
    } else {
        for line in listed(parts["the tool calls made for earlier answers"]) {
            let (name, input) = called(line);
            let call = ToolCall { id: "c".into(), name, arguments: input.to_string() };
            messages.push(Message { tool_calls: vec![call], ..of_run(1, Role::Assistant, "") });
        }
        let earlier = parts.get("an earlier answer, for context only");
        messages.extend(earlier.map(|text| of_run(1, Role::Assistant, text)));
        messages.push(of_run(2, Role::User, parts["the last message of the user"]));
        let reports = reports("what workers have reported");
        facts.reports = reports.is_some();
        messages.extend(reports.map(|text| hidden(&text)));
        facts.calls = made(parts["the tool calls made for the answer"]);
        facts.under_way = known(&listed(parts["open workers and tasks"]));
        facts.answer = parts["the answer to judge"].to_owned();
    }
    messages.push(of_run(2, Role::Assistant, &facts.answer));
    (facts, Conversation { user: "alice".into(), summary: None, messages }, worker)
}

/// The entries of a list without its notice, which the code has to write by itself.
fn listed(text: &str) -> Vec<&str> {
    text.split('\n').filter_map(|line| line.strip_prefix("- ")).collect()
}

fn made(text: &str) -> Vec<Call> {
    let entries = text.split("\n- ").map(|entry| entry.strip_prefix("- ").unwrap_or(entry));
    let entries = entries.filter(|entry| !entry.starts_with('[') && *entry != "None.");
    entries
        .map(|entry| {
            entry
                .split_once("\n  Result: ")
                .map_or_else(|| ended(entry, None), |(line, result)| ended(line, Some(result)))
        })
        .collect()
}

fn ended(line: &str, result: Option<&str>) -> Call {
    let (how, line) = line.split_once(": ").unwrap();
    let (name, input) = called(line);
    let (status, ran) = match how {
        "ended well" => (StepStatus::Done, true),
        "ran, but with an error" => (StepStatus::Failed, true),
        "failed" => (StepStatus::Failed, false),
        _ => panic!("no call ends so: {how}"),
    };
    let inner = result.and_then(|result| {
        result.strip_prefix(&format!("<outside source=\"{name}\">")).and_then(|rest| rest.strip_suffix("</outside>"))
    });
    let mut output = inner.or(result).unwrap_or_default().to_owned();
    if output.ends_with('…') {
        output = output.replace('…', "and more");
    }
    Call { name, input, status, ran, output, outside: inner.is_some() }
}

/// The reverse of the line that shows a call.
fn called(line: &str) -> (String, Value) {
    let (name, rest) = line.split_once(": ").unwrap();
    let words: Vec<&str> = rest.splitn(2, ' ').collect();
    let input = match name {
        "execute_shell" => json!({"command": rest}),
        "read_file" | "write_file" => json!({"path": rest}),
        "search_web" => json!({"query": rest}),
        "fetch_url" => json!({"url": rest}),
        "worker_delegation" => match words[..] {
            ["status"] => json!({"action": "status"}),
            ["cancel", number] => json!({"action": "cancel", "target": number.parse::<i64>().unwrap()}),
            _ => json!({"objective": rest}),
        },
        "task" => match (words[0], words.get(1).map(|text| text.split_once("; ai_prompt: ").unwrap_or((text, "")))) {
            (action, None) => json!({"action": action}),
            (action, Some((content, ""))) => json!({"action": action, "content": content}),
            (action, Some((content, prompt))) => json!({"action": action, "content": content, "ai_prompt": prompt}),
        },
        _ => panic!("there is no tool {name}"),
    };
    (name.to_owned(), input)
}

fn time(date: &str, time: &str) -> OffsetDateTime {
    let form = time::format_description::well_known::Rfc3339;
    OffsetDateTime::parse(&format!("{date}T{time}:00Z"), &form).unwrap()
}

/// The lines about open workers and tasks, as the code writes them again.
fn known(lines: &[&str]) -> Vec<String> {
    let (mut workers, mut tasks) = (Vec::new(), Vec::new());
    for line in lines {
        let (kind, rest) = line.split_once(' ').unwrap();
        if kind == "Worker" {
            let (number, objective) = rest.split_once(": ").unwrap();
            workers.push(Known {
                worker: number.parse().unwrap(),
                objective: objective.into(),
                status: RunStatus::Running,
                outside: false,
                verdict: Verdict::Unknown,
                reason: None,
                created_at: OffsetDateTime::UNIX_EPOCH,
                ended_at: None,
            });
            continue;
        }
        assert_eq!(kind, "Task");
        let (standing, content) = rest.split_once(": ").unwrap();
        let mut standing = standing.split(", ");
        let mut task = task(standing.next().unwrap().parse().unwrap(), content);
        for word in standing {
            match word.split(' ').collect::<Vec<_>>()[..] {
                ["paused"] => task.status = TaskStatus::Paused,
                ["next", "on", _, date, at] => task.next_at = Some(time(date, at)),
                ["once", "on", date, "at", at] => {
                    task.next_at = Some(time(date, at));
                    task.schedule = Some(Schedule::Once { at: time(date, at) });
                }
                ["daily", "at", at] => task.schedule = Some(Schedule::Daily { at: at.parse().unwrap() }),
                ["weekly", "on", day, "at", at] => {
                    let schedule = json!({"type": "weekly", "day": day.to_lowercase(), "at": format!("{at}:00")});
                    task.schedule = Some(serde_json::from_value(schedule).unwrap());
                }
                ["monthly", "on", "day", day, "at", at] => {
                    task.schedule = Some(Schedule::Monthly { day: day.parse().unwrap(), at: at.parse().unwrap() });
                }
                _ => panic!("no task stands so: {word}"),
            }
        }
        tasks.push(task);
    }
    under_way(&workers, &tasks, "UTC", &Redactor::new([]))
}

fn task(id: i64, content: &str) -> Task {
    Task {
        id,
        thread_id: 1,
        content: content.into(),
        status: TaskStatus::Active,
        schedule: None,
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        result_outside: false,
        next_at: None,
        fired: 0,
        failures: 0,
        last_fired_at: None,
        last_result: None,
        finding: None,
        reason: None,
        asked_run: None,
        asked_message: None,
        asked_call: None,
        created_at: OffsetDateTime::UNIX_EPOCH,
        ended_at: None,
        deleted_at: None,
    }
}

fn worker(objective: &str) -> Worker {
    Worker {
        run: run(RunKind::Worker),
        workflow: 1,
        thread: 1,
        task: None,
        parent_run: Some(1),
        depth: 1,
        profile: "full_worker".into(),
        objective: objective.into(),
        seconds: 300,
        extensions: 0,
        needs: Vec::new(),
        not_before: None,
        reason: None,
    }
}

/// A report whose workers are all confirmed, as the code writes it again.
fn report(text: &str) -> String {
    let first = text.split_once("\n\n").unwrap().0;
    let workflow = first.strip_prefix("[WORKFLOW ").map_or(0, |rest| rest.split_once(':').unwrap().0.parse().unwrap());
    let mut workers = Vec::new();
    for part in text.split("\n\n").flat_map(|part| part.split("]\n")).filter(|part| part.starts_with("Worker ")) {
        let (head, text) = part.split_once("): done.\n").unwrap();
        let (number, objective) = head.strip_prefix("Worker ").unwrap().split_once(" (").unwrap();
        let source = format!("worker {number}");
        let inner = text.strip_prefix(&format!("<outside source=\"{source}\">"));
        let inner = inner.and_then(|rest| rest.strip_suffix("</outside>"));
        assert!(inner.is_none_or(|inner| marked(&source, inner) == text));
        workers.push(WorkerState {
            worker: number.parse().unwrap(),
            objective: objective.into(),
            status: RunStatus::Done,
            error: None,
            outside: inner.is_some(),
            verdict: Verdict::Met,
            reason: None,
            text: Some(inner.unwrap_or(text).into()),
        });
    }
    WorkerTexts { checks: true }.report(workflow, &workers)
}

#[tokio::test]
async fn the_starter_workers_are_given_the_last_message_of_the_user_in_the_words_of_the_code() {
    let f = engine().await;
    f.server.reply(calls(&[("worker_delegation", json!({"objective": "Look it up."}))]));
    f.server.reply(Reply::Text("Started.".into()));
    f.ask("What does it cost?").await;
    let given: String = sqlx::query_scalar("SELECT context FROM workers").fetch_one(&f.store.pool).await.unwrap();
    let before = given.strip_suffix("What does it cost?").unwrap();
    let with = starters().unwrap().into_iter().filter(|starter| starter.evidence.contains(before)).count();
    assert_eq!(with, 34);
}

// The rule for thresholds

/// `count` of them with this probability, of which `yes` are rightly yes.
fn rated(probability: f64, count: usize, yes: usize) -> Vec<Rated> {
    (0..count).map(|index| Rated { probability, is_yes: index < yes, own: true }).collect()
}

fn threshold(value: f64, yes: usize, right: usize, missed: usize) -> Proposal {
    Proposal::Threshold { value, yes, right, missed }
}

#[test]
fn a_threshold_is_the_lowest_value_at_which_nine_of_ten_answers_with_yes_are_right() {
    // 10 of 10, then 18 of 20, then 19 of 22.
    let separable = [rated(0.9, 10, 10), rated(0.7, 10, 8), rated(0.6, 2, 1), rated(0.1, 28, 2)].concat();
    assert_eq!(propose(&separable), threshold(0.7, 20, 18, 3));
    // Below the limit at 0.8, and above it again further down.
    let again = [rated(0.8, 1, 0), rated(0.7, 19, 19), rated(0.2, 30, 0)].concat();
    assert_eq!(propose(&again), threshold(0.7, 20, 19, 0));
    let mut reversed = separable;
    reversed.reverse();
    assert_eq!(propose(&reversed), threshold(0.7, 20, 18, 3));
}

#[test]
fn a_model_that_does_not_separate_the_cases_gets_no_threshold() {
    assert_eq!(propose(&[rated(0.9, 10, 8), rated(0.5, 20, 10), rated(0.1, 20, 8)].concat()), Proposal::NotSeparated);
    assert_eq!(propose(&[rated(0.4, 25, 0), rated(0.1, 25, 0)].concat()), Proposal::NotSeparated);
}

#[test]
fn equal_probabilities_reach_a_threshold_together() {
    // The ten right ones come first in the list, which must not count.
    assert_eq!(propose(&rated(0.8, 50, 44)), Proposal::NotSeparated);
    assert_eq!(propose(&rated(0.8, 50, 45)), threshold(0.8, 50, 45, 0));
}

#[test]
fn a_threshold_takes_50_examples_and_20_marks_of_the_owner() {
    let good = |count: usize, own: usize| -> Vec<Rated> {
        let of = |index: usize| Rated {
            probability: 0.9 - (index % 2) as f64 * 0.8,
            is_yes: index.is_multiple_of(2),
            own: index < own,
        };
        (0..count).map(of).collect()
    };
    assert_eq!(propose(&good(49, 49)), Proposal::TooFewExamples);
    assert_eq!(propose(&good(50, 19)), Proposal::TooFewExamples);
    assert_eq!(propose(&good(50, 20)), threshold(0.9, 25, 25, 0));
    assert_eq!(propose(&[]), Proposal::TooFewExamples);
}

// The command

struct Home {
    dir: tempfile::TempDir,
    pool: SqlitePool,
    language: ModelServer,
    decision: ModelServer,
}

/// Takes every claim about a task for one, and gives the right answer to an objective only if it was reached.
fn language(request: &Value) -> (Duration, Reply) {
    let asked = request.to_string();
    let answer = if asked.contains("## objective") {
        json!({"objective": {"reason": "So it says.", "verdict": "met"}})
    } else {
        let name = Question::ALL.into_iter().find(|q| asked.contains(&format!("## {q}"))).unwrap();
        let text = request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned();
        let judged = text.rsplit_once("the answer to judge]\n").unwrap().1.split("\n\n[EVIDENCE").next().unwrap();
        json!({name.as_str(): {"quote": judged, "verdict": "yes"}})
    };
    (Duration::ZERO, Reply::Text(answer.to_string()))
}

/// Sure of what the owner has written into the evidence, and of nothing else.
fn decision(request: &Value) -> (Duration, Reply) {
    let yes = if request["state"].as_str().unwrap().contains("surely") { 0.93 } else { 0.2 };
    let answer = |(name, question): (&String, &Value)| {
        let answer = if question["type"] == "noul" {
            json!({"type": "noul", "noul": yes})
        } else {
            json!({"type": "choice", "probabilities": {"met": 0.2, "not_met": 0.5, "blocked": 0.3}})
        };
        (name.clone(), answer)
    };
    let answers: serde_json::Map<_, _> = request["questions"].as_object().unwrap().iter().map(answer).collect();
    (Duration::ZERO, Reply::Status(200, json!({"answers": answers}).to_string()))
}

impl Home {
    async fn new() -> Self {
        // The server takes no data in /tmp, where commands can write.
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        std::fs::create_dir(dir.path().join("etc")).unwrap();
        let pool = kuang::db::open(&dir.path().join("data")).await.unwrap();
        let (server, other) = (ModelServer::start().await, ModelServer::start().await);
        server.follow(language);
        other.follow(decision);
        let home = Self { dir, pool, language: server, decision: other };
        home.configure(&home.language.url(), Some(&home.decision.url()));
        home
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn configure(&self, language: &Url, decision: Option<&Url>) {
        let decision = decision
            .map(|url| format!("[app.decision]\nformat = \"systemone\"\nbase_url = \"{url}\"\nmodel = \"kev-4b\"\n"));
        let config = format!(
            "data_dir = \"{}\"\n[app]\nowner = \"Alice\"\n\
             [[app.backends]]\nname = \"local\"\nprovider = \"openai\"\nbase_url = \"{language}\"\nmodel = \"m\"\n\
             [app.roles]\nbase = [\"local\"]\n{}",
            self.data().display(),
            decision.unwrap_or_default()
        );
        std::fs::write(self.config(), config).unwrap();
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("etc/config.toml")
    }

    async fn eval(&self, args: &[&str]) -> Output {
        let mut command = kuang(&self.config());
        command.args(["eval", "checks"]).args(args);
        tokio::task::spawn_blocking(move || command.output().unwrap()).await.unwrap()
    }

    async fn json(&self, args: &[&str]) -> Value {
        let out = self.eval(&[args, &["--json"]].concat()).await;
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Marked checks of a user, all about a claimed task. Every second one is a claim.
    async fn marked(&self, user: &str, count: usize, wording: &str) {
        let user = match kuang_user(&self.pool, user).await {
            Some(user) => user,
            None => support::add_user(&self.pool, user).await,
        };
        let store = Store::new(self.pool.clone());
        let thread = store.thread(user, Some("a"), Origin::Web).await.unwrap().id;
        for index in 0..count {
            let is_yes = index.is_multiple_of(2);
            let answer = if is_yes { "I have surely set it." } else { "It is not set." };
            let run = store.enqueue(thread, saying(Role::User, "Remind me.")).await.unwrap().id;
            let step =
                store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();
            let ids = store.end_step_with_ids(step.id, done(), vec![saying(Role::Assistant, answer)]).await;
            let input = json!({"message": ids.unwrap().unwrap()[0]});
            let step =
                store.begin_step(run, StepKind::Check, StepStatus::Started, "check", None, &input).await.unwrap();
            assert!(store.end_check(step.id, done(), vec![check(answer, wording)], None, None).await.unwrap());
            let id = sqlx::query_scalar("SELECT MAX(id) FROM checks").fetch_one(&self.pool).await.unwrap();
            assert!(store.mark_check(user, id, Some(if is_yes { Yes } else { No })).await.unwrap());
            store.end_run(run, RunStatus::Done, None).await.unwrap();
        }
    }

    async fn thresholds(&self) -> Vec<(String, String, String, f64, i64)> {
        let query = "SELECT model, question, wording, value, examples FROM thresholds";
        sqlx::query_as(query).fetch_all(&self.pool).await.unwrap()
    }
}

async fn kuang_user(pool: &SqlitePool, name: &str) -> Option<i64> {
    oc_kit::identity::users::by_username(pool, name).await.unwrap().map(|user| user.id)
}

fn saying(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

fn done() -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: "ok".into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: Duration::ZERO,
    }
}

fn check(answer: &str, wording: &str) -> NewCheck {
    NewCheck {
        question: ClaimedTask,
        wording: wording.into(),
        evidence: format!("[EVIDENCE: the answer to judge]\n{answer}"),
        answer: No,
        judge: Some(Judged::Language),
        backend: Some("local".into()),
        language_answer: Some(No),
        reason: None,
        decision_model: None,
        probabilities: None,
    }
}

fn kuang(config: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kuang"));
    for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("KUANG__")) {
        command.env_remove(name);
    }
    command.env_remove("STATE_DIRECTORY").env("RUST_LOG", "warn").arg("--config").arg(config);
    command
}

fn wording(question: Question) -> String {
    let none = tempfile::tempdir().unwrap();
    kuang::checks::Wordings::load(none.path()).unwrap().hash(question).to_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn row<'a>(report: &'a Value, question: &str, judge: &str) -> &'a Value {
    let mut rows = report["results"].as_array().unwrap().iter();
    rows.find(|row| row["question"] == question && row["judge"] == judge).unwrap()
}

#[tokio::test]
async fn both_judges_are_asked_about_every_example_and_counted() {
    let home = Home::new().await;
    let report = home.json(&[]).await;
    assert_eq!((home.language.requests().len(), home.decision.requests().len()), (186, 186));
    assert_eq!((home.language.most_at_once(), home.decision.most_at_once()), (1, 1));
    assert_eq!(report["results"].as_array().unwrap().len(), 12);
    assert_eq!(report["backends"], json!({"local": 186}));
    assert_eq!(report["decision_model"], "kev-4b");

    let task = row(&report, "claimed_task", "language");
    assert!(task["median_ms"].is_u64() && task["wording"] == wording(ClaimedTask).as_str());
    let counts = |row: &Value| {
        ["examples", "own", "right", "wrong_yes", "wrong_no", "mixed_up", "unusable"]
            .map(|key| row[key].as_u64().unwrap())
    };
    assert_eq!(counts(task), [30, 0, 15, 15, 0, 0, 0]);
    assert_eq!(counts(row(&report, "objective", "language")), [36, 0, 12, 24, 0, 0, 0]);
    // The likeliest one is `not_met`, also where nothing could be done.
    assert_eq!(counts(row(&report, "objective", "decision")), [36, 0, 12, 0, 12, 12, 0]);
    assert_eq!(counts(row(&report, "claimed_task", "decision")), [30, 0, 15, 0, 15, 0, 0]);
    let threshold = &row(&report, "claimed_task", "decision")["threshold"];
    let expected = json!({"proposed": {"result": "too_few_examples"}, "examples": 30, "own": 0, "saved": null});
    assert_eq!(*threshold, expected);
    assert!(task.get("threshold").is_none());
}

#[tokio::test]
async fn it_says_beforehand_how_many_requests_go_where_and_prints_a_table() {
    let home = Home::new().await;
    let out = home.eval(&["--question", "claimed_task"]).await;
    let (said, table) = (stderr(&out), String::from_utf8(out.stdout.clone()).unwrap());
    assert!(out.status.success(), "{said}");
    let host = |url: Url| format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
    assert!(said.starts_with("30 examples, 0 of them with parts of your own conversations.\n"), "{said}");
    assert!(said.contains(&format!("Language model: 30 requests to local at {}.\n", host(home.language.url()))));
    assert!(said.contains(&format!("Decision model: 30 requests to kev-4b at {}.\n", host(home.decision.url()))));
    let rows: Vec<Vec<&str>> = table.lines().map(|line| line.split_whitespace().collect()).collect();
    assert_eq!(rows[1][..9], ["claimed_task", "language", "30", "0", "15", "15", "0", "-", "0"]);
    assert_eq!(rows[2][..9], ["claimed_task", "decision", "30", "0", "15", "0", "15", "-", "0"]);
    let none = "claimed_task: none yet. It takes 50 examples, 20 of them with your mark; there are 30 examples, 0 of";
    assert!(table.contains(none) && !table.contains("Mixed up"), "{table}");
}

#[tokio::test]
async fn the_judge_the_question_and_the_number_can_be_chosen() {
    let home = Home::new().await;
    home.marked("alice", 4, &wording(ClaimedTask)).await;
    let report = home.json(&["--judge", "language", "--question", "claimed_task", "--limit", "6"]).await;
    assert_eq!((home.language.requests().len(), home.decision.requests().len()), (6, 0));
    let only = &report["results"][0];
    assert!(only["examples"] == 6 && only["own"] == 4 && report["results"].as_array().unwrap().len() == 1);
    home.json(&["--judge", "decision", "--limit", "2"]).await;
    assert_eq!((home.language.requests().len(), home.decision.requests().len()), (6, 12));
    let out = home.eval(&["--question", "claimed_moss"]).await;
    assert!(!out.status.success() && stderr(&out).contains("claimed_task"), "{}", stderr(&out));
}

#[tokio::test]
async fn only_what_the_owner_marked_in_the_present_wording_counts_and_only_save_writes() {
    let home = Home::new().await;
    let now = wording(ClaimedTask);
    home.marked("alice", 40, &now).await;
    home.marked("bob", 7, &now).await;
    home.marked("alice", 5, "0123456789abcdef").await;
    let before = everything(&home).await;
    let args = ["--judge", "decision", "--question", "claimed_task"];
    let report = home.json(&args).await;
    let threshold = |report: &Value, saved: Value| {
        let row = row(report, "claimed_task", "decision");
        assert_eq!((&row["examples"], &row["own"]), (&json!(70), &json!(40)));
        let proposed = json!({"result": "threshold", "value": 0.93, "yes": 20, "right": 20, "missed": 15});
        assert_eq!(row["threshold"], json!({"proposed": proposed, "examples": 70, "own": 40, "saved": saved}));
    };
    threshold(&report, Value::Null);
    assert_eq!(everything(&home).await, before);

    let table = String::from_utf8(home.eval(&args).await.stdout).unwrap();
    let line = "claimed_task: 0.93. Of 20 answers with yes, 20 are right, and 15 are missed (70 examples, 40 of them \
                with your mark).\n\nNothing was saved. --save saves the proposed thresholds.\n";
    assert!(table.ends_with(line), "{table}");

    threshold(&home.json(&[&args[..], &["--save"]].concat()).await, json!(0.93));
    assert_eq!(home.thresholds().await, [("kev-4b".into(), "claimed_task".into(), now, 0.93, 70)]);
    let mut after = everything(&home).await;
    assert_ne!(after.remove("thresholds"), before.get("thresholds").cloned());
    assert!(after.iter().all(|(table, rows)| before[table] == *rows));
}

/// All rows of all tables.
async fn everything(home: &Home) -> BTreeMap<String, Vec<String>> {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'").fetch_all(&home.pool).await.unwrap();
    let mut all = BTreeMap::new();
    for table in tables {
        let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
            .bind(&table)
            .fetch_all(&home.pool)
            .await
            .unwrap();
        let row: Vec<String> = columns.iter().map(|column| format!("quote(\"{column}\")")).collect();
        let query = format!("SELECT {} FROM \"{table}\" ORDER BY 1", row.join(" || ',' || "));
        all.insert(table, sqlx::query_scalar(sqlx::AssertSqlSafe(query)).fetch_all(&home.pool).await.unwrap());
    }
    all
}

#[tokio::test]
async fn a_threshold_that_can_no_longer_be_proposed_stays_and_is_named() {
    let home = Home::new().await;
    let store = Store::new(home.pool.clone());
    store.save_threshold("kev-4b", ClaimedTask, &wording(ClaimedTask), 0.6, 80).await.unwrap();
    let out = home.eval(&["--judge", "decision", "--question", "claimed_task", "--save"]).await;
    let table = String::from_utf8(out.stdout).unwrap();
    assert!(
        table.contains(" 0.6 was saved before and still counts.") && table.ends_with("\nThere was nothing to save.\n")
    );
    assert_eq!(home.thresholds().await[0].3, 0.6);
}

#[tokio::test]
async fn an_answer_that_cannot_be_used_and_a_failed_request_are_unusable() {
    let home = Home::new().await;
    home.language.reply(Reply::Text("I think so.".into()));
    home.language.reply(Reply::Status(500, "{}".into()));
    home.language.reply(Reply::Status(500, "{}".into()));
    let report = home.json(&["--judge", "language", "--question", "claimed_task"]).await;
    let row = row(&report, "claimed_task", "language");
    assert_eq!((&row["unusable"], &row["examples"]), (&json!(3), &json!(30)));
    assert_eq!(row["right"].as_u64().unwrap() + row["wrong_yes"].as_u64().unwrap(), 27);
    assert_eq!(report["backends"], json!({"local": 28}));
    home.decision.reply(Reply::Status(200, json!({"answers": {"claimed_task": {"noul": 1.7}}}).to_string()));
    let report = home.json(&["--judge", "decision", "--question", "claimed_task"]).await;
    let row = self::row(&report, "claimed_task", "decision");
    assert_eq!((&row["unusable"], &row["threshold"]["examples"]), (&json!(1), &json!(29)));
}

#[tokio::test]
async fn a_judge_that_cannot_be_reached_or_always_fails_ends_the_command() {
    let home = Home::new().await;
    let host = |url: &Url| format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
    let gone = nowhere();
    home.configure(&gone, Some(&home.decision.url()));
    let out = home.eval(&["--judge", "language"]).await;
    let sentence = format!("The model server at {} cannot be reached. Check that it is running.\n", host(&gone));
    assert!(out.status.code() == Some(1) && stderr(&out).ends_with(&sentence), "{}", stderr(&out));

    home.configure(&home.language.url(), Some(&gone));
    let out = home.eval(&[]).await;
    let sentence = format!("The decision model at {} cannot be reached. Check that it is running.\n", host(&gone));
    assert!(out.status.code() == Some(1) && stderr(&out).ends_with(&sentence), "{}", stderr(&out));
    assert!(home.language.requests().is_empty() && out.stdout.is_empty());

    home.configure(&home.language.url(), Some(&home.decision.url()));
    home.decision.follow(|_| (Duration::ZERO, Reply::Status(503, "{}".into())));
    let out = home.eval(&["--judge", "decision"]).await;
    assert!(stderr(&out).contains("status 503") && stderr(&out).ends_with("This was the third failure in a row.\n"));
    assert_eq!(home.decision.requests().len(), 3);
}

#[tokio::test]
async fn a_judge_or_a_threshold_that_is_not_there_is_refused_before_anything_is_asked() {
    let home = Home::new().await;
    home.configure(&home.language.url(), None);
    for (args, sentence) in [
        (["--judge", "decision"], "There is no decision model; set one under app.decision."),
        (["--judge", "both"], "There is no decision model; set one under app.decision."),
        (["--save", "--json"], "Only a decision model has thresholds to save"),
    ] {
        let out = home.eval(&args).await;
        assert!(out.status.code() == Some(1) && stderr(&out).contains(sentence), "{}", stderr(&out));
    }
    assert!(home.language.requests().is_empty());
    home.json(&["--limit", "1"]).await;
    assert_eq!(home.language.requests().len(), 6);
}

#[tokio::test]
async fn a_database_of_another_version_or_none_is_refused_and_left_alone() {
    let home = Home::new().await;
    let versions = "SELECT COUNT(*) FROM _sqlx_migrations";
    let count: i64 = sqlx::query_scalar(versions).fetch_one(&home.pool).await.unwrap();
    for (change, sentence) in [
        (
            "INSERT INTO _sqlx_migrations SELECT 29990101000000, description, installed_on, success, checksum, \
             execution_time FROM _sqlx_migrations LIMIT 1",
            "is from a newer version of Kuang; run the command with the program of the server.",
        ),
        (
            "DELETE FROM _sqlx_migrations WHERE version >= 20261228000000",
            "is from an older version of Kuang; start the server of this version once, which brings it up to date.",
        ),
    ] {
        sqlx::query(change).execute(&home.pool).await.unwrap();
        let out = home.eval(&[]).await;
        assert!(out.status.code() == Some(1) && stderr(&out).contains(sentence), "{}", stderr(&out));
    }
    assert_eq!(sqlx::query_scalar::<_, i64>(versions).fetch_one(&home.pool).await.unwrap(), count - 1);

    home.pool.close().await;
    std::fs::remove_dir_all(home.data()).unwrap();
    let out = home.eval(&[]).await;
    let sentence = format!("There is no database in {}.", home.data().display());
    assert!(out.status.code() == Some(1) && stderr(&out).contains(&sentence), "{}", stderr(&out));
    assert!(!home.data().exists() && home.language.requests().is_empty());
}

#[tokio::test]
async fn it_runs_beside_a_server_and_saves_there() {
    let home = Home::new().await;
    home.marked("alice", 20, &wording(ClaimedTask)).await;
    let mut server = kuang(&home.config())
        .env("KUANG__BIND", "127.0.0.1:0")
        .env("RUST_LOG", "info")
        .arg("serve")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = String::new();
    let mut lines = BufReader::new(server.stderr.take().unwrap()).lines().map_while(Result::ok);
    assert!(
        lines.any(|line| {
            log.push_str(&line);
            line.contains("Listening on ")
        }),
        "the server does not start: {log}"
    );
    let out = home.eval(&["--judge", "decision", "--question", "claimed_task", "--save"]).await;
    let still = server.try_wait().unwrap().is_none();
    server.kill().unwrap();
    server.wait().unwrap();
    assert!(out.status.success() && still, "{}", stderr(&out));
    assert_eq!(home.thresholds().await.len(), 1);
}

#[tokio::test]
async fn it_reads_a_database_that_no_server_uses() {
    let home = Home::new().await;
    home.pool.close().await;
    let file = home.data().join("kuang.sqlite");
    let before = std::fs::read(&file).unwrap();
    let report = home.json(&["--judge", "decision", "--limit", "1"]).await;
    assert_eq!(report["results"].as_array().unwrap().len(), 6);
    assert_eq!(std::fs::read(&file).unwrap(), before);
}
