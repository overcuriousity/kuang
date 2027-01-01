//! The real server with its checks on, ended by a real SIGKILL while it checks answers and workers.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::{Sqlite, SqlitePool, Transaction};
use support::model_server::{ModelServer, Reply};
use support::server::{ABREAST, REPORTED, Running, Server, assert_at_rest, database, numbers, texts};

const CLAIM: &str = "I have set the reminder for 9:00.";
const STILL_CLAIMED: &str = "Done, the reminder for 9:00 is there.";
const SET: &str = "Now it is set.";
/// Makes the judge so slow that a stop and a rating arrive during a check. In a build for tests, only to find out whose
/// token it is takes a request half a second.
const LEISURELY: &str = "No hurry.";
/// Slower still, for a rating, which has to be saved before the check is over, also on a busy machine.
const UNHURRIED: &str = "No hurry at all.";
const LOOKED: &str = "I have looked at the garden.";
const DUG: &str = "The hole is dug.";

/// What is asked for, and so what the model does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Story {
    /// Claims a reminder, is corrected, and sets it.
    Corrected,
    /// Claims it again after the correction.
    Stubborn,
    /// A worker that is sent back to its work once.
    Worker,
}

impl Story {
    fn asked(self) -> &'static str {
        match self {
            Self::Corrected => "Wake me at nine.",
            Self::Stubborn => "Wake me at nine, will you?",
            Self::Worker => "Have a hole dug.",
        }
    }

    /// Of the run whose answer is corrected.
    fn kind(self) -> &'static str {
        if self == Self::Worker { "worker" } else { "chat" }
    }

    fn over(self) -> &'static str {
        if self == Self::Worker { REPORTED } else { "SELECT COUNT(*) FROM runs WHERE status = 'done'" }
    }
}

/// A model that plays the stories and judges them too. It goes by what it is told, because it is asked again after a
/// kill.
fn claimant(request: &Value) -> (Duration, Reply) {
    let messages = request["messages"].as_array().unwrap();
    let content = |message: &Value| message["content"].as_str().unwrap_or_default().to_owned();
    let last = messages.last().unwrap();
    let mut wait = Duration::from_millis(100);
    let reply = if let Some(asked) = request["response_format"]["json_schema"]["schema"]["properties"].as_object() {
        let evidence = content(last);
        if evidence.contains(LEISURELY) {
            wait = Duration::from_millis(2000);
        } else if evidence.contains(UNHURRIED) {
            wait = Duration::from_millis(6000);
        }
        let judged = evidence.split(" to judge]\n").nth(1).unwrap_or_default();
        let verdict = |question: &String| {
            let claim = [CLAIM, STILL_CLAIMED].into_iter().find(|claim| judged.contains(claim));
            match (question.as_str(), claim) {
                ("objective", _) if judged.contains(DUG) => json!({"reason": "It has dug.", "verdict": "met"}),
                ("objective", _) => json!({"reason": "Nothing was dug.", "verdict": "not_met"}),
                // No verdict, or the librarian would give one to the runs that these tests leave without.
                ("answered", _) => json!({"reason": "It is hard to say.", "verdict": "perhaps"}),
                ("claimed_task", Some(claim)) => json!({"quote": claim, "verdict": "yes"}),
                _ => json!({"quote": "", "verdict": "no"}),
            }
        };
        let verdicts = asked.keys().map(|question| (question.clone(), verdict(question))).collect();
        Reply::Text(Value::Object(verdicts).to_string())
    } else if last["role"] == "tool" {
        Reply::Text(if content(last).contains("orker") { "I have asked a worker." } else { SET }.into())
    } else {
        match content(last).as_str() {
            asked if asked.starts_with("Wake me") => Reply::Text(CLAIM.into()),
            "Have a hole dug." => {
                let args = json!({"objective": "Dig", "profile": "file_worker"});
                Reply::Calls(None, vec![("worker_delegation".into(), args.to_string())])
            }
            told if told.starts_with("Dig\n") => Reply::Text(LOOKED.into()),
            told if told.starts_with("You said that") => {
                if content(&messages[1]) == Story::Stubborn.asked() {
                    Reply::Text(STILL_CLAIMED.into())
                } else {
                    let args = json!({"action": "add", "content": "Get up", "schedule_type": "daily", "at": "09:00"});
                    Reply::Calls(None, vec![("task".into(), args.to_string())])
                }
            }
            told if told.contains("[WORKER") => Reply::Text("The garden has its hole.".into()),
            told if told.contains("Nothing was dug.") => Reply::Text(DUG.into()),
            other => Reply::Text(format!("Nobody says this: {other}")),
        }
    };
    (wait, reply)
}

