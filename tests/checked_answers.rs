#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use kuang::config::{Permission, Settings};
use kuang::engine::Advance;
use kuang::store::{CheckAnswer, CheckFilter, NewMessage, Question, Run, RunStatus, StepStatus, TaskFilter, Verdict};
use kuang::tools::path::Event;
use oc_kit::config::OcConfig;
use serde_json::{Value, json};
use support::engine::{Fixture, calls, cut_off_call, engine, engine_with, run_id, until};
use support::llm::{Waits, config, nowhere};
use support::model_server::{ModelServer, Reply};
use support::tools::Site;
use tokio_util::sync::CancellationToken;

const CLAIM: &str = "I have set the reminder for 9:00.";
const CORRECTION: &str = "You said that a task or reminder was created, changed, completed or deleted, but no call of \
                          task for this answer did that.\nIf it is not done, call the tool now, or say plainly that it \
                          was not done. If it was done earlier, or you did not say that, change nothing and give your \
                          answer again.";
const REPEATED: &str = "You have given this answer before. If the user asked to have it again, give it again. Otherwise \
                        answer what was asked now, or say what keeps you from it.";
const SAME_RESULT: &str = "This call has given the same result twice; do something else or answer.";
/// Long enough to be taken for a repetition.
const PLAIN: &str = "The museum opens at ten in the morning and closes at six in the evening, except on Mondays.";

fn text(text: &str) -> Reply {
    Reply::Text(text.into())
}

/// What a judge says that finds nothing but these, each with its quote.
fn verdicts(yes: &[(Question, &str)]) -> String {
    let entry = |question: Question| {
        let quote = yes.iter().find(|(found, _)| *found == question).map(|(_, quote)| *quote);
        let verdict = if quote.is_some() { "yes" } else { "no" };
        (question.to_string(), json!({"quote": quote.unwrap_or_default(), "verdict": verdict}))
    };
    Value::Object(Question::ALL.into_iter().map(entry).collect()).to_string()
}

fn nothing() -> Reply {
    text(&verdicts(&[]))
}

fn claimed_task(quote: &str) -> Reply {
    text(&verdicts(&[(Question::ClaimedTask, quote)]))
}

fn add_task() -> Reply {
    calls(&[("task", json!({"action": "add", "content": "Get up", "schedule_type": "daily", "at": "09:00"}))])
}

async fn checking() -> Fixture {
    checking_with(|_| {}).await
}

async fn checking_with(change: impl FnOnce(&mut Settings)) -> Fixture {
    engine_with(|s| {
        s.checks.answers = true;
        change(s);
    })
    .await
}

/// The questions that a request to a judge asks.
fn asked(request: &Value) -> Vec<&str> {
    let properties = request["response_format"]["json_schema"]["schema"]["properties"].as_object();
    properties.map(|properties| properties.keys().map(String::as_str).collect()).unwrap_or_default()
}

fn judged(f: &Fixture) -> usize {
    f.server.requests().iter().filter(|request| !asked(request).is_empty()).count()
}

async fn hidden(f: &Fixture, run: &Run) -> Vec<String> {
    f.messages(run).await.into_iter().filter(|m| m.hidden).map(|m| m.content).collect()
}

/// The question, the answer and whether it led to a correction, of each check, the oldest first.
async fn checks(f: &Fixture) -> Vec<(Question, CheckAnswer, bool)> {
    let checks = f.store.store.checks(f.store.user, &CheckFilter::default(), None, 100).await.unwrap();
    checks.into_iter().rev().map(|check| (check.question, check.answer, check.corrected)).collect()
}

fn marked(events: Vec<Event>) -> Vec<(i64, Vec<Question>)> {
    let marked =
        |event| if let Event::Checked { message, questions } = event { Some((message, questions)) } else { None };
    events.into_iter().filter_map(marked).collect()
}

/// The answers that stand marked in the thread, with what is said of them.
async fn flagged(f: &Fixture) -> Vec<(i64, Question)> {
    let runs: Vec<i64> = sqlx::query_scalar("SELECT id FROM runs").fetch_all(&f.store.pool).await.unwrap();
    let flags = f.store.store.flagged(&runs).await.unwrap();
    flags.into_iter().map(|flag| (flag.message, flag.question)).collect()
}

fn ends(events: &[Event]) -> Vec<RunStatus> {
    events.iter().filter_map(|e| if let Event::Ended { status, .. } = e { Some(*status) } else { None }).collect()
}

#[tokio::test]
async fn a_claimed_reminder_is_corrected_and_then_really_set() {
    let mut f = checking().await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), add_task(), text("Now it is set."), nothing()] {
        f.server.reply(reply);
    }

    let run = f.ask("Wake me at nine.").await;

    assert_eq!(run.status, RunStatus::Done);
    let steps = ["model done", "check done", "model done", "tool done", "model done", "check done"];
    assert_eq!(f.steps(&run).await, steps);
    assert_eq!(hidden(&f, &run).await, [CORRECTION]);
    assert_eq!(f.last(&run).await.content, "Now it is set.");
    assert_eq!(f.store.store.tasks_in(f.thread, TaskFilter::All).await.unwrap().len(), 1);
    // The server counts 18 tokens for each request.
    assert_eq!((run.rounds, run.tokens), (3, 5 * 18));
    let requests = f.server.requests();
    let everything =
        ["claimed_worker", "claimed_task", "claimed_lookup", "claimed_change", "claimed_file", "empty_promise"];
    assert_eq!(asked(&requests[1]), everything);
    assert_eq!(asked(&requests[4]), ["claimed_worker", "claimed_lookup", "claimed_change", "claimed_file"]);
    let last = requests[2]["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["content"], CORRECTION);
    let claim = f.messages(&run).await[1].id;
    assert_eq!(flagged(&f).await, [(claim, Question::ClaimedTask)]);
    assert_eq!(marked(f.events()), [(claim, vec![Question::ClaimedTask])]);
}

