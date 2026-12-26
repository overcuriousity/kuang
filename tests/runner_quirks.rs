#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::config::Permission;
use kuang::engine::Runner;
use kuang::store::{RunStatus, StepStatus};
use kuang::tools::path::Event;
use serde_json::json;
use support::engine::{Fixture, calls, engine, engine_with, failed, run_id, until};
use support::model_server::Reply;
use support::sandbox::{running, unique_sleep, until_running};

/// How often each run was said to have ended, and whether that was the last that was said of it.
fn endings(f: &mut Fixture, runs: &[i64]) -> Vec<(usize, bool)> {
    let events = f.envelopes();
    let ended = |event: &Event| matches!(event, Event::Ended { .. });
    let of_run = |run: i64| events.iter().filter(move |e| e.run == run).map(|e| &e.event).collect::<Vec<_>>();
    runs.iter()
        .map(|run| {
            let events = of_run(*run);
            (events.iter().filter(|e| ended(e)).count(), events.last().is_some_and(|e| ended(e)))
        })
        .collect()
}

async fn refuse(f: &Fixture, name: &str, trigger: &str) {
    let sql = format!("CREATE TRIGGER {name} BEFORE {trigger} BEGIN SELECT RAISE(ABORT, 'full'); END");
    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&f.store.pool).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_wakes_at_once_start_one_task() {
    let f = engine().await;
    let runner = Runner::start(f.engine.clone(), Vec::new());
    let mut runs = Vec::new();
    for number in 0..5 {
        f.server.reply(Reply::Text(format!("Answer {number}.")));
        runs.push(f.send(&format!("Question {number}")).await);
    }
    let wakes: Vec<_> = (0..64)
        .map(|_| {
            let (runner, thread) = (runner.clone(), f.thread);
            tokio::spawn(async move { runner.wake(thread) })
        })
        .collect();
    for wake in wakes {
        wake.await.unwrap();
    }

    for (number, run) in runs.iter().enumerate() {
        assert_eq!(f.ended(run.id).await.status, RunStatus::Done);
        assert_eq!(f.last(run).await.content, format!("Answer {number}."));
        assert_eq!(f.steps(run).await, ["model done"]);
    }
    assert_eq!(f.server.requests().len(), 5);
}