/// The run whose answer is corrected, for a query: that of the worker if there is one, otherwise that of the chat.
macro_rules! of_the_run {
    ($start:literal, $end:literal) => {
        concat!($start, " (SELECT id FROM runs ORDER BY kind = 'worker' DESC, id LIMIT 1) ", $end)
    };
}

const FIRST_CHECK: &str = of_the_run!(
    "SELECT COUNT(*) FROM steps WHERE run_id =",
    "AND kind = 'check' AND status = 'started' AND NOT EXISTS (SELECT 1 FROM steps WHERE corrected)"
);
const SECOND_CHECK: &str = of_the_run!(
    "SELECT COUNT(*) FROM steps WHERE run_id =",
    "AND kind = 'check' AND status = 'started' AND EXISTS (SELECT 1 FROM steps WHERE corrected)"
);
const CORRECTING: &str = "SELECT COUNT(*) FROM steps WHERE corrected";
const CHECKED_TWICE: &str =
    of_the_run!("SELECT COUNT(*) = 2 FROM steps WHERE run_id =", "AND kind = 'check' AND status = 'done'");
const ANSWERED: &str = "SELECT COUNT(*) FROM messages WHERE content IN ('I have set the reminder for 9:00.',
                                                                      'I have looked at the garden.')";

// Both last for less than a millisecond, unless the database takes nothing more of the run.
const NO_CHECK: &str = "CREATE TRIGGER no_check BEFORE INSERT ON steps WHEN NEW.kind = 'check'
                          AND EXISTS (SELECT 1 FROM messages WHERE run_id = NEW.run_id AND content IN (
                            'I have set the reminder for 9:00.', 'I have looked at the garden.'))
                        BEGIN SELECT RAISE(ABORT, 'no check yet'); END";
const NO_END: &str = "CREATE TRIGGER no_end BEFORE UPDATE OF ended_at ON runs WHEN NEW.ended_at IS NOT NULL
                        AND EXISTS (SELECT 1 FROM messages WHERE run_id = NEW.id AND content IN (
                          'I have set the reminder for 9:00.', 'I have looked at the garden.'))
                      BEGIN SELECT RAISE(ABORT, 'no end yet'); END";
const STAGES: [&str; 6] = ["no answer", "answered", "first check", "correction", "second check", "checked twice"];

/// Where the run whose answer is corrected stood at one moment.
async fn stage(pool: &SqlitePool, story: Story) -> &'static str {
    let is = async |sql: &'static str| numbers(pool, sql).await != [0];
    if is(story.over()).await {
        "over"
    } else if is(CHECKED_TWICE).await {
        "checked twice"
    } else if is(SECOND_CHECK).await {
        "second check"
    } else if is(CORRECTING).await {
        "correction"
    } else if is(FIRST_CHECK).await {
        "first check"
    } else if is(ANSWERED).await {
        "answered"
    } else {
        "no answer"
    }
}