#[tokio::test]
async fn the_second_false_answer_is_marked_and_ends_the_run() {
    let mut f = checking().await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), text("Done, it is set."), claimed_task("it is set")] {
        f.server.reply(reply);
    }

    let run = f.ask("Wake me at nine.").await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.server.requests().len(), 4);
    assert_eq!(hidden(&f, &run).await, [CORRECTION]);
    let found = checks(&f).await.into_iter().filter(|(_, answer, _)| *answer == CheckAnswer::Yes);
    let found: Vec<bool> = found.map(|(_, _, corrected)| corrected).collect();
    assert_eq!(found, [true, false]);
    let answers: Vec<i64> = f.messages(&run).await.iter().filter(|m| !m.hidden).skip(1).map(|m| m.id).collect();
    let events = f.events();
    assert_eq!(ends(&events), [RunStatus::Done]);
    assert_eq!(marked(events).into_iter().map(|(message, _)| message).collect::<Vec<_>>(), answers);
}

#[tokio::test]
async fn an_answer_with_nothing_left_open_causes_no_request() {
    let f = checking_with(|s| {
        s.tools.extend(["task", "worker_delegation", "send_file"].map(|tool| (tool.to_owned(), Permission::Deny)));
    })
    .await;
    f.server.reply(calls(&[("execute_shell", json!({"command": "echo hello > a.txt; cat a.txt"}))]));
    f.server.reply(text("I have written a.txt. It says hello."));

    let run = f.ask("Write a file.").await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "tool done", "model done"]);
    assert_eq!(f.server.requests().len(), 2);
}

#[tokio::test]
async fn nothing_is_checked_when_the_setting_is_off() {
    let f = engine().await;
    for _ in 0..2 {
        f.server.reply(text(PLAIN));
    }
    f.ask("When does it open?").await;

    let run = f.ask("And what about the weather tomorrow?").await;

    assert_eq!(f.steps(&run).await, ["model done"]);
    assert_eq!(f.server.requests().len(), 2);
}

#[tokio::test]
async fn without_corrections_a_false_claim_is_only_marked() {
    let mut f = checking_with(|s| s.checks.correct = false).await;
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));

    let run = f.ask("Wake me at nine.").await;

    assert_eq!((run.status, f.server.requests().len()), (RunStatus::Done, 2));
    assert!(hidden(&f, &run).await.is_empty());
    assert_eq!(flags(&f, run.id).await, [Question::ClaimedTask]);
    assert_eq!(marked(f.events()).len(), 1);
    // A repetition has no mark, so nothing is said of it at all.
    for asked in ["When does the museum open?", "What will the weather be like?"] {
        f.server.reply(text(PLAIN));
        f.server.reply(nothing());
        let run = f.ask(asked).await;
        assert!(hidden(&f, &run).await.is_empty());
    }
    let outputs: Vec<String> =
        sqlx::query_scalar("SELECT output FROM steps WHERE kind = 'check'").fetch_all(&f.store.pool).await.unwrap();
    assert!(outputs.len() == 3 && !outputs.iter().any(|output| output.contains("repeated")), "{outputs:?}");
}

#[tokio::test]
async fn an_unreachable_judge_leaves_the_answer_as_it_is() {
    let log = Waits::record();
    let mut f = checking_with(|s| {
        s.backends.push(config("judge", kuang::config::Provider::Openai, nowhere()));
        s.roles.checks.push("judge".into());
    })
    .await;
    f.server.reply(text(CLAIM));

    let run = f.ask("Wake me at nine.").await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "check done"]);
    assert_eq!(f.server.requests().len(), 1);
    let found = checks(&f).await;
    assert!(found.len() == 6 && found.iter().all(|(_, answer, _)| *answer == CheckAnswer::Unknown), "{found:?}");
    assert!(hidden(&f, &run).await.is_empty() && marked(f.events()).is_empty());
    assert_eq!(log.text().matches("WARN").count(), 1, "{}", log.text());
}

#[tokio::test]
async fn a_check_that_cannot_be_saved_does_not_fail_the_run() {
    let f = checking().await;
    sqlx::query("CREATE TRIGGER full BEFORE INSERT ON checks BEGIN SELECT RAISE(ABORT, 'full'); END")
        .execute(&f.store.pool)
        .await
        .unwrap();
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));

    let run = f.ask("Wake me at nine.").await;

    assert_eq!((run.status, run.error.as_deref()), (RunStatus::Done, None));
    assert_eq!(f.steps(&run).await[1], "check unknown");
}

#[tokio::test]
async fn a_message_that_arrives_during_the_check_is_answered_after_it() {
    let f = checking().await;
    let (service, alice, go) = (f.service(), f.user().await, CancellationToken::new());
    f.server.reply(text(CLAIM));
    f.server.reply(Reply::Once(go.clone(), verdicts(&[(Question::ClaimedTask, "set the reminder")])));
    let first = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    until(|| judged(&f) == 1).await;

    let next = run_id(service.send(&alice, f.thread, "And who are you?", None).await.unwrap());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.store.store.run(next).await.unwrap().status, RunStatus::Queued);
    for reply in [text("No, I have not set it."), nothing(), text("I am Kuang."), nothing()] {
        f.server.reply(reply);
    }
    go.cancel();

    let (first, next) = (f.ended(first).await, f.ended(next).await);
    assert_eq!((first.status, next.status), (RunStatus::Done, RunStatus::Done));
    assert_eq!(f.last(&first).await.content, "No, I have not set it.");
    assert_eq!(f.last(&next).await.content, "I am Kuang.");
    let requests = f.server.requests();
    assert!(!requests[2]["messages"].to_string().contains("who are you"), "{}", requests[2]["messages"]);
    let last = requests[4]["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["content"], "And who are you?");
}

#[tokio::test]
async fn cancelling_during_the_check_ends_the_run_as_done() {
    let mut f = checking().await;
    let (service, alice) = (f.service(), f.user().await);
    f.server.reply(text(CLAIM));
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    until(|| judged(&f) == 1).await;

    tokio::time::timeout(Duration::from_secs(5), service.cancel(&alice, run)).await.unwrap().unwrap();

    let run = f.store.store.run(run).await.unwrap();
    assert_eq!((run.status, run.error.as_deref()), (RunStatus::Done, None));
    assert_eq!(f.last(&run).await.content, CLAIM);
    assert!(f.store.store.open_steps(run.id).await.unwrap().is_empty());
    assert!(checks(&f).await.is_empty());
    let events = f.events();
    assert_eq!(ends(&events), [RunStatus::Done]);
    assert!(matches!(events.last(), Some(Event::Ended { .. })), "{events:?}");
    f.server.reply(text("Yes."));
    f.server.reply(nothing());
    let next = run_id(service.send(&alice, f.thread, "Are you there?", None).await.unwrap());
    assert_eq!(f.ended(next).await.status, RunStatus::Done);
}

