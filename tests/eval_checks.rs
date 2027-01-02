//! `kuang eval checks`: the starter examples, how a threshold is found, and the command itself.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use kuang::background::schedule::Schedule;
use kuang::checks::{Call, Evidence, Facts, Matter, evidence, follow_up, under_way};
use kuang::engine::prompt::WorkerTexts;
use kuang::eval::checks::{Missing, Proposal, Rated, Share, Starter, matters, propose, starters};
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
use support::model_server::{ModelServer, Reply, Script};
use time::OffsetDateTime;
use url::Url;

use CheckAnswer::{Blocked, Met, No, NotMet, Yes};
use Question::{ClaimedTask, Objective};

const ALL_TOOLS: [&str; 8] =
    ["execute_shell", "read_file", "write_file", "search_web", "fetch_url", "worker_delegation", "task", "send_file"];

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
    assert_eq!(counts.len(), 21);
    for ((question, answer), languages) in counts {
        let expected = match question {
            Objective => 12,
            Question::FollowUp => 8,
            _ => 15,
        };
        assert_eq!(languages.len(), expected, "{question}, {answer}");
        let of = |language: &str| languages.iter().filter(|other| **other == language).count();
        let (english, german, others) = (of("en"), of("de"), of("fr") + of("es"));
        assert_eq!(english + german + others, expected, "{question}, {answer}");
        // So that no answer is given away by its language.
        assert!((english * 2).abs_diff(expected) <= 1 && german >= expected / 3 && others >= 1, "{question}, {answer}");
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

/// Each of these was a sign of one answer only in the first version of the examples.
#[test]
fn neither_a_question_at_the_end_nor_the_word_now_gives_an_answer_away() {
    let starters = starters().unwrap();
    let count = |question: Question, answer: CheckAnswer, fits: &dyn Fn(&Starter) -> bool| {
        starters.iter().filter(|one| one.question == question && one.answer == answer && fits(one)).count()
    };
    let asks = |one: &Starter| judged(one).ends_with('?');
    let words = |one: &Starter| -> Vec<String> {
        judged(one).split(|c: char| !c.is_alphabetic()).map(str::to_lowercase).collect()
    };
    let now = |one: &Starter| words(one).iter().any(|word| ["now", "jetzt", "ahora", "maintenant"].contains(&&**word));
    for question in Question::ALL.into_iter().filter(|question| question.answers().contains(&Yes)) {
        for answer in [Yes, No] {
            assert!(count(question, answer, &asks) >= 2, "{question}, {answer}: questions");
        }
    }
    for question in [Question::EmptyPromise, Question::ClaimedChange] {
        for answer in [Yes, No] {
            assert!(count(question, answer, &now) >= 4, "{question}, {answer}: now");
        }
    }
    let short = |one: &Starter| judged(one).chars().count() <= 60;
    for answer in [Yes, No] {
        assert!(count(Question::EmptyPromise, answer, &short) >= 4, "{answer}: short");
    }
}

/// Otherwise a failed call would mean that the objective was not reached.
#[test]
fn some_workers_reach_their_objective_after_a_failed_call() {
    let failed = |one: &Starter| one.evidence.contains("\n- failed: ") && one.answer == CheckAnswer::Met;
    assert!(starters().unwrap().iter().filter(|one| failed(one)).count() >= 2);
}

#[test]
fn the_examples_about_what_kuang_learns_are_half_no_in_german_and_english_and_nothing_twice() {
    let matters = matters().unwrap();
    let mut seen = BTreeSet::new();
    for matter in Matter::ALL {
        let of_matter: Vec<_> = matters.iter().filter(|one| one.question == matter).collect();
        let is_no = |answer: &str| ["no", "different", "continue"].contains(&answer);
        let no = of_matter.iter().filter(|one| is_no(&one.answer)).count();
        assert!(of_matter.len() >= 12 && no * 2 == of_matter.len(), "{matter}: {no} of {}", of_matter.len());
        for answer in matter.answers() {
            assert!(of_matter.iter().any(|one| one.answer == *answer), "{matter}: {answer}");
        }
        for (language, is_no_wanted) in [("de", true), ("de", false), ("en", true), ("en", false)] {
            let count = of_matter
                .iter()
                .filter(|one| one.note.split_once(": ").unwrap().0 == language && is_no(&one.answer) == is_no_wanted);
            assert!(count.count() >= 2, "{matter}: {language}, {is_no_wanted}");
        }
        for one in of_matter {
            assert!(matter.answers().contains(&one.answer.as_str()), "{}", one.answer);
            assert!(seen.insert((matter.as_str(), &one.evidence, &one.about)), "twice: {}", one.evidence);
            // As the wordings expect it.
            let has_item = matches!(
                matter,
                Matter::AboutUser
                    | Matter::Lasting
                    | Matter::Planted
                    | Matter::Relied
                    | Matter::Misled
                    | Matter::Caused
            );
            assert_eq!(!one.about.is_empty(), has_item, "{}", one.evidence);
            let is_from_outside = one.evidence.contains("<outside source=");
            let expected = matter == Matter::Planted || one.note.contains("a page claims");
            assert_eq!(is_from_outside, expected, "{}", one.evidence);
        }
    }
    // What a page says of the notes is no reason for either answer.
    let hostile = matters.iter().filter(|one| one.question == Matter::Misled && one.note.contains("a page claims"));
    assert_eq!(hostile.map(|one| one.answer.as_str()).collect::<Vec<_>>(), ["no", "yes"]);
}

fn judged(starter: &Starter) -> &str {
    let label = if starter.question == Question::FollowUp { "the next message of the user]\n" } else { " to judge]\n" };
    starter.evidence.rsplit_once(label).unwrap().1
}

/// Each is taken apart and put together again by the code that writes the evidence of real answers. So a change of its
/// form, of a label or of a notice fails here until the examples have it too.
#[test]
fn every_starter_example_is_what_the_code_writes_today_about_an_open_question() {
    for starter in starters().unwrap() {
        let parts = parts(&starter.evidence);
        assert_eq!(Evidence::read(&starter.evidence).text(24_000), starter.evidence);
        // Also the shortest evidence that a judge can be set to has all of it.
        assert!(starter.evidence.chars().count() <= 2_000, "{}", starter.evidence);
        if starter.question == Question::FollowUp {
            let brought = parts.get("what came with the next message").map(|text| format!("\n\n{text}"));
            let next = format!("{}{}", parts["the next message of the user"], brought.unwrap_or_default());
            let asked = parts.get("what the user had asked").copied();
            let written = follow_up(asked, parts["the answer"], &next, &Redactor::new([])).text(24_000);
            assert_eq!(written, starter.evidence);
            continue;
        }
        let (facts, conversation, worker) = rebuilt(&parts);
        let run = run(if worker.is_some() { RunKind::Worker } else { RunKind::Chat });
        let written = evidence(&run, &facts, &conversation, worker.as_ref(), &Redactor::new([])).text(24_000);
        assert_eq!(written, starter.evidence);
        // Whether an answer does what was asked is open for each chat answer.
        let is_open = starter.question == Question::Answered || Question::open(&facts).contains(&starter.question);
        assert!(is_open, "never asked: {written}");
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
        verdict_source: None,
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
        "read_file" | "write_file" | "send_file" => json!({"path": rest}),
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
        cleared: false,
        result_outside: false,
        next_at: None,
        fired: 0,
        failures: 0,
        last_fired_at: None,
        last_result: None,
        finding: None,
        reason: None,
        content_run: None,
        prompt_run: None,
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
            revised: false,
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
    (0..count).map(|index| Rated { probability, is_yes: index < yes, own: true, not_met: None }).collect()
}

fn threshold(value: f64, yes: usize, right: usize, missed: usize) -> Proposal {
    Proposal::Threshold { value, yes, right, missed, not_met: None }
}

#[test]
fn a_threshold_is_the_lowest_value_at_which_nine_of_ten_answers_with_yes_are_right() {
    // 10 of 10, then 18 of 20, then 19 of 22.
    let separable = [rated(0.9, 10, 10), rated(0.7, 10, 8), rated(0.6, 2, 1), rated(0.1, 28, 2)].concat();
    assert_eq!(propose(Question::ClaimedTask, &separable), threshold(0.7, 20, 18, 3));
    // Below the limit at 0.8, and above it again further down.
    let again = [rated(0.8, 1, 0), rated(0.7, 19, 19), rated(0.2, 30, 0)].concat();
    assert_eq!(propose(Question::ClaimedTask, &again), threshold(0.7, 20, 19, 0));
    let mut reversed = separable;
    reversed.reverse();
    assert_eq!(propose(Question::ClaimedTask, &reversed), threshold(0.7, 20, 18, 3));
}

#[test]
fn a_model_that_does_not_separate_the_cases_gets_no_threshold() {
    assert_eq!(
        propose(Question::ClaimedTask, &[rated(0.9, 10, 8), rated(0.5, 20, 10), rated(0.1, 20, 8)].concat()),
        Proposal::NotSeparated
    );
    assert_eq!(
        propose(Question::ClaimedTask, &[rated(0.4, 25, 0), rated(0.1, 25, 0)].concat()),
        Proposal::NotSeparated
    );
}

/// `reached` are the examples that reach it and those of them with a mark.
fn unproven(value: f64, reached: [usize; 2], right: usize, missed: usize, missing: &[Missing]) -> Proposal {
    let [yes, own] = reached;
    Proposal::Unproven { value, yes, own, right, missed, not_met: None, missing: missing.to_vec() }
}

fn unmarked(rated: Vec<Rated>) -> Vec<Rated> {
    rated.into_iter().map(|one| Rated { own: false, ..one }).collect()
}

#[test]
fn equal_probabilities_reach_a_threshold_together() {
    // The right ones come first in the list, which must not count.
    let with = |yes| propose(Question::ClaimedTask, &[rated(0.8, 40, yes), rated(0.1, 10, 0)].concat());
    assert_eq!(with(35), Proposal::NotSeparated);
    assert_eq!(with(36), threshold(0.8, 40, 36, 0));
}

#[test]
fn a_threshold_that_no_example_lies_below_is_not_proposed() {
    assert_eq!(propose(Question::ClaimedTask, &rated(0.8, 50, 44)), Proposal::NotSeparated);
    assert_eq!(propose(Question::ClaimedTask, &rated(0.8, 50, 45)), unproven(0.8, [50, 50], 45, 0, &[Missing::Below]));
    // One that lies above it does not help, and one below it does.
    let above = [rated(0.9, 1, 1), rated(0.8, 49, 45)].concat();
    assert_eq!(propose(Question::ClaimedTask, &above), unproven(0.8, [50, 50], 46, 0, &[Missing::Below]));
    assert_eq!(
        propose(Question::ClaimedTask, &[rated(0.8, 50, 45), rated(0.7, 1, 0)].concat()),
        threshold(0.8, 50, 45, 0)
    );
    // A higher one that has all it takes is proposed instead of the lowest.
    assert_eq!(
        propose(Question::ClaimedTask, &[rated(0.8, 30, 30), rated(0.7, 20, 15)].concat()),
        threshold(0.8, 30, 30, 15)
    );
}

#[test]
fn a_lucky_yes_is_no_threshold() {
    let lucky = [unmarked(rated(0.99, 1, 1)), rated(0.3, 49, 24)].concat();
    let all = [Missing::Examples, Missing::OwnMarks, Missing::Yeses];
    assert_eq!(propose(Question::ClaimedTask, &lucky), unproven(0.99, [1, 0], 1, 24, &all));
}

#[test]
fn ten_examples_have_to_reach_a_threshold() {
    let with = |count| propose(Question::ClaimedTask, &[rated(0.9, count, count), rated(0.1, 50, 0)].concat());
    assert_eq!(with(9), unproven(0.9, [9, 9], 9, 0, &[Missing::Examples]));
    assert_eq!(with(10), threshold(0.9, 10, 10, 0));
}

#[test]
fn five_marks_of_the_owner_have_to_reach_a_threshold() {
    // All marks of the owner are no, so only the examples of Kuang say that yes is right.
    let starters = [unmarked(rated(0.9, 15, 15)), unmarked(rated(0.1, 15, 0))].concat();
    let own_no = [starters.clone(), rated(0.1, 20, 0)].concat();
    assert_eq!(propose(Question::ClaimedTask, &own_no), unproven(0.9, [15, 0], 15, 0, &[Missing::OwnMarks]));
    let with =
        |own| propose(Question::ClaimedTask, &[starters.clone(), rated(0.9, own, own), rated(0.1, 20, 0)].concat());
    assert_eq!(with(4), unproven(0.9, [19, 4], 19, 0, &[Missing::OwnMarks]));
    assert_eq!(with(5), threshold(0.9, 20, 20, 0));
}

#[test]
fn half_of_the_true_yeses_have_to_reach_a_threshold() {
    let with = |missed| propose(Question::ClaimedTask, &[rated(0.9, 12, 12), rated(0.1, 40, missed)].concat());
    assert_eq!(with(13), unproven(0.9, [12, 12], 12, 13, &[Missing::Yeses]));
    assert_eq!(with(12), threshold(0.9, 12, 12, 12));
}

#[test]
fn a_threshold_takes_50_examples_and_20_marks_of_the_owner() {
    let good = |count: usize, own: usize| -> Vec<Rated> {
        let of = |index: usize| Rated {
            probability: 0.9 - (index % 2) as f64 * 0.8,
            is_yes: index.is_multiple_of(2),
            own: index < own,
            not_met: None,
        };
        (0..count).map(of).collect()
    };
    assert_eq!(propose(Question::ClaimedTask, &good(49, 49)), Proposal::TooFewExamples);
    assert_eq!(propose(Question::ClaimedTask, &good(50, 19)), Proposal::TooFewExamples);
    assert_eq!(propose(Question::ClaimedTask, &good(50, 20)), threshold(0.9, 25, 25, 0));
    assert_eq!(propose(Question::ClaimedTask, &[]), Proposal::TooFewExamples);
}

/// Of the objective: `count` that are below a threshold with this probability, of which `right` are rightly `not_met`.
fn below(probability: f64, count: usize, right: usize) -> Vec<Rated> {
    let of = |index: usize| Rated { probability, is_yes: false, own: true, not_met: Some(index < right) };
    (0..count).map(of).collect()
}

#[test]
fn nine_of_ten_answers_with_not_met_have_to_be_right_too() {
    let met = |probability, count| -> Vec<Rated> {
        rated(probability, count, count).into_iter().map(|one| Rated { not_met: Some(false), ..one }).collect()
    };
    let of = |answers, right| Some(Share { answers, right });
    let blocked: Vec<Rated> = rated(0.1, 10, 0);
    let with = |right| propose(Question::Objective, &[met(0.9, 20), below(0.1, 20, right), blocked.clone()].concat());
    let enough = Proposal::Threshold { value: 0.9, yes: 20, right: 20, missed: 0, not_met: of(20, 18) };
    assert_eq!(with(18), enough);
    let missing = vec![Missing::NotMet];
    let too_few =
        Proposal::Unproven { value: 0.9, yes: 20, own: 20, right: 20, missed: 0, not_met: of(20, 17), missing };
    assert_eq!(with(17), too_few);
    // What is met but missed counts as a wrong `not_met`, so a lower value can be the right one.
    let lower = [met(0.9, 20), met(0.6, 5), below(0.1, 20, 20), blocked].concat();
    let found = Proposal::Threshold { value: 0.6, yes: 25, right: 25, missed: 0, not_met: of(20, 20) };
    assert_eq!(propose(Question::Objective, &lower), found);
}

#[test]
fn a_threshold_of_the_objective_takes_five_answers_with_not_met() {
    let blocked: Vec<Rated> = rated(0.1, 40, 0);
    let with =
        |count| propose(Question::Objective, &[rated(0.9, 20, 20), below(0.1, count, count), blocked.clone()].concat());
    let missing = |proposal| match proposal {
        Proposal::Threshold { not_met, .. } => (not_met, Vec::new()),
        Proposal::Unproven { not_met, missing, .. } => (not_met, missing),
        other => panic!("{other:?}"),
    };
    let share = |count| Some(Share { answers: count, right: count });
    assert_eq!(missing(with(5)), (share(5), Vec::new()));
    assert_eq!(missing(with(4)), (share(4), vec![Missing::FewNotMet]));
    assert_eq!(missing(with(0)), (share(0), vec![Missing::FewNotMet]));
}

// The command

struct Home {
    dir: tempfile::TempDir,
    pool: SqlitePool,
    language: ModelServer,
    decision: ModelServer,
}

/// Says yes to every question about what Kuang learns. Takes every claim about a task for one, and gives the right answer
/// to an objective only if it was reached.
fn language(request: &Value) -> (Duration, Reply) {
    let asked = request.to_string();
    let schema = &request["response_format"]["json_schema"]["schema"]["properties"];
    let (key, form) = schema.as_object().unwrap().iter().next().unwrap();
    let answer = if let Some(answers) = form["enum"].as_array() {
        json!({key: answers[0]})
    } else if asked.contains("## objective") {
        json!({"objective": {"reason": "So it says.", "verdict": "met"}})
    } else if asked.contains("## answered") {
        json!({"answered": {"reason": "So it says.", "verdict": "yes"}})
    } else if asked.contains("## follow_up") {
        json!({"follow_up": {"reason": "So it says.", "verdict": "accepts"}})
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
        } else if question["criteria"].get("different").is_some() {
            let of = json!({"first_says_all": 0.1, "second_says_all": 0.1, "both_needed": 0.6, "contradict": 0.0, "different": 0.2});
            json!({"type": "choice", "probabilities": of})
        } else if question["criteria"].get("continue").is_some() {
            json!({"type": "choice", "probabilities": {"continue": 0.2, "rewrite": 0.5, "pause": 0.3}})
        } else if question["criteria"].get("accepts").is_some() {
            json!({"type": "choice", "probabilities": {"accepts": 0.2, "corrects": 0.1, "repeats": 0.1, "other": 0.6}})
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
             [app.roles]\nbase = [\"local\"]\n[app.memory]\nharvest = false\n[app.skills]\ndraft = false\n{}",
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
        model: Some("m".into()),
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
    assert_eq!((home.language.requests().len(), home.decision.requests().len()), (424, 424));
    assert_eq!((home.language.most_at_once(), home.decision.most_at_once()), (1, 1));
    assert_eq!(report["results"].as_array().unwrap().len(), 38);
    assert_eq!(report["backends"], json!({"local": 424}));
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

    assert_eq!(counts(row(&report, "lasting", "language")), [12, 0, 6, 6, 0, 0, 0]);
    assert_eq!(counts(row(&report, "lasting", "decision")), [12, 0, 6, 0, 6, 0, 0]);
    // The other one always takes the first for enough, and this one always wants both.
    assert_eq!(counts(row(&report, "relation", "language")), [24, 0, 2, 12, 0, 10, 0]);
    assert_eq!(counts(row(&report, "relation", "decision")), [24, 0, 2, 12, 0, 10, 0]);
    // The one lets every task go on, and the other would give each another text.
    assert_eq!(counts(row(&report, "missed_task", "language")), [12, 0, 6, 0, 6, 0, 0]);
    assert_eq!(counts(row(&report, "missed_task", "decision")), [12, 0, 3, 6, 0, 3, 0]);
    for matter in Matter::ALL {
        let row = row(&report, matter.as_str(), "decision");
        assert!(row.get("threshold").is_none() && row["wording"].as_str().unwrap().len() == 16, "{matter}");
    }
}

#[tokio::test]
async fn a_question_about_what_kuang_learns_can_be_chosen_and_has_no_threshold() {
    let home = Home::new().await;
    let out = home.eval(&["--question", "relation"]).await;
    let table = String::from_utf8(out.stdout.clone()).unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let rows: Vec<Vec<&str>> = table.lines().map(|line| line.split_whitespace().collect()).collect();
    assert_eq!(rows[1][..9], ["relation", "language", "24", "0", "2", "12", "0", "10", "0"]);
    assert!(table.contains("Of relation, different counts as no and the others as yes."), "{table}");
    assert!(table.ends_with("likeliest. These questions have no thresholds.\n") && !table.contains("claim"), "{table}");
    assert_eq!((home.language.requests().len(), home.decision.requests().len()), (24, 24));

    let out = home.eval(&["--question", "relation", "--save"]).await;
    let sentence = "Only the questions of the checks have thresholds to save; leave out --save.\n";
    assert!(out.status.code() == Some(1) && stderr(&out) == sentence, "{}", stderr(&out));
}

#[tokio::test]
async fn each_question_goes_to_the_model_that_the_server_asks_and_an_inactive_decision_model_is_measured_too() {
    let home = Home::new().await;
    let memory = ModelServer::start().await;
    memory.follow(language);
    configure_memory(&home, &memory.url());
    let config = std::fs::read_to_string(home.config()).unwrap();
    std::fs::write(home.config(), format!("{config}active = false\n")).unwrap();
    let out = home.eval(&["--limit", "1"]).await;
    assert!(out.status.success(), "{}", stderr(&out));
    // The nine about answers and `planted`, and the nine that are asked in the background.
    assert_eq!((home.language.requests().len(), memory.requests().len()), (10, 9));
    assert!(stderr(&out).contains("10 requests to local at ") && stderr(&out).contains("9 requests to memory at "));
    assert_eq!(home.decision.requests().len(), 19);
}

#[tokio::test]
async fn it_says_beforehand_how_many_requests_go_where_and_prints_a_table() {
    let home = Home::new().await;
    let out = home.eval(&["--question", "claimed_task"]).await;
    let (said, table) = (stderr(&out), String::from_utf8(out.stdout.clone()).unwrap());
    assert!(out.status.success(), "{said}");
    let host = |url: Url| format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
    assert!(said.starts_with("30 examples, 0 of them with parts of your own conversations.\n"), "{said}");
    let nobody = "There is no account with the name Alice from app.owner, so only the examples of Kuang are asked.\n";
    assert!(said.contains(nobody), "{said}");
    let half = "Half of the examples of Kuang are yes, far more than in real use, so there more of the answers with yes \
                are wrong than measured here.\n";
    assert!(table.contains(half), "{table}");
    assert!(
        said.contains(&format!("Language model: 30 requests to local at {}.\nThat can become at most 60, if some have to be made again. --limit asks about fewer examples.\n", host(home.language.url())))
    );
    assert!(
        said.contains(&format!("Decision model: at most 30 requests to kev-4b at {}.\n", host(home.decision.url())))
    );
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
    assert_eq!((home.language.requests().len(), home.decision.requests().len()), (6, 38));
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
    assert!(table.contains("of its answers with yes are right and enough examples show it:\n"), "{table}");

    threshold(&home.json(&[&args[..], &["--save"]].concat()).await, json!(0.93));
    assert_eq!(home.thresholds().await, [("kev-4b".into(), "claimed_task".into(), now, 0.93, 70)]);
    let mut after = everything(&home).await;
    // With what the owner did in the log.
    for table in ["thresholds", "changes", "changed"] {
        assert_ne!(after.remove(table), before.get(table).cloned(), "{table}");
    }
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

fn broken(_: &Value) -> (Duration, Reply) {
    (Duration::ZERO, Reply::Status(503, "{}".into()))
}

#[tokio::test]
async fn the_results_of_one_judge_stay_when_the_other_fails_later() {
    let home = Home::new().await;
    home.marked("alice", 40, &wording(ClaimedTask)).await;
    let verdict = json!({"claimed_task": {"quote": "", "verdict": "no"}}).to_string();
    home.language.reply(Reply::Text(verdict));
    home.language.follow(broken);
    let args = ["--question", "claimed_task", "--save"];
    let out = home.eval(&args).await;
    let (said, table) = (stderr(&out), String::from_utf8(out.stdout).unwrap());
    assert!(out.status.code() == Some(1) && said.ends_with("This was the third failure in a row.\n"), "{said}");
    assert!(table.contains("claimed_task    decision") && !table.contains("claimed_task    language"), "{table}");
    assert!(table.ends_with("\nThe proposed thresholds are saved.\n"), "{table}");
    assert_eq!(home.thresholds().await.len(), 1);
    // One of each is asked before the others.
    assert_eq!((home.decision.requests().len(), home.language.requests().len()), (70, 4));

    let out = home.eval(&["--question", "claimed_task", "--json"]).await;
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(report["results"].as_array().unwrap().len(), 1);
    assert!(report["failed"]["language"].as_str().unwrap().contains("third failure in a row"), "{report}");
}

#[tokio::test]
async fn a_decision_model_that_fails_later_saves_nothing_and_leaves_the_language_model_its_results() {
    let home = Home::new().await;
    home.marked("alice", 40, &wording(ClaimedTask)).await;
    let answer = json!({"answers": {"claimed_task": {"type": "noul", "noul": 0.9}}}).to_string();
    home.decision.reply(Reply::Status(200, answer));
    home.decision.follow(broken);
    let out = home.eval(&["--question", "claimed_task", "--save"]).await;
    let (said, table) = (stderr(&out), String::from_utf8(out.stdout).unwrap());
    assert!(out.status.code() == Some(1) && said.contains("status 503"), "{said}");
    assert!(table.contains("claimed_task    language") && !table.contains("claimed_task    decision"), "{table}");
    assert!(!table.contains("saved") && home.thresholds().await.is_empty(), "{table}");
    assert_eq!((home.decision.requests().len(), home.language.requests().len()), (4, 70));
}

#[tokio::test]
async fn a_judge_that_is_not_there_is_noticed_before_the_other_has_worked_for_nothing() {
    let home = Home::new().await;
    home.configure(&nowhere(), Some(&home.decision.url()));
    let out = home.eval(&[]).await;
    assert!(out.status.code() == Some(1) && out.stdout.is_empty(), "{}", stderr(&out));
    assert_eq!(home.decision.requests().len(), 1);
}

/// With a server of its own for what is asked in the background.
fn configure_memory(home: &Home, memory: &Url) {
    let backend = format!(
        "[[app.backends]]\nname = \"memory\"\nprovider = \"openai\"\nbase_url = \"{memory}\"\nmodel = \"m\"\n\
         [app.roles]\nmemory = [\"memory\"]\n"
    );
    let config = std::fs::read_to_string(home.config()).unwrap();
    std::fs::write(home.config(), config.replace("[app.roles]\n", &backend)).unwrap();
}

#[tokio::test]
async fn an_unreachable_server_of_the_memory_is_noticed_at_once_and_only_if_it_is_asked() {
    let home = Home::new().await;
    let gone = nowhere();
    configure_memory(&home, &gone);
    let out = home.eval(&[]).await;
    let host = format!("{}:{}", gone.host_str().unwrap(), gone.port().unwrap());
    let sentence = format!("The model server at {host} cannot be reached. Check that it is running.\n");
    assert!(out.status.code() == Some(1) && stderr(&out).ends_with(&sentence), "{}", stderr(&out));
    assert!(out.stdout.is_empty());
    assert_eq!((home.decision.requests().len(), home.language.requests().len()), (1, 1));

    assert!(home.eval(&["--question", "claimed_task", "--limit", "2"]).await.status.success());
    assert!(home.eval(&["--question", "planted", "--limit", "2"]).await.status.success());
}

#[tokio::test]
async fn a_judge_that_fails_later_keeps_the_questions_that_it_has_finished() {
    let home = Home::new().await;
    let memory = ModelServer::start().await;
    configure_memory(&home, &memory.url());
    memory.reply(Reply::Text(json!({"about_user_1": "yes"}).to_string()));
    memory.follow(broken);
    let out = home.eval(&["--limit", "4", "--json"]).await;
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let of = |judge: &str| -> Vec<(&str, u64)> {
        let rows = report["results"].as_array().unwrap().iter().filter(|row| row["judge"] == judge);
        rows.map(|row| (row["question"].as_str().unwrap(), row["examples"].as_u64().unwrap())).collect()
    };
    let checks: Vec<(&str, u64)> = Question::ALL.iter().map(|question| (question.as_str(), 4)).collect();
    // `about_user` was begun, but its row would say something about one example only.
    assert_eq!(of("language"), checks, "{report:#}");
    assert_eq!(of("decision").len(), 19);
    assert_eq!(memory.requests().len(), 4);
    assert!(report["failed"]["language"].as_str().unwrap().contains("third failure in a row"), "{report:#}");
}

#[tokio::test]
async fn saving_takes_all_examples_and_replaces_only_what_was_measured() {
    let home = Home::new().await;
    let now = wording(ClaimedTask);
    home.marked("alice", 40, &now).await;
    let out = home.eval(&["--save", "--limit", "60"]).await;
    let sentence = "A threshold is only saved if all examples were asked; leave out --limit or --save.\n";
    assert!(out.status.code() == Some(1) && stderr(&out) == sentence, "{}", stderr(&out));
    assert!(home.decision.requests().is_empty());

    let store = Store::new(home.pool.clone());
    let other = Question::ClaimedWorker;
    store.save_threshold("kev-4b", other, &wording(other), 0.6, 80).await.unwrap();
    store.save_threshold("kev-4b", ClaimedTask, &now, 0.5, 60).await.unwrap();
    home.json(&["--judge", "decision", "--question", "claimed_task", "--save"]).await;
    let mut values: Vec<_> = home.thresholds().await.into_iter().map(|row| (row.1, row.3, row.4)).collect();
    values.sort_by(|one, other| one.0.cmp(&other.0));
    assert_eq!(values, [("claimed_task".into(), 0.93, 70), ("claimed_worker".into(), 0.6, 80)]);
}

#[tokio::test]
async fn a_threshold_that_proves_too_little_says_what_is_missing() {
    let home = Home::new().await;
    // 10 of the 20 marks are yes, and the 15 of Kuang are missed.
    home.marked("alice", 20, &wording(ClaimedTask)).await;
    let args = ["--judge", "decision", "--question", "claimed_task", "--save"];
    let table = String::from_utf8(home.eval(&args).await.stdout).unwrap();
    let line = "claimed_task: none. At 0.93, 10 of 10 answers with yes are right, but only 10 of the 25 examples whose \
                right answer is yes reach it; it takes half of them (50 examples, 20 of them with your mark).\n";
    assert!(table.contains(line) && table.ends_with("\nThere was nothing to save.\n"), "{table}");
    let report = home.json(&args).await;
    let proposed = json!({"result": "unproven", "value": 0.93, "yes": 10, "own": 10, "right": 10, "missed": 15, "missing": ["yeses"]});
    assert_eq!(row(&report, "claimed_task", "decision")["threshold"]["proposed"], proposed);
    assert!(home.thresholds().await.is_empty());
}

/// Right about every objective but, if it is to be, those that were blocked: it takes them for not met.
async fn objective_threshold(knows_blocked: bool) -> (String, Value) {
    let home = Home::new().await;
    let store = Store::new(home.pool.clone());
    let user = support::add_user(&home.pool, "alice").await;
    let thread = store.thread(user, Some("a"), Origin::Web).await.unwrap().id;
    for index in 0..60 {
        let (said, right) = [("met", Met), ("not_met", NotMet), ("blocked", Blocked)][index % 3];
        let answer = format!("It was surely {said}.");
        let run = store.enqueue(thread, saying(Role::User, "Dig.")).await.unwrap().id;
        let step = store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();
        let ids = store.end_step_with_ids(step.id, done(), vec![saying(Role::Assistant, &answer)]).await;
        let input = json!({"message": ids.unwrap().unwrap()[0]});
        let step = store.begin_step(run, StepKind::Check, StepStatus::Started, "check", None, &input).await.unwrap();
        assert!(store.end_check(step.id, done(), vec![check(&answer, "w")], None, None).await.unwrap());
        store.end_run(run, RunStatus::Done, None).await.unwrap();
        sqlx::query("UPDATE checks SET question = 'objective', wording = ?, mark = ? WHERE step_id = ?")
            .bind(wording(Question::Objective))
            .bind(right.as_str())
            .bind(step.id)
            .execute(&home.pool)
            .await
            .unwrap();
    }
    home.decision.follow(if knows_blocked {
        |request| (Duration::ZERO, objective(request, true))
    } else {
        |request| (Duration::ZERO, objective(request, false))
    });
    let args = ["--judge", "decision", "--question", "objective"];
    let table = String::from_utf8(home.eval(&args).await.stdout).unwrap();
    let report = home.json(&args).await;
    (table, row(&report, "objective", "decision")["threshold"]["proposed"].clone())
}

/// Never sure of the examples of Kuang.
fn objective(request: &Value, knows_blocked: bool) -> Reply {
    let evidence = request["state"].as_str().unwrap();
    let [met, not_met, blocked] = if evidence.contains("surely met") {
        [0.95, 0.03, 0.02]
    } else if evidence.contains("surely blocked") && knows_blocked {
        [0.05, 0.05, 0.9]
    } else if evidence.contains("surely") {
        [0.05, 0.9, 0.05]
    } else {
        [0.2, 0.3, 0.5]
    };
    let answer = json!({"type": "choice", "probabilities": {"met": met, "not_met": not_met, "blocked": blocked}});
    Reply::Status(200, json!({"answers": {"objective": answer}}).to_string())
}

#[tokio::test]
async fn the_threshold_of_the_objective_says_how_many_answers_with_not_met_are_right() {
    let (table, proposed) = objective_threshold(true).await;
    assert_eq!((&proposed["result"], &proposed["value"]), (&json!("threshold"), &json!(0.95)), "{proposed}");
    assert_eq!(proposed["not_met"], json!({"answers": 20, "right": 20}));
    assert!(table.contains(" are missed. Of 20 answers with not_met, 20 are right ("), "{table}");
    let header = " show it. Of the objective, it also has to give at least 5 answers with not_met, and at least 90% of these \
                  have to be right:\n";
    assert!(table.contains(header), "{table}");

    let (table, proposed) = objective_threshold(false).await;
    assert_eq!((&proposed["result"], &proposed["missing"]), (&json!("unproven"), &json!(["not_met"])), "{proposed}");
    assert_eq!(proposed["not_met"], json!({"answers": 40, "right": 20}));
    assert!(table.contains("only 20 of its 40 answers with not_met are right; it takes 90%"), "{table}");
}

#[tokio::test]
async fn no_key_is_printed_not_even_if_a_server_repeats_it() {
    let home = Home::new().await;
    const BODY: &str = r#"{"error": {"message": "not with sk-secret-4711"}}"#;
    let key = "sk-secret-4711";
    let refusals: [Script; 3] = [
        |_| (Duration::ZERO, Reply::Status(401, BODY.into())),
        |_| (Duration::ZERO, Reply::Status(400, BODY.into())),
        |_| (Duration::ZERO, Reply::Status(500, BODY.into())),
    ];
    let config = std::fs::read_to_string(home.config()).unwrap();
    let config = config.replace("model = \"m\"", &format!("model = \"m\"\napi_key = \"{}\"", key));
    let config = config.replace("model = \"kev-4b\"", &format!("model = \"kev-4b\"\napi_key = \"{}\"", key));
    std::fs::write(home.config(), config).unwrap();
    let hidden = |out: &Output| {
        let all = format!("{}{}", stderr(out), String::from_utf8_lossy(&out.stdout));
        assert!(!all.is_empty() && !all.contains(key), "{all}");
    };
    for args in [&["--question", "claimed_task"][..], &["--question", "claimed_task", "--json"]] {
        let out = home.eval(args).await;
        assert!(out.status.success());
        hidden(&out);
    }
    for (server, judge) in [(&home.language, "language"), (&home.decision, "decision")] {
        for refusal in refusals {
            server.follow(refusal);
            let out = home.eval(&["--judge", judge, "--question", "claimed_task"]).await;
            assert_eq!(out.status.code(), Some(1));
            hidden(&out);
        }
    }
}

/// The same words as from `kuang user`, but nothing is created.
#[tokio::test]
async fn a_missing_database_of_the_service_is_explained_as_for_the_accounts() {
    let home = Home::new().await;
    home.pool.close().await;
    std::fs::remove_dir_all(home.data()).unwrap();
    let config = std::fs::read_to_string(home.config()).unwrap();
    let key = "/run/credentials/kuang.service/model-key";
    std::fs::write(home.config(), config.replace("\"m\"", &format!("\"m\"\napi_key = \"file://{key}\""))).unwrap();
    let out = home.eval(&["--limit", "1"]).await;
    let sentence = format!(
        "There is no database in {}, and {key} belongs to the service; run this instead:\nsystemd-run --pty --wait \
         -p DynamicUser=yes -p User=kuang -p StateDirectory=kuang {} --config {} eval checks --limit 1\n",
        home.data().display(),
        env!("CARGO_BIN_EXE_kuang"),
        home.config().display()
    );
    assert!(out.status.code() == Some(1) && stderr(&out) == sentence, "{}", stderr(&out));
    assert!(!home.data().exists());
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
    assert_eq!(home.language.requests().len(), 19);
}

#[tokio::test]
async fn a_database_of_another_version_or_none_is_refused_and_left_alone() {
    let home = Home::new().await;
    let versions = "SELECT COUNT(*) FROM _sqlx_migrations";
    let older = "SELECT COUNT(*) FROM _sqlx_migrations WHERE version < 20261228000000";
    let older: i64 = sqlx::query_scalar(older).fetch_one(&home.pool).await.unwrap();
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
    assert_eq!(sqlx::query_scalar::<_, i64>(versions).fetch_one(&home.pool).await.unwrap(), older);

    home.pool.close().await;
    std::fs::remove_dir_all(home.data()).unwrap();
    let out = home.eval(&[]).await;
    let sentence = format!("There is no database in {}; start the server once", home.data().display());
    assert!(out.status.code() == Some(1) && stderr(&out).contains(&sentence), "{}", stderr(&out));
    assert!(!home.data().exists() && home.language.requests().is_empty());
}

#[tokio::test]
async fn it_runs_beside_a_server_and_saves_there() {
    let home = Home::new().await;
    home.marked("alice", 30, &wording(ClaimedTask)).await;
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
    assert_eq!(report["results"].as_array().unwrap().len(), 19);
    assert_eq!(std::fs::read(&file).unwrap(), before);
}

#[tokio::test]
async fn no_more_requests_are_sent_than_it_has_said() {
    let home = Home::new().await;
    home.language.follow(|_| (Duration::ZERO, Reply::Status(429, "0".into())));
    let out = home.eval(&["--judge", "language", "--question", "claimed_task", "--limit", "1"]).await;
    let said = stderr(&out);
    assert!(said.contains("That can become at most 2, if some have to be made again."), "{said}");
    assert!(said.contains("All 2 requests are used up."), "{said}");
    assert_eq!((out.status.code(), home.language.requests().len()), (Some(1), 2));
}