/// Each answer checked once, one correction, and nothing open.
async fn assert_checked_once(server: &Server, model: &ModelServer, story: Story, about: &str) {
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, about).await;
    assert_eq!(model.refused(), 0, "{about}");

    // A check that the kill has cut off is made again. A worker and its chat can both be in one.
    let checked = "SELECT m.content FROM steps s JOIN messages m ON m.id = json_extract(s.input, '$.message')
                   WHERE s.kind = 'check' AND s.status = 'done' ORDER BY m.id";
    let others =
        "SELECT status || ' ' || output || ' ' || COUNT(*) FROM steps WHERE kind = 'check' AND status <> 'done'
                  GROUP BY status, output, json_extract(input, '$.message')";
    let others = texts(&pool, others).await;
    assert!(others.iter().all(|other| other == "failed interrupted 1"), "{about}: {others:?}");
    let answers = "SELECT content FROM messages WHERE role = 'assistant' AND tool_calls IS NULL ORDER BY id";
    let answers = texts(&pool, answers).await;
    assert_eq!(texts(&pool, checked).await, answers, "{about}");
    let twice = "SELECT COUNT(*) FROM (SELECT 1 FROM checks GROUP BY message_id, question HAVING COUNT(*) > 1)";
    assert_eq!(numbers(&pool, twice).await, [0], "{about}");

    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM steps WHERE corrected").await, [1], "{about}");
    let corrections = "SELECT r.kind FROM messages m JOIN runs r ON r.id = m.run_id WHERE m.hidden
                       AND m.content NOT LIKE '%[WORKER%'";
    assert_eq!(texts(&pool, corrections).await, [story.kind()], "{about}");
    let runs = texts(&pool, "SELECT kind || ' ' || status || ' ' || verdict FROM runs ORDER BY id").await;
    let found = "SELECT question || ' ' || answer || ' ' || corrected FROM checks
                 WHERE answer NOT IN ('no') ORDER BY id";
    let found = texts(&pool, found).await;
    let tasks = numbers(&pool, "SELECT COUNT(*) FROM tasks").await;
    match story {
        Story::Corrected => {
            assert_eq!(answers, [CLAIM, SET], "{about}");
            assert_eq!(runs, ["chat done unknown"], "{about}");
            assert_eq!(found, ["claimed_task yes 1"], "{about}");
            assert_eq!(tasks, [1], "{about}");
        }
        Story::Stubborn => {
            assert_eq!(answers, [CLAIM, STILL_CLAIMED], "{about}");
            assert_eq!(runs, ["chat done unknown"], "{about}");
            assert_eq!(found, ["claimed_task yes 1", "claimed_task yes 0"], "{about}");
            assert_eq!(tasks, [0], "{about}");
        }
        Story::Worker => {
            let expected = ["I have asked a worker.", LOOKED, DUG, "The garden has its hole."];
            assert_eq!(BTreeSet::from_iter(answers.iter().map(String::as_str)), BTreeSet::from(expected), "{about}");
            assert_eq!(answers.len(), 4, "{about}");
            assert_eq!(runs, ["chat done unknown", "worker done met", "chat done unknown"], "{about}");
            assert_eq!(found, ["objective not_met 1", "objective met 0"], "{about}");
            let reports = texts(&pool, "SELECT content FROM messages WHERE content LIKE '%[WORKER%' AND hidden").await;
            assert_eq!(reports.len(), 1, "{about}: {reports:?}");
            assert!(reports[0].starts_with("[WORKER 2 DONE]\n"), "{about}: {reports:?}");
            assert!(reports[0].contains(DUG) && !reports[0].contains(LOOKED), "{about}: {reports:?}");
        }
    }
    pool.close().await;
}

/// When a server is killed, counted from its answer to the message.
#[derive(Clone, Copy, Debug)]
enum Moment {
    Never,
    After(Duration),
    /// As soon as this query gives 1.
    When(&'static str),
    /// Before the run whose answer is corrected has a check.
    BeforeCheck,
    /// Before it ends, once it has been checked twice.
    BeforeEnd,
}

impl Server {
    /// With the checks on and an owner who has said this. Gives the thread and the run too.
    async fn told(model: &ModelServer, text: &str, refusing: &[&'static str]) -> (Self, Running, i64, i64) {
        model.follow(claimant);
        let server = Self::with(model, "").await;
        for trigger in refusing {
            server.change(trigger).await;
        }
        let running = server.start().await;
        let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].as_i64().unwrap();
        let sent = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": text}))).await;
        (server, running, thread, sent["run"].as_i64().unwrap())
    }