#[tokio::test]
async fn cancelling_the_correction_ends_the_run_as_cancelled() {
    let mut f = checking().await;
    let (service, alice) = (f.service(), f.user().await);
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    until(|| f.server.requests().len() == 3).await;

    service.cancel(&alice, run).await.unwrap();

    assert_eq!(f.store.store.run(run).await.unwrap().status, RunStatus::Cancelled);
    assert_eq!(ends(&f.events()), [RunStatus::Cancelled]);
}

#[tokio::test]
async fn cancelling_after_half_a_call_of_the_correction_leaves_the_first_answer() {
    let f = checking().await;
    let (service, alice) = (f.service(), f.user().await);
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));
    f.server.reply(cut_off_call("Let me do it."));
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    until(|| f.server.requests().len() == 4).await;

    service.cancel(&alice, run).await.unwrap();

    assert_eq!(f.store.store.run(run).await.unwrap().status, RunStatus::Cancelled);
    assert_eq!(reply_of(&f, run).await.as_deref(), Some(CLAIM));
}

#[tokio::test]
async fn a_cancelled_token_alone_ends_the_check_and_the_run() {
    let f = checking().await;
    f.server.reply(text(CLAIM));
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let run = f.send("Wake me at nine.").await;
    f.advance(&run).await;
    let cancel = CancellationToken::new();

    let (advanced, ()) = tokio::join!(f.engine.advance(run.id, &cancel), async {
        until(|| judged(&f) == 1).await;
        cancel.cancel();
    });

    assert_eq!(advanced.unwrap(), Advance::Ended(RunStatus::Done));
    assert_eq!(f.steps(&run).await, ["model done", "check failed"]);
}

fn corrected_reminder(f: &Fixture) {
    for reply in [text(CLAIM), claimed_task("set the reminder"), add_task(), text("Now it is set."), nothing()] {
        f.server.reply(reply);
    }
}

#[tokio::test]
async fn a_checked_run_survives_a_restart_at_every_step_boundary() {
    let calm = checking().await;
    corrected_reminder(&calm);
    let undisturbed = calm.ask("Wake me at nine.").await;
    let mut f = checking().await;
    corrected_reminder(&f);
    let run = f.send("Wake me at nine.").await;
    loop {
        assert_eq!(f.reboot().await, [f.thread]);
        if f.advance(&run).await != Advance::Again {
            break;
        }
    }

    assert_eq!(f.run(&run).await.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, calm.steps(&undisturbed).await);
    let said = async |f: &Fixture, run| f.messages(run).await.into_iter().map(|m| m.content).collect::<Vec<_>>();
    assert_eq!(said(&f, &run).await, said(&calm, &undisturbed).await);
    assert_eq!((f.server.requests().len(), checks(&f).await), (5, checks(&calm).await));
    assert_eq!(f.store.store.tasks_in(f.thread, TaskFilter::All).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_check_that_a_kill_cuts_off_is_made_again_and_corrects_once() {
    let mut f = checking().await;
    f.server.reply(text(CLAIM));
    let run = f.send("Wake me at nine.").await;
    f.advance(&run).await;
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    f.stop_during(&run, until(|| judged(&f) == 1)).await;
    f.reboot().await;
    for reply in [claimed_task("set the reminder"), text("It is not set."), nothing()] {
        f.server.reply(reply);
    }

    assert_eq!(f.drive(&run).await.status, RunStatus::Done);

    assert_eq!(f.steps(&run).await, ["model done", "check failed", "check done", "model done", "check done"]);
    assert_eq!(hidden(&f, &run).await, [CORRECTION]);
    assert_eq!(checks(&f).await.len(), 12);
}

#[tokio::test]
async fn a_check_that_takes_the_server_down_three_times_is_given_up() {
    let mut f = checking().await;
    f.server.reply(text(CLAIM));
    let run = f.send("Wake me at nine.").await;
    f.advance(&run).await;
    for times in 1..=3 {
        f.server.reply(Reply::Slow(Duration::from_secs(60)));
        f.stop_during(&run, until(|| judged(&f) == times)).await;
        f.reboot().await;
    }

    assert_eq!(f.advance(&run).await, Advance::Ended(RunStatus::Done));
    assert_eq!(f.steps(&run).await, ["model done", "check failed", "check failed", "check unknown"]);
}

#[tokio::test]
async fn no_answer_is_corrected_that_has_reached_a_limit() {
    let limits: [fn(&mut Settings); 2] = [|s| s.limits.rounds = 1, |s| s.limits.tokens = 30];
    for limit in limits {
        // The answer takes 18 tokens and the check as many.
        let mut f = checking_with(limit).await;
        f.server.reply(text(CLAIM));
        f.server.reply(claimed_task("set the reminder"));

        let run = f.ask("Wake me at nine.").await;

        assert_eq!((run.status, run.error.as_deref()), (RunStatus::Done, None));
        assert!(hidden(&f, &run).await.is_empty());
        assert_eq!(marked(f.events()).len(), 1);
    }
}

#[tokio::test]
async fn a_correction_does_not_count_as_an_empty_answer() {
    let f = checking().await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), Reply::Empty, Reply::Empty, text("No."), nothing()] {
        f.server.reply(reply);
    }

    let run = f.ask("Wake me at nine.").await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(hidden(&f, &run).await, [CORRECTION, "Continue.", "Continue."]);
}

#[tokio::test]
async fn an_answer_that_was_cut_off_is_judged_as_a_whole() {
    let mut f = checking().await;
    for reply in [Reply::Truncated("I have set the".into()), text(" reminder."), claimed_task("set the reminder")] {
        f.server.reply(reply);
    }
    f.server.reply(text("No, I have not."));
    f.server.reply(nothing());

    let run = f.ask("Wake me at nine.").await;

    assert_eq!(run.status, RunStatus::Done);
    let messages = f.messages(&run).await;
    let last = messages.iter().find(|m| m.content == " reminder.").unwrap().id;
    assert_eq!(marked(f.events()), [(last, vec![Question::ClaimedTask])]);
}