#[tokio::test]
async fn a_message_that_arrives_while_the_task_ends_is_not_left_behind() {
    let f = engine_with(|s| s.limits.rounds = 0).await;
    let runner = Runner::start(f.engine.clone(), Vec::new());
    for turns in 0..12 {
        // Finds nothing to do. It gets as far as this many turns take it, one of which is where it has looked already.
        runner.wake(f.thread);
        for _ in 0..turns {
            tokio::task::yield_now().await;
            std::thread::sleep(Duration::from_millis(3));
        }
        let run = std::thread::scope(|scope| {
            let elsewhere = || tokio::runtime::Runtime::new().unwrap().block_on(f.send("Still there?")).id;
            scope.spawn(elsewhere).join().unwrap()
        });
        runner.wake(f.thread);
        assert_eq!(f.ended(run).await.status, RunStatus::Failed, "after {turns} turns");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn every_ended_run_is_said_to_have_ended_once() {
    let mut f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (service, mario) = (f.service(), f.user().await);
    f.server.reply(Reply::Text("Done.".into()));
    let done = run_id(service.send(&mario, f.thread, "one", None).await.unwrap());
    f.ended(done).await;
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    let waiting = run_id(service.send(&mario, f.thread, "two", None).await.unwrap());
    f.waiting_step(waiting).await;
    let queued = run_id(service.send(&mario, f.thread, "three", None).await.unwrap());
    let slow = run_id(service.send(&mario, f.thread, "four", None).await.unwrap());

    service.cancel(&mario, queued).await.unwrap();
    // Until the task of the thread has ended, because only a wake can then start the run behind.
    tokio::time::sleep(Duration::from_millis(100)).await;
    f.server.reply(Reply::Stall(Duration::from_secs(60)));
    service.cancel(&mario, waiting).await.unwrap();
    until(|| f.server.requests().len() == 3).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let twice = tokio::join!(service.cancel(&mario, slow), service.cancel(&mario, slow));
    assert!(twice.0.is_ok() && twice.1.is_ok());
    service.cancel(&mario, done).await.unwrap();

    for (run, status) in [
        (done, RunStatus::Done),
        (waiting, RunStatus::Cancelled),
        (queued, RunStatus::Cancelled),
        (slow, RunStatus::Cancelled),
    ] {
        assert_eq!(f.store.store.run(run).await.unwrap().status, status);
    }
    assert_eq!(endings(&mut f, &[done, waiting, queued, slow]), [(1, true); 4]);
}

#[tokio::test]
async fn cancelling_waits_until_the_command_is_gone_and_the_next_message_is_answered() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    let sleep = unique_sleep();
    f.server.reply(calls(&[("execute_shell", json!({"command": sleep, "timeout": 120}))]));
    f.server.reply(Reply::Text("Next.".into()));
    let run = run_id(service.send(&mario, f.thread, "go", None).await.unwrap());
    let next = run_id(service.send(&mario, f.thread, "and now?", None).await.unwrap());
    until_running(&sleep, 1).await;

    service.cancel(&mario, run).await.unwrap();

    assert_eq!(running(&sleep), 0);
    assert_eq!(f.store.store.run(run).await.unwrap().status, RunStatus::Cancelled);
    assert_eq!(f.ended(next).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_cancellation_is_carried_out_when_its_caller_has_gone() {
    let mut f = engine().await;
    let runner = Runner::start(f.engine.clone(), Vec::new());
    let sleep = unique_sleep();
    f.server.reply(calls(&[("execute_shell", json!({"command": sleep, "timeout": 120}))]));
    let run = f.send("go").await.id;
    runner.wake(f.thread);
    until_running(&sleep, 1).await;

    assert!(tokio::time::timeout(Duration::ZERO, runner.cancel(run)).await.is_err());

    assert_eq!(f.ended(run).await.status, RunStatus::Cancelled);
    until_running(&sleep, 0).await;
    runner.cancel(run).await.unwrap();
    assert_eq!(endings(&mut f, &[run]), [(1, true)]);
}

#[tokio::test]
async fn a_run_that_cannot_be_saved_fails_and_the_thread_goes_on() {
    let mut f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    refuse(&f, "no_answers", "INSERT ON messages WHEN NEW.role = 'assistant'").await;
    f.server.reply(Reply::Text("Lost.".into()));
    let lost = run_id(service.send(&mario, f.thread, "one", None).await.unwrap());

    let run = f.ended(lost).await;

    assert!(failed(&run).starts_with("The database could not be used."), "{:?}", run.error);
    sqlx::query("DROP TRIGGER no_answers").execute(&f.store.pool).await.unwrap();
    f.server.reply(Reply::Text("Saved.".into()));
    let next = run_id(service.send(&mario, f.thread, "two", None).await.unwrap());
    assert_eq!(f.ended(next).await.status, RunStatus::Done);
    service.shutdown().await;
    assert_eq!(endings(&mut f, &[lost, next]), [(1, true); 2]);
}

#[tokio::test]
async fn a_thread_whose_run_cannot_even_be_ended_rests_until_it_is_woken() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    refuse(&f, "no_answers", "INSERT ON messages WHEN NEW.role = 'assistant'").await;
    refuse(&f, "no_ends", "UPDATE ON runs WHEN NEW.ended_at IS NOT NULL").await;
    f.server.reply(Reply::Text("Lost.".into()));
    let lost = run_id(service.send(&mario, f.thread, "one", None).await.unwrap());
    until(|| f.server.requests().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(f.server.requests().len(), 1);
    assert_eq!(f.store.store.run(lost).await.unwrap().status, RunStatus::Running);

    sqlx::query("DROP TRIGGER no_answers").execute(&f.store.pool).await.unwrap();
    sqlx::query("DROP TRIGGER no_ends").execute(&f.store.pool).await.unwrap();
    f.server.reply(Reply::Text("Saved.".into()));
    let next = run_id(service.send(&mario, f.thread, "two", None).await.unwrap());

    assert_eq!(f.ended(next).await.status, RunStatus::Done);
    let lost = f.ended(lost).await;
    assert_eq!(failed(&lost), "An error in Kuang stopped this answer; send the message again.");
}

#[tokio::test]
async fn a_panic_costs_only_the_run_it_happens_in() {
    let mut f = engine().await;
    f.restart(|s| s.roles.base.clear());
    let runner = Runner::start(f.engine.clone(), Vec::new());
    let (first, second) = (f.send("one").await, f.send("two").await);

    runner.wake(f.thread);

    for run in [&first, &second] {
        let run = f.ended(run.id).await;
        assert_eq!(failed(&run), "An error in Kuang stopped this answer; send the message again.");
    }
}

#[tokio::test]
async fn a_shutdown_lets_the_step_end_and_begins_no_other() {
    let mut f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    f.server.reply(calls(&[("execute_shell", json!({"command": "sleep 0.3; echo ran >> marker"}))]));
    f.server.reply(Reply::Text("Ran.".into()));
    let run = run_id(service.send(&mario, f.thread, "go", None).await.unwrap());
    until(|| f.server.requests().len() == 1).await;
    while f.store.store.open_steps(run).await.unwrap().iter().all(|s| s.name != "execute_shell") {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    service.shutdown().await;

    let run = f.store.store.run(run).await.unwrap();
    assert_eq!(f.steps(&run).await, ["model done", "tool done"]);
    let behind = run_id(service.send(&mario, f.thread, "more", None).await.unwrap());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.server.requests().len(), 1);

    f.server.reply(Reply::Text("More.".into()));
    let threads = f.reboot().await;
    let _service = f.service_for(threads);
    assert_eq!(f.ended(behind).await.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "tool done", "model done"]);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("marker")).unwrap(), "ran\n");
}

#[tokio::test]
async fn a_shutdown_drops_a_step_that_takes_too_long() {
    let mut f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    f.server.reply(Reply::Slow(Duration::from_secs(120)));
    let run = run_id(service.send(&mario, f.thread, "go", None).await.unwrap());
    until(|| f.server.requests().len() == 1).await;

    tokio::time::pause();
    let began = tokio::time::Instant::now();
    service.shutdown().await;
    let took = began.elapsed();
    tokio::time::resume();

    assert!(took >= Duration::from_secs(10) && took < Duration::from_secs(15), "{took:?}");
    let open = f.store.store.open_steps(run).await.unwrap();
    assert_eq!(open.iter().map(|s| s.status).collect::<Vec<_>>(), [StepStatus::Started]);
    f.server.reply(Reply::Text("Here.".into()));
    let threads = f.reboot().await;
    let _service = f.service_for(threads);
    assert_eq!(f.ended(run).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_dropped_step_stops_its_command() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    let sleep = unique_sleep();
    f.server.reply(calls(&[("execute_shell", json!({"command": sleep, "timeout": 120}))]));
    run_id(service.send(&mario, f.thread, "go", None).await.unwrap());
    until_running(&sleep, 1).await;

    tokio::time::pause();
    service.shutdown().await;
    tokio::time::resume();

    until_running(&sleep, 0).await;
}