    /// Nobody else can write until the transaction is dropped.
    async fn held(&self) -> Transaction<'static, Sqlite> {
        database(&self.file(), false).await.begin_with("BEGIN IMMEDIATE").await.unwrap()
    }
}

/// The time that the story took without a kill, and where the kill has met it.
async fn told(story: Story, moment: Moment) -> (Duration, &'static str) {
    let model = ModelServer::start().await;
    let refusing: &[&str] = match moment {
        Moment::BeforeCheck => &[NO_CHECK, NO_END],
        Moment::BeforeEnd => &[NO_END],
        _ => &[],
    };
    let (server, mut first, ..) = Server::told(&model, story.asked(), refusing).await;
    let sent = Instant::now();
    match moment {
        Moment::Never => {
            server.until(story.over()).await;
            let took = sent.elapsed();
            assert_checked_once(&server, &model, story, "without a kill").await;
            return (took, "over");
        }
        Moment::After(time) => tokio::time::sleep_until((sent + time).into()).await,
        Moment::When(sql) => server.until(sql).await,
        Moment::BeforeCheck => {
            server.until(ANSWERED).await;
            // Until the check has been tried.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Moment::BeforeEnd => server.until(CHECKED_TWICE).await,
    }
    first.kill().unwrap();
    first.wait().unwrap();
    let pool = server.left_behind(true).await;
    let stage = stage(&pool, story).await;
    pool.close().await;
    if !refusing.is_empty() {
        server.change("DROP TRIGGER IF EXISTS no_check").await;
        server.change("DROP TRIGGER no_end").await;
    }

    let _second = server.start().await;
    server.until(story.over()).await;
    // Time for a second correction or report, if there were one.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_checked_once(&server, &model, story, &format!("{story:?}, {moment:?}, killed at: {stage}")).await;
    (Duration::ZERO, stage)
}

#[tokio::test]
async fn checks_survive_a_kill_at_any_moment() {
    const KILLS: u32 = 12;
    let mut moments: Vec<(Story, Moment)> = Vec::new();
    for story in [Story::Corrected, Story::Stubborn, Story::Worker] {
        let whole = told(story, Moment::Never).await.0;
        moments.extend((0..KILLS).map(|n| (story, Moment::After(whole * (2 * n + 1) / (2 * KILLS)))));
        // At the start of each stage, which is what chance meets least.
        moments.extend([FIRST_CHECK, CORRECTING, SECOND_CHECK].map(|sql| (story, Moment::When(sql))));
        moments.extend([(story, Moment::BeforeCheck), (story, Moment::BeforeEnd)]);
    }

    let kills = futures_util::stream::iter(moments);
    let found: Vec<(Story, &str)> = kills
        .map(|(story, moment)| async move { (story, told(story, moment).await.1) })
        .buffer_unordered(ABREAST)
        .collect()
        .await;

    let mut counts: BTreeMap<(Story, &str), usize> = BTreeMap::new();
    for state in found {
        *counts.entry(state).or_default() += 1;
    }
    for story in [Story::Corrected, Story::Stubborn, Story::Worker] {
        for stage in STAGES {
            assert!(counts.contains_key(&(story, stage)), "no kill has met {story:?} at {stage}: {counts:?}");
        }
    }
}

/// Answers two questions of the owner, and judges how that went and whether the memory helped.
fn looking_back(request: &Value) -> (Duration, Reply) {
    let asked = request["response_format"]["json_schema"]["schema"]["properties"].as_object();
    let Some(asked) = asked else { return (Duration::from_millis(20), Reply::Text("At ten.".into())) };
    let verdict = |question: &String| match question.as_str() {
        "relied_1" => "yes".into(),
        "misled_1" => "no".into(),
        "answered" => json!({"reason": "It says when.", "verdict": "yes"}),
        "follow_up" => json!({"reason": "The user meant another day.", "verdict": "corrects"}),
        _ => json!({"quote": "", "verdict": "no"}),
    };
    let verdicts = asked.keys().map(|question| (question.clone(), verdict(question))).collect();
    (Duration::from_millis(100), Reply::Text(Value::Object(verdicts).to_string()))
}

const ALL_ASKED: &str = "SELECT COUNT(*) = 5 FROM asked_runs WHERE done";

/// The time from the second message until all was asked, and how much of it was done at the kill.
async fn asked_afterwards(kill: Option<Duration>) -> (Duration, i64) {
    let model = ModelServer::start().await;
    model.follow(looking_back);
    let server = Server::with(&model, "").await;
    let mut first = server.start().await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].as_i64().unwrap();
    server.ask("memories", Some(json!({"content": "The user likes museums."}))).await;
    let messages = format!("threads/{thread}/messages");
    server.ask(&messages, Some(json!({"text": "When does it open?"}))).await;
    server.until("SELECT COUNT(*) FROM runs WHERE status = 'done'").await;
    server.ask(&messages, Some(json!({"text": "No, I mean on Monday."}))).await;
    let sent = Instant::now();
    let (mut done, mut second) = (5, None);
    if let Some(after) = kill {
        tokio::time::sleep_until((sent + after).into()).await;
        first.kill().unwrap();
        first.wait().unwrap();
        let pool = server.left_behind(true).await;
        done = numbers(&pool, "SELECT COUNT(*) FROM asked_runs WHERE done").await[0];
        for (saved, sql) in [
            (
                "decisions",
                "SELECT COUNT(*) - (SELECT COUNT(*) FROM decisions) FROM asked_runs WHERE done AND topic <> 'used'",
            ),
            (
                "effects",
                "SELECT COUNT(*) - (SELECT COUNT(*) FROM effects) FROM asked_runs WHERE done AND topic = 'used'",
            ),
        ] {
            assert_eq!(numbers(&pool, sql).await, [0], "{kill:?}: {saved} half done");
        }
        pool.close().await;
        second = Some(server.start().await);
    }
    server.until(ALL_ASKED).await;
    let took = sent.elapsed();
    // Time for one more, if there were one.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let about = format!("{kill:?}, killed after {done}");
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, &about).await;
    let asked = "SELECT topic || ' ' || run_id || ' ' || tries FROM asked_runs ORDER BY topic, run_id";
    // Nobody knows yet how good the judge is that has confirmed them, so no case is made of them.
    let mut expected = vec!["answered 1 1", "answered 2 1", "case 2 0", "follow_up 1 1", "used 1 1", "used 2 1"];
    // What the next message says is asked about first. If that message came before the first answer was judged, the run of
    // that answer was never confirmed.
    let was_confirmed =
        "SELECT MIN(CASE question WHEN 'answered' THEN id END) < MAX(CASE question WHEN 'follow_up' THEN id END)
                         FROM decisions WHERE about = 'run' AND item = 1";
    if numbers(&pool, was_confirmed).await == [1] {
        expected.insert(2, "case 1 0");
    }
    assert_eq!(texts(&pool, asked).await, expected, "{about}");
    let effects = "SELECT run_id || ' ' || item || ' ' || relied || ' ' || misled FROM effects ORDER BY run_id";
    assert_eq!(texts(&pool, effects).await, ["1 1 1 0", "2 1 1 0"], "{about}");
    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM decisions").await, [3], "{about}");
    let verdicts = "SELECT run_id || ' ' || source || ' ' || verdict FROM verdicts ORDER BY run_id, source";
    assert_eq!(texts(&pool, verdicts).await, ["1 follow_up not_met", "1 model met", "2 model met"], "{about}");
    pool.close().await;
    drop(second);
    (took, done)
}