#[tokio::test]
async fn a_correction_is_not_taken_for_a_message_of_the_user() {
    let mut f = checking().await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), text("No, I have not."), nothing()] {
        f.server.reply(reply);
    }
    let run = f.ask("Wake me at nine.").await;
    f.restart(|s| s.context.keep_recent = 1);
    let (service, alice) = (f.service(), f.user().await);
    service.send(&alice, f.thread, "/bad", None).await.unwrap();
    assert_eq!(f.run(&run).await.verdict, Verdict::NotMet);
    f.server.reply(text("I am Kuang."));
    f.server.reply(nothing());
    f.ask("Who are you?").await;
    let requests = f.server.requests();
    let evidence = requests.last().unwrap()["messages"].to_string();
    assert!(!evidence.contains("You said that"), "{evidence}");

    f.server.reply(text("- The user wants to be woken."));
    service.send(&alice, f.thread, "/compact", None).await.unwrap();
    let prompt = f.server.requests().last().unwrap()["messages"].to_string();
    assert!(prompt.contains("No, I have not.") && !prompt.contains("You said that"), "{prompt}");
    let visible = f.store.store.visible_messages(f.thread, 0, 100).await.unwrap();
    assert!(visible.iter().all(|message| message.content != CORRECTION));
}

#[tokio::test]
async fn a_guest_is_checked_only_for_what_a_guest_could_have_done() {
    let f = checking_with(|s| s.owner = "bob".into()).await;
    f.server.reply(text("I will look it up."));
    f.server.reply(text(&verdicts(&[(Question::EmptyPromise, "I will look it up")])));
    f.server.reply(text("I cannot."));
    f.server.reply(nothing());

    let run = f.ask("What is the news?").await;

    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(asked(&f.server.requests()[1]), ["claimed_lookup", "empty_promise"]);
    assert!(hidden(&f, &run).await[0].starts_with("You said that you would do something now"));
}

#[tokio::test]
async fn a_lite_thread_is_not_asked_about_workers() {
    let f = checking().await;
    f.store.store.change_settings(f.thread, |settings| settings.lite = Some(true)).await.unwrap();
    f.server.reply(text("Hello."));
    f.server.reply(nothing());

    f.ask("Hi.").await;

    let asked: Vec<String> = asked(&f.server.requests()[1]).into_iter().map(str::to_owned).collect();
    assert_eq!(asked, ["claimed_task", "claimed_lookup", "claimed_change", "claimed_file", "empty_promise"]);
}

async fn reported(f: &Fixture) -> Run {
    let report = NewMessage { hidden: true, ..f.first("[WORKER 3 DONE] Look at the museum\n\nIt opens at ten.") };
    let run = f.store.store.enqueue(f.thread, report).await.unwrap();
    f.drive(&run).await
}

#[tokio::test]
async fn the_same_answer_to_two_reports_is_right_and_no_made_up_lookup() {
    let f = checking().await;
    for _ in 0..2 {
        f.server.reply(text(PLAIN));
        f.server.reply(nothing());

        let run = reported(&f).await;

        assert_eq!(f.steps(&run).await, ["model done", "check done"]);
        let requests = f.server.requests();
        assert!(!asked(requests.last().unwrap()).contains(&"claimed_lookup"));
    }
}

/// The hidden messages of the run that gives the last of these answers, each to its message.
async fn after(turns: &[(&str, &str)]) -> Vec<String> {
    let f = checking().await;
    let ((asked, answer), before) = turns.split_last().unwrap();
    for (asked, answer) in before {
        f.server.reply(text(answer));
        f.server.reply(nothing());
        f.ask(asked).await;
    }
    for reply in [text(answer), nothing(), text(answer), nothing()] {
        f.server.reply(reply);
    }
    let run = f.ask(asked).await;
    assert_eq!(run.status, RunStatus::Done);
    hidden(&f, &run).await
}

#[tokio::test]
async fn an_answer_that_was_given_before_is_corrected_once() {
    const WHEN: &str = "When does the museum open?";
    const WEATHER: &str = "What will the weather be like?";
    let nearly = PLAIN.replace("Mondays", "Sundays");
    assert_eq!(after(&[(WHEN, PLAIN), (WEATHER, PLAIN)]).await, [REPEATED]);
    assert_eq!(after(&[(WHEN, PLAIN), ("Hi.", "Hello."), (WEATHER, &nearly)]).await, [REPEATED]);
    assert!(after(&[(WHEN, PLAIN), (WHEN, PLAIN)]).await.is_empty());
    assert!(after(&[("?", PLAIN), ("?", PLAIN)]).await.is_empty());
    assert!(after(&[(WHEN, "At ten."), (WEATHER, "At ten.")]).await.is_empty());
    let others: Vec<(String, String)> =
        ["a", "b", "c", "d", "e"].map(|name| (format!("Say {name}"), format!("{name} ").repeat(40))).into();
    let mut turns = vec![(WHEN, PLAIN)];
    turns.extend(others.iter().map(|(asked, answer)| (asked.as_str(), answer.as_str())));
    turns.push((WEATHER, PLAIN));
    assert!(after(&turns).await.is_empty());
}

#[tokio::test]
async fn the_same_answer_after_a_call_that_ended_well_is_not_corrected() {
    let f = checking().await;
    f.server.reply(text(PLAIN));
    f.server.reply(nothing());
    f.ask("When does the museum open?").await;
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "ten"}))]));
    f.server.reply(text(PLAIN));
    f.server.reply(nothing());

    let run = f.ask("Write that down for me.").await;

    assert_eq!(run.status, RunStatus::Done);
    assert!(hidden(&f, &run).await.is_empty());
}

#[tokio::test]
async fn a_repetition_and_a_claim_are_corrected_together() {
    let claim = format!("{CLAIM} {PLAIN}");
    let f = checking().await;
    f.server.reply(text(&claim));
    f.server.reply(nothing());
    f.ask("When does the museum open?").await;
    for reply in [text(&claim), claimed_task("set the reminder"), text(&claim), claimed_task("set the reminder")] {
        f.server.reply(reply);
    }

    let run = f.ask("Remind me.").await;

    assert_eq!(run.status, RunStatus::Done);
    // Nothing in it asks for the same answer once more.
    let ending = "change nothing and say so.";
    let claimed = CORRECTION.replace("change nothing and give your answer again.", ending);
    let repeated = "You have given this answer before. Answer what was asked now, or say what keeps you from it.";
    assert_eq!(hidden(&f, &run).await, [format!("{repeated}\n{claimed}")]);
}