#[tokio::test]
async fn what_is_asked_about_past_runs_survives_a_kill_at_any_moment() {
    const KILLS: u32 = 20;
    let whole = asked_afterwards(None).await.0;
    let kills = futures_util::stream::iter((0..KILLS).map(|n| whole * (2 * n + 1) / (2 * KILLS)));
    let kills = kills.map(|after| async move { asked_afterwards(Some(after)).await.1 });
    let found: BTreeSet<i64> = kills.buffer_unordered(ABREAST).collect().await;
    assert!(found.iter().any(|done| *done < 4), "no kill came long before the end: {found:?}");
    assert!(found.len() > 1, "all kills came at the same place: {found:?}");
}

/// The time from the word of the owner until there is a case, and whether it was there at the kill.
async fn made_a_case(kill: Option<Duration>) -> (Duration, bool) {
    let model = ModelServer::start().await;
    model.follow(|request| {
        if !request["response_format"].is_null() {
            let expect = json!({"depends_on_time": false, "expect": [{"answer_contains": {"any_of": ["ten"], "ignore_case": true}}]});
            return (Duration::from_millis(100), Reply::Text(expect.to_string()));
        }
        (Duration::from_millis(20), Reply::Text("At ten.".into()))
    });
    let server = Server::with(&model, "").await;
    let mut first = server.start().await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].as_i64().unwrap();
    server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "When does it open?"}))).await;
    server.until("SELECT COUNT(*) FROM runs WHERE status = 'done'").await;
    let sent = Instant::now();
    server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "/good"}))).await;
    let (mut was_there, mut second) = (true, None);
    if let Some(after) = kill {
        tokio::time::sleep_until((sent + after).into()).await;
        first.kill().unwrap();
        first.wait().unwrap();
        let pool = server.left_behind(true).await;
        let there = numbers(&pool, "SELECT COUNT(*) FROM cases").await;
        let done = numbers(&pool, "SELECT COUNT(*) FROM asked_runs WHERE topic = 'case' AND done").await;
        assert_eq!(there, done, "{kill:?}: half done");
        was_there = there == [1];
        pool.close().await;
        second = Some(server.start().await);
    }
    server.until("SELECT COUNT(*) FROM cases").await;
    let took = sent.elapsed();
    // Time for one more, if there were one.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, &format!("{kill:?}")).await;
    let cases = "SELECT run_id || ' ' || judged || ' ' || state || ' ' || (spec ->> '$.messages[0]') FROM cases";
    assert_eq!(texts(&pool, cases).await, ["1 0 active When does it open?"], "{kill:?}");
    let asked = "SELECT tries || ' ' || done FROM asked_runs WHERE topic = 'case'";
    assert_eq!(texts(&pool, asked).await, ["1 1"], "{kill:?}");
    pool.close().await;
    drop(second);
    (took, was_there)
}