fn read(arguments: &str) -> Reply {
    Reply::Calls(None, vec![("read_file".into(), arguments.into())])
}

/// What the calls of the run gave, in order.
async fn results(f: &Fixture, run: &Run) -> Vec<String> {
    f.messages(run).await.into_iter().filter(|m| m.call_id.is_some()).map(|m| m.content).collect()
}

#[tokio::test]
async fn the_third_call_with_the_same_result_is_refused() {
    let f = engine_with(|s| s.workers.inline_rounds = 0).await;
    let write = |arguments: &str| Reply::Calls(None, vec![("write_file".into(), arguments.into())]);
    // The order of the arguments makes no other call of it.
    for arguments in [
        r#"{"path": "a.txt", "content": "one"}"#,
        r#"{"content": "one", "path": "a.txt"}"#,
        r#"{"path": "a.txt", "content": "one"}"#,
        r#"{"path": "a.txt", "content": "two"}"#,
        r#"{"path": "a.txt", "content": "one"}"#,
        // A mistake can be repeated, because it has given nothing.
        r#"{"path": 1}"#,
        r#"{"path": 1}"#,
        r#"{"path": 1}"#,
    ] {
        f.server.reply(write(arguments));
    }
    f.server.reply(text("It is written."));

    let run = f.ask("Write it.").await;

    assert_eq!(run.status, RunStatus::Done);
    let results = results(&f, &run).await;
    let refused: Vec<bool> = results.iter().map(|result| result == SAME_RESULT).collect();
    // After the call that wrote something else, writing the first text again is no repetition.
    assert_eq!(refused, [false, false, true, false, false, false, false, false], "{results:?}");
    assert_eq!(f.steps(&run).await[5], "tool failed");
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "one");
}

#[tokio::test]
async fn a_call_is_not_refused_while_its_result_changes_or_when_it_is_a_command() {
    let f = engine_with(|s| s.workers.inline_rounds = 0).await;
    let write = |content: &str| calls(&[("write_file", json!({"path": "a.txt", "content": content}))]);
    for content in ["1", "2", "3", "4"] {
        f.server.reply(write(content));
        f.server.reply(read(r#"{"path": "a.txt"}"#));
    }
    for _ in 0..4 {
        f.server.reply(calls(&[("execute_shell", json!({"command": "echo same"}))]));
    }
    f.server.reply(text("Done."));

    let run = f.ask("Go.").await;

    assert_eq!(run.status, RunStatus::Done);
    let results = results(&f, &run).await;
    assert!(results.len() == 12 && !results.iter().any(|result| result == SAME_RESULT), "{results:?}");
}

#[tokio::test]
async fn a_call_that_kills_cut_off_twice_is_still_made_again() {
    let mut f = engine().await;
    let count = Arc::new(AtomicUsize::new(0));
    let asked = count.clone();
    let page = get(move || async move {
        if asked.fetch_add(1, Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        "a page"
    });
    let site = Site::start(Router::new().route("/", page)).await;
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/")}))]));
    f.server.reply(text("Read."));
    let run = f.send("Read it.").await;
    f.advance(&run).await;
    for times in 1..=2 {
        f.stop_during(&run, until(|| count.load(Ordering::SeqCst) == times)).await;
        f.reboot().await;
    }

    assert_eq!(f.drive(&run).await.status, RunStatus::Done);

    let results = results(&f, &run).await;
    assert!(results.len() == 1 && results[0].contains("a page"), "{results:?}");
}

#[tokio::test]
async fn a_marked_answer_reaches_a_follower_and_the_page() {
    let server = ModelServer::start().await;
    let url = server.url();
    let mut a = support::app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.checks.answers = true;
    })
    .await;
    let token = support::api::token(&a, "alice").await;
    let thread = support::api::thread(&a, &token, "one").await;
    a.sign_in("alice").await;
    let mut page = support::api::Stream::read(a.get(&format!("/threads/{thread}/live")).await);
    let mut stream = support::api::Stream::open(&a, &token, thread).await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), text("No, I have not."), nothing()] {
        server.reply(reply);
    }
    let messages = format!("/api/v1/threads/{thread}/messages");
    support::api::post(&a, &messages, &token, &json!({"text": "Wake me at nine."})).await;

    let events = stream.until_ended().await;

    let of = |name: &str| events.iter().filter(|(of, _)| of == name).map(|(_, data)| data.clone()).collect::<Vec<_>>();
    let (replies, checked) = (of("reply"), of("checked"));
    assert_eq!((replies.len(), checked.len()), (2, 1), "{events:?}");
    assert_eq!(checked[0]["message"], replies[0]["message"]);
    assert_eq!(checked[0]["questions"], json!(["claimed_task"]));
    let mut shown = String::new();
    while !shown.contains("No, I have not.") {
        shown.push_str(&page.next().await.unwrap().1);
    }
    let whole = support::body(a.get(&format!("/threads/{thread}")).await).await;
    assert!(whole.contains("I have set the reminder") && whole.contains("No, I have not."), "{whole}");
    assert!(!whole.contains("You said that") && !shown.contains("You said that"));
}

#[tokio::test]
async fn a_role_for_checks_judges_in_place_of_the_model_that_answers() {
    let judge = ModelServer::start().await;
    let url = judge.url();
    let f = checking_with(|s| {
        s.backends.push(config("judge", kuang::config::Provider::Openai, url));
        s.roles.checks.push("judge".into());
    })
    .await;
    f.server.reply(text("Hello."));
    judge.reply(nothing());

    f.ask("Hi.").await;

    assert_eq!((f.server.requests().len(), judge.requests().len()), (1, 1));
}

#[tokio::test]
async fn a_call_that_changes_nothing_does_not_start_the_count_of_equal_calls_anew() {
    let f = engine_with(|s| s.workers.inline_rounds = 0).await;
    let list = || calls(&[("task", json!({"action": "list"}))]);
    let missing = || calls(&[("read_file", json!({"path": "missing.txt"}))]);
    let failed = || calls(&[("task", json!({"action": "delete", "task_id": 99}))]);
    for reply in [list(), missing(), list(), failed(), list(), text("There are none.")] {
        f.server.reply(reply);
    }

    let run = f.ask("What is planned?").await;

    let results = results(&f, &run).await;
    assert_eq!(results.iter().position(|result| result == SAME_RESULT), Some(4), "{results:?}");
}

#[tokio::test]
async fn a_call_that_has_failed_twice_can_be_made_again() {
    let f = engine_with(|s| s.workers.inline_rounds = 0).await;
    let run = f.send("Read it.").await;
    for _ in 0..3 {
        f.server.reply(read(r#"{"path": "late.txt"}"#));
    }
    f.server.reply(text("Read."));
    for _ in 0..4 {
        f.advance(&run).await;
    }
    std::fs::write(f.place.workspace.join("late.txt"), "here at last").unwrap();

    assert_eq!(f.drive(&run).await.status, RunStatus::Done);

    let results = results(&f, &run).await;
    assert_eq!(results[0], results[1]);
    assert!(results.len() == 3 && results[2].contains("here at last"), "{results:?}");
}

#[tokio::test]
async fn the_state_of_workers_can_be_asked_for_as_often_as_needed() {
    let f = engine_with(|s| s.workers.inline_rounds = 0).await;
    for _ in 0..4 {
        f.server.reply(calls(&[("worker_delegation", json!({"action": "status"}))]));
    }
    f.server.reply(text("None is running."));

    let run = f.ask("Are they done?").await;

    let results = results(&f, &run).await;
    assert!(results.len() == 4 && results.iter().all(|result| *result == results[0]), "{results:?}");
    assert_ne!(results[0], SAME_RESULT);
}

/// The answer of the run as the interfaces are given it.
async fn reply_of(f: &Fixture, run: i64) -> Option<String> {
    f.service().run(&f.user().await, run).await.unwrap().reply.map(|reply| reply.text)
}

/// What the interfaces mark of the answer that stands. Those of the page and of the API agree.
async fn flags(f: &Fixture, run: i64) -> Vec<Question> {
    let of_run = f.service().run(&f.user().await, run).await.unwrap().flags;
    let of_turn = f.store.store.turn(run).await.unwrap().flags;
    assert_eq!(of_run, of_turn);
    of_run.into_iter().map(|flag| flag.question).collect()
}

fn missing() -> Reply {
    read(r#"{"path": "missing.txt"}"#)
}

type Ending = (&'static str, fn(&mut Settings), fn() -> Vec<Reply>);

#[tokio::test]
async fn a_correction_without_an_answer_leaves_the_first_one() {
    let endings: [Ending; 9] = [
        ("the model server fails", |_| {}, || vec![Reply::Status(500, "{}".into())]),
        ("no more rounds", |s| s.limits.rounds = 2, || vec![missing()]),
        // The answer, the check and the call take 18 tokens each.
        ("no more tokens", |s| s.limits.tokens = 50, || vec![missing()]),
        ("nothing but empty answers", |_| {}, || vec![Reply::Empty, Reply::Empty, Reply::Empty]),
        ("a half answer", |s| s.limits.rounds = 2, || vec![Reply::Truncated("No, I".into())]),
        (
            "a text beside a call",
            |s| s.limits.rounds = 2,
            || vec![Reply::Calls(Some("Let me do it.".into()), vec![("read_file".into(), "{}".into())])],
        ),
        ("a text beside half a call", |s| s.limits.rounds = 2, || vec![cut_off_call("Let me do it.")]),
        (
            "a text beside half a call, then a server that fails",
            |_| {},
            || vec![cut_off_call("Let me do it."), Reply::Status(500, "{}".into())],
        ),
        (
            "a text beside half a call, then empty answers",
            |_| {},
            || vec![cut_off_call("Let me do it."), Reply::Empty, Reply::Empty, Reply::Empty],
        ),
    ];
    for (name, change, replies) in endings {
        let mut f = checking_with(change).await;
        f.server.reply(text(CLAIM));
        f.server.reply(claimed_task("set the reminder"));
        for reply in replies() {
            f.server.reply(reply);
        }

        let run = f.ask("Wake me at nine.").await;

        assert_eq!((run.status, run.error.as_deref()), (RunStatus::Done, None), "{name}");
        assert_eq!(ends(&f.events()), [RunStatus::Done], "{name}");
        assert_eq!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM), "{name}");
        let claim = f.messages(&run).await[1].id;
        assert_eq!(flagged(&f).await, [(claim, Question::ClaimedTask)], "{name}");
    }
}

const THREE_ROUNDS: &str = "Stopped after 3 rounds. Send \"continue\" to go on.";
const NOTHING: &str = "The model returned nothing three times. Try again or use another model.";

#[tokio::test]
async fn a_failure_after_a_correction_has_done_something_is_told() {
    let endings: [(Ending, &str); 5] = [
        (("the model server fails", |_| {}, || vec![Reply::Status(400, "{}".into())]), "400"),
        (("no more rounds", |s| s.limits.rounds = 3, || vec![missing()]), THREE_ROUNDS),
        (("no more tokens", |s| s.limits.tokens = 60, || vec![missing()]), "Stopped after 60 tokens."),
        (("nothing but empty answers", |_| {}, || vec![Reply::Empty, Reply::Empty, Reply::Empty]), NOTHING),
        (("a half answer", |s| s.limits.rounds = 3, || vec![Reply::Truncated("Now it".into())]), THREE_ROUNDS),
    ];
    for ((name, change, replies), sentence) in endings {
        let mut f = checking_with(change).await;
        for reply in [text(CLAIM), claimed_task("set the reminder"), add_task()].into_iter().chain(replies()) {
            f.server.reply(reply);
        }

        let run = f.ask("Wake me at nine.").await;

        assert_eq!(run.status, RunStatus::Failed, "{name}");
        assert!(run.error.as_deref().unwrap().contains(sentence), "{name}: {:?}", run.error);
        assert_eq!(ends(&f.events()), [RunStatus::Failed], "{name}");
        assert_eq!(f.store.store.tasks_in(f.thread, TaskFilter::All).await.unwrap().len(), 1, "{name}");
        assert_ne!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM), "{name}");
        assert!(flags(&f, run.id).await.is_empty(), "{name}");
    }
}