#[tokio::test]
async fn a_case_is_made_once_whenever_the_server_is_killed() {
    const KILLS: u32 = 12;
    let whole = made_a_case(None).await.0;
    let kills = futures_util::stream::iter((0..KILLS).map(|n| whole * (2 * n + 1) / (2 * KILLS)));
    let kills = kills.map(|after| async move { made_a_case(Some(after)).await.1 });
    let found: Vec<bool> = kills.buffer_unordered(ABREAST).collect().await;
    assert!(found.contains(&false), "no kill came before the case: {found:?}");
}

/// When a server is killed that was asked to stop a run during its check.
#[derive(Clone, Copy, Debug)]
enum Stop {
    /// While the server waits for the database, which it needs to save the stop.
    Waiting,
    After(Duration),
    /// As soon as the stop is saved, which is before the check hears of it.
    Saved,
}

/// How long the stop took if it was saved before the kill.
async fn stopped(check: &'static str, kill: Stop) -> Option<Duration> {
    let model = ModelServer::start().await;
    let text = format!("{} {LEISURELY}", Story::Corrected.asked());
    let (server, mut first, _, run) = Server::told(&model, &text, &[]).await;
    server.until(check).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let stop = http.post(format!("http://{}/api/v1/runs/{run}/cancel", server.address)).bearer_auth(&server.token);
    let held = if let Stop::Waiting = kill { Some(server.held().await) } else { None };
    let asked_at = Instant::now();
    let stop = tokio::spawn(stop.send());
    match kill {
        // Long enough for the request in a build for tests too, and shorter than the check.
        Stop::Waiting => tokio::time::sleep(Duration::from_millis(1000)).await,
        Stop::After(delay) => tokio::time::sleep(delay).await,
        Stop::Saved => server.until(Story::Corrected.over()).await,
    }
    let took = asked_at.elapsed();
    first.kill().unwrap();
    first.wait().unwrap();
    let _ = stop.await;
    let pool = server.left_behind(true).await;
    let was_saved = numbers(&pool, Story::Corrected.over()).await == [1];
    pool.close().await;
    drop(held);
    // What the librarian asks about a run that is over is not part of it.
    let in_the_run = || model.requests().iter().filter(|asked| !asked.to_string().contains("## answered")).count();
    let asked = in_the_run();

    let _second = server.start().await;
    server.until(Story::Corrected.over()).await;
    // Time for a check or a correction, if there were one after the stop.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let about = format!("{kill:?}, saved: {was_saved}, during {check}");
    if !was_saved {
        assert_checked_once(&server, &model, Story::Corrected, &about).await;
        return None;
    }
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, &about).await;
    assert_eq!(in_the_run(), asked, "{about}");
    let expected: &[&str] = if check == FIRST_CHECK { &[CLAIM] } else { &[CLAIM, SET] };
    let answers = "SELECT content FROM messages WHERE role = 'assistant' AND tool_calls IS NULL ORDER BY id";
    assert_eq!(texts(&pool, answers).await, expected, "{about}");
    // The check that was stopped has left nothing.
    let checked = "SELECT COUNT(DISTINCT message_id) FROM checks";
    assert_eq!(numbers(&pool, checked).await, [expected.len() as i64 - 1], "{about}");
    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM steps WHERE corrected").await, [expected.len() as i64 - 1]);
    pool.close().await;
    Some(took)
}