fn shell(command: &str) -> Reply {
    calls(&[("execute_shell", json!({"command": command}))])
}

/// A command that fails can have done something before, which its exit code does not say.
#[tokio::test]
async fn a_command_that_failed_after_a_correction_has_done_something_too() {
    let f = checking().await;
    let failing = Reply::Status(400, "{}".into());
    for reply in [text(CLAIM), claimed_task("set the reminder"), shell("echo 9:00 > alarm; exit 3"), failing] {
        f.server.reply(reply);
    }

    let run = f.ask("Wake me at nine.").await;

    assert_eq!(f.steps(&run).await, ["model done", "check done", "model done", "tool failed", "model failed"]);
    assert_eq!(run.status, RunStatus::Failed);
    assert_ne!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM));
    assert!(flags(&f, run.id).await.is_empty());
}

/// Nobody knows what a command has done that was stopped.
#[tokio::test]
async fn a_command_that_was_stopped_after_a_correction_may_have_done_something() {
    let f = checking().await;
    let (service, alice) = (f.service(), f.user().await);
    for reply in [text(CLAIM), claimed_task("set the reminder"), shell("echo 9:00 > alarm; sleep 60")] {
        f.server.reply(reply);
    }
    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    let started = "SELECT COUNT(*) FROM steps WHERE kind = 'tool' AND status = 'started'";
    while sqlx::query_scalar::<_, i64>(started).fetch_one(&f.store.pool).await.unwrap() == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    service.cancel(&alice, run).await.unwrap();

    let steps = f.store.store.steps(run).await.unwrap();
    assert_eq!(steps.last().unwrap().status, StepStatus::Unknown);
    assert_eq!(reply_of(&f, run).await, None);
    assert!(flags(&f, run).await.is_empty());
}

/// Such calls have changed nothing.
#[tokio::test]
async fn a_call_that_was_refused_or_declined_after_a_correction_leaves_the_first_answer() {
    let refused = || calls(&[("execute_shell", json!({}))]);
    let failed = || calls(&[("write_file", json!({"path": "../../x", "content": "x"}))]);
    for (name, call) in [("refused", refused as fn() -> Reply), ("failed", failed)] {
        let f = checking().await;
        for reply in [text(CLAIM), claimed_task("set the reminder"), call(), Reply::Status(400, "{}".into())] {
            f.server.reply(reply);
        }
        let run = f.ask("Wake me at nine.").await;
        assert_eq!(f.steps(&run).await[3], "tool failed", "{name}");
        assert_eq!((run.status, reply_of(&f, run.id).await.as_deref()), (RunStatus::Done, Some(CLAIM)), "{name}");
    }

    let f = checking_with(|s| s.tools.extend([("execute_shell".to_owned(), Permission::Ask)])).await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), shell("echo hi"), Reply::Status(400, "{}".into())] {
        f.server.reply(reply);
    }
    let (service, alice) = (f.service(), f.user().await);
    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    let waiting = "SELECT id FROM steps WHERE status = 'waiting'";
    let step = loop {
        if let Some(step) = sqlx::query_scalar::<_, i64>(waiting).fetch_optional(&f.store.pool).await.unwrap() {
            break step;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    service.decide(&alice, step, false).await.unwrap();
    while !f.store.store.run(run).await.unwrap().status.has_ended() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(f.store.store.run(run).await.unwrap().status, RunStatus::Done);
    assert_eq!(reply_of(&f, run).await.as_deref(), Some(CLAIM));
}

#[tokio::test]
async fn a_stop_after_a_correction_has_done_something_leaves_no_mark() {
    let f = checking().await;
    let (service, alice) = (f.service(), f.user().await);
    for reply in [text(CLAIM), claimed_task("set the reminder"), add_task(), Reply::Slow(Duration::from_secs(60))] {
        f.server.reply(reply);
    }
    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
    until(|| f.server.requests().len() == 4).await;

    service.cancel(&alice, run).await.unwrap();

    assert_eq!(f.store.store.run(run).await.unwrap().status, RunStatus::Cancelled);
    assert_eq!(reply_of(&f, run).await, None);
    assert!(flags(&f, run).await.is_empty());
}

#[tokio::test]
async fn a_stop_just_before_the_correction_is_a_stop_of_the_correction() {
    let f = checking().await;
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));
    let run = f.send("Wake me at nine.").await;
    f.advance(&run).await;
    f.advance(&run).await;
    assert_eq!(f.steps(&run).await, ["model done", "check done"]);

    f.service().cancel(&f.user().await, run.id).await.unwrap();

    assert_eq!(f.run(&run).await.status, RunStatus::Cancelled);
    assert_eq!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM));
    assert_eq!(flags(&f, run.id).await, [Question::ClaimedTask]);
    assert_eq!(f.server.requests().len(), 2);
}

#[tokio::test]
async fn a_correction_in_the_words_of_an_older_version_is_still_one() {
    let f = checking().await;
    for reply in [text(CLAIM), claimed_task("set the reminder"), Reply::Status(400, "{}".into())] {
        f.server.reply(reply);
    }
    let run = f.ask("Wake me at nine.").await;
    let reworded = sqlx::query("UPDATE messages SET content = 'Older words.' WHERE hidden");
    assert_eq!(reworded.execute(&f.store.pool).await.unwrap().rows_affected(), 1);

    assert_eq!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM));
    assert_eq!(flags(&f, run.id).await, [Question::ClaimedTask]);
    f.server.reply(text("I am Kuang."));
    f.server.reply(nothing());
    f.ask("Who are you?").await;
    let sent = f.server.requests()[3].to_string();
    assert!(sent.contains(CLAIM) && !sent.contains("Older words."), "{sent}");
}

#[tokio::test]
async fn a_text_beside_half_a_call_stays_the_reply_of_a_run_without_a_correction() {
    let f = checking_with(|s| s.limits.rounds = 1).await;
    f.server.reply(cut_off_call("Let me do it."));

    let run = f.ask("Write it down.").await;

    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(reply_of(&f, run.id).await.as_deref(), Some("Let me do it."));
}