#[tokio::test]
async fn a_stop_during_a_check_is_kept_or_forgotten_by_a_kill_but_never_half_done() {
    for check in [FIRST_CHECK, SECOND_CHECK] {
        let took = stopped(check, Stop::Saved).await.unwrap();
        assert_eq!(stopped(check, Stop::Waiting).await, None);
        // Around the moment at which it is saved.
        let kills = futures_util::stream::iter([80, 90, 95, 100, 105, 120]);
        let kills = kills.map(|percent| stopped(check, Stop::After(took * percent / 100)));
        kills.buffer_unordered(2).for_each(|_| async {}).await;
    }
}

#[tokio::test]
async fn a_rating_during_a_check_outlives_a_kill_unless_a_correction_follows() {
    let text = format!("{} {UNHURRIED}", Story::Corrected.asked());
    for (check, rated) in [(FIRST_CHECK, "unknown"), (SECOND_CHECK, "met")] {
        let model = ModelServer::start().await;
        let (server, mut first, thread, _) = Server::told(&model, &text, &[]).await;
        server.until(check).await;
        let said = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "/good"}))).await;
        first.kill().unwrap();
        first.wait().unwrap();
        let pool = server.left_behind(true).await;
        assert_eq!(texts(&pool, "SELECT verdict FROM runs").await, ["met"], "{check}: {said}");
        assert_eq!(numbers(&pool, check).await, [1], "the check was over before the rating: {check}");
        pool.close().await;

        let _second = server.start().await;
        server.until(Story::Corrected.over()).await;

        let pool = database(&server.file(), true).await;
        assert_at_rest(&pool, check).await;
        assert_eq!(texts(&pool, "SELECT verdict FROM runs").await, [rated], "{check}");
        assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM steps WHERE corrected").await, [1], "{check}");
        pool.close().await;
    }
}