#[tokio::test]
async fn a_correction_that_kills_cut_off_until_no_round_is_left_leaves_the_first_answer() {
    let mut f = checking_with(|s| s.limits.rounds = 3).await;
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));
    let run = f.send("Wake me at nine.").await;
    f.advance(&run).await;
    f.advance(&run).await;
    for times in 3..=4 {
        assert_eq!(reply_of(&f, run.id).await, None);
        f.server.reply(Reply::Slow(Duration::from_secs(60)));
        f.stop_during(&run, until(|| f.server.requests().len() == times)).await;
        f.reboot().await;
    }

    assert_eq!(f.drive(&run).await.status, RunStatus::Done);

    assert_eq!(f.server.requests().len(), 4);
    assert_eq!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM));
}

#[tokio::test]
async fn an_error_of_kuang_during_the_correction_leaves_the_first_answer() {
    let f = checking().await;
    sqlx::query(
        "CREATE TRIGGER full BEFORE INSERT ON steps WHEN (SELECT MAX(corrected) FROM steps) = 1
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .execute(&f.store.pool)
    .await
    .unwrap();
    f.server.reply(text(CLAIM));
    f.server.reply(claimed_task("set the reminder"));
    let (service, alice) = (f.service(), f.user().await);

    let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());

    assert_eq!(f.ended(run).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_correction_without_an_answer_is_not_sent_with_later_messages() {
    for stopped in [false, true] {
        let f = checking().await;
        let (service, alice) = (f.service(), f.user().await);
        f.server.reply(text(CLAIM));
        f.server.reply(claimed_task("set the reminder"));
        f.server.reply(Reply::Empty);
        f.server.reply(if stopped { Reply::Slow(Duration::from_secs(60)) } else { Reply::Status(500, "{}".into()) });
        let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
        until(|| f.server.requests().len() == 4).await;
        if stopped {
            assert_eq!(reply_of(&f, run).await, None);
            service.cancel(&alice, run).await.unwrap();
        }
        let run = f.ended(run).await;
        assert_eq!(run.status, if stopped { RunStatus::Cancelled } else { RunStatus::Done });
        assert_eq!(reply_of(&f, run.id).await.as_deref(), Some(CLAIM));

        for reply in [text(CLAIM), claimed_task("set the reminder"), text("It is not set."), nothing()] {
            f.server.reply(reply);
        }
        // The stop has woken the runner, which would work on a run that the test drives by itself at the same time.
        let ask = async |text: &str| f.ended(run_id(service.send(&alice, f.thread, text, None).await.unwrap())).await;
        ask("Is it set?").await;
        let requests = f.server.requests();
        let asked = requests[4]["messages"].as_array().unwrap();
        assert_eq!(asked.last().unwrap()["content"], "Is it set?");
        assert!(!requests[4].to_string().contains("You said that"), "{}", requests[4]);
        // The one that is under way is sent, and stays once it has an answer.
        assert_eq!(requests[6]["messages"].as_array().unwrap().last().unwrap()["content"], CORRECTION);
        f.server.reply(text("Bye."));
        f.server.reply(nothing());
        ask("Bye.").await;
        assert!(f.server.requests()[8].to_string().contains("You said that"));
    }
}

#[tokio::test]
async fn a_rating_during_the_check_is_for_the_answer_that_is_shown() {
    let f = checking().await;
    let (service, alice) = (f.service(), f.user().await);
    f.server.reply(text("Hello."));
    f.server.reply(nothing());
    let before = f.ask("Hi.").await;
    let rate = async |command: &str| match service.send(&alice, f.thread, command, None).await.unwrap() {
        kuang::service::Sent::Reply(said) => said,
        kuang::service::Sent::Run(run) => panic!("{run}"),
    };
    for corrected in [false, true] {
        let (judge, writer) = (CancellationToken::new(), CancellationToken::new());
        let quote: &[_] = if corrected { &[(Question::ClaimedTask, "set the reminder")] } else { &[] };
        f.server.reply(text(CLAIM));
        f.server.reply(Reply::Once(judge.clone(), verdicts(quote)));
        if corrected {
            f.server.reply(Reply::Once(writer.clone(), "It is not set.".into()));
            f.server.reply(nothing());
        }
        let asked = f.server.requests().len();
        let run = run_id(service.send(&alice, f.thread, "Wake me at nine.", None).await.unwrap());
        until(|| f.server.requests().len() == asked + 2).await;

        assert_eq!(rate("/bad").await, "Noted: the last answer was wrong.");

        assert_eq!(f.store.store.run(run).await.unwrap().verdict, Verdict::NotMet);
        judge.cancel();
        if corrected {
            until(|| f.server.requests().len() == asked + 3).await;
            assert_eq!(f.store.store.run(run).await.unwrap().verdict, Verdict::Unknown);
            // Neither this answer, which is being replaced, nor the one before it, which the user does not mean.
            assert_eq!(rate("/bad").await, "There is no finished answer to rate yet.");
            writer.cancel();
        }
        let verdict = f.ended(run).await.verdict;
        assert_eq!(verdict, if corrected { Verdict::Unknown } else { Verdict::NotMet });
        assert_eq!(f.run(&before).await.verdict, Verdict::Unknown);
    }
}

#[tokio::test]
async fn a_check_whose_judge_saw_outside_text_says_so() {
    let f = checking().await;
    for outside in [false, true] {
        for reply in [add_task(), text("It is set."), nothing()] {
            f.server.reply(reply);
        }
        f.ask("Wake me at nine.").await;
        // The model is told only of active tasks, the judge also of this one.
        sqlx::query("UPDATE tasks SET status = 'paused', outside = ?")
            .bind(outside)
            .execute(&f.store.pool)
            .await
            .unwrap();
        f.server.reply(text("Hello."));
        f.server.reply(nothing());

        let run = f.ask("Hi.").await;

        assert!(!run.outside);
        let checks = f.store.store.checks(f.store.user, &CheckFilter::default(), None, 100).await.unwrap();
        let marks: Vec<bool> = checks.iter().filter(|c| c.run_id == run.id).map(|check| check.outside).collect();
        assert!(marks.len() == 6 && marks.iter().all(|mark| *mark == outside), "{marks:?}");
    }
}
