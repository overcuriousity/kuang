#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::routing::get;
use kuang::config::Permission;
use kuang::engine::Advance;
use kuang::engine::prompt::WorkerTexts;
use kuang::store::{Changes, Message, NewWorker, Parent, Run, RunStatus, Spawned};
use serde_json::json;
use support::engine::{Fixture, calls, engine, engine_with, until};
use support::model_server::Reply;
use support::sandbox::{running, unique_sleep, until_running};
use support::tools::Site;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

const STOPPED: &str =
    "The server stopped during this call. It may or may not have happened. Check before repeating it.";

fn script(f: &Fixture) {
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    f.server.reply(calls(&[
        ("execute_shell", json!({"command": "echo ran >> marker; cat a.txt"})),
        ("read_file", json!({"path": "a.txt"})),
    ]));
    f.server.reply(Reply::Text("All done.".into()));
}

/// What a message says, without what differs from one database or workspace to another.
fn said(f: &Fixture, messages: Vec<Message>) -> Vec<String> {
    let workspace = f.place.workspace.display().to_string();
    let said = |m: Message| {
        let content = m.content.replace(&workspace, "~");
        format!("{:?} {content:?} {:?} {:?} {} {}", m.role, m.tool_calls, m.call_id, m.hidden, m.outside)
    };
    messages.into_iter().map(said).collect()
}

fn answers(messages: &[Message]) -> Vec<(&str, &str)> {
    messages.iter().filter_map(|m| Some((m.call_id.as_deref()?, m.content.as_str()))).collect()
}

fn marker(f: &Fixture) -> String {
    std::fs::read_to_string(f.place.workspace.join("marker")).unwrap_or_default()
}

#[tokio::test]
async fn a_run_survives_a_restart_at_every_step_boundary() {
    let calm = engine().await;
    script(&calm);
    let undisturbed = calm.ask("go").await;
    assert_eq!(undisturbed.status, RunStatus::Done);

    let mut f = engine().await;
    script(&f);
    let run = f.send("go").await;
    let mut boundaries = 0;
    loop {
        assert_eq!(f.reboot().await, [f.thread]);
        boundaries += 1;
        assert!(boundaries < 20, "the run does not end");
        if f.advance(&run).await != Advance::Again {
            break;
        }
    }

    assert_eq!(f.run(&run).await.status, RunStatus::Done);
    assert_eq!(said(&f, f.messages(&run).await), said(&calm, calm.messages(&undisturbed).await));
    let steps = f.steps(&run).await;
    assert_eq!(steps, ["model done", "tool done", "model done", "tool done", "tool done", "model done"]);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
    assert_eq!(marker(&f), "ran\n");
}

#[tokio::test]
async fn an_interrupted_model_call_is_made_again() {
    let mut f = engine().await;
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    f.server.reply(Reply::Text("Here.".into()));
    let run = f.send("hello").await;
    f.stop_during(&run, until(|| f.server.requests().len() == 1)).await;
    assert_eq!(f.steps(&run).await, ["model started"]);

    assert_eq!(f.reboot().await, [f.thread]);

    assert_eq!(f.steps(&run).await, ["model failed"]);
    let interrupted = f.run(&run).await;
    assert_eq!((interrupted.rounds, interrupted.tokens, interrupted.active_ms), (1, 0, 0));
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model failed", "model done"]);
    assert_eq!(f.last(&run).await.content, "Here.");
}

#[tokio::test]
async fn an_interrupted_read_is_made_again() {
    let mut f = engine().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let page = get(move || async move {
        if count.fetch_add(1, Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_secs(60)).await;
        }
        "a page"
    });
    let site = Site::start(Router::new().route("/", page)).await;
    f.server.reply(calls(&[("fetch_url", json!({"url": site.url("/")}))]));
    f.server.reply(Reply::Text("Read.".into()));
    let run = f.send("read it").await;
    f.advance(&run).await;
    f.stop_during(&run, until(|| asked.load(Ordering::SeqCst) == 1)).await;

    f.reboot().await;

    assert_eq!(f.steps(&run).await, ["model done", "tool failed"]);
    assert!(answers(&f.messages(&run).await).is_empty());
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "tool failed", "tool done", "model done"]);
    let messages = f.messages(&run).await;
    let answers = answers(&messages);
    assert_eq!(answers.len(), 1);
    assert!(answers[0].1.contains("a page"), "{}", answers[0].1);
}

#[tokio::test]
async fn an_interrupted_command_is_not_repeated() {
    let mut f = engine().await;
    let sleep = unique_sleep();
    let command = format!("echo ran >> marker; {sleep}");
    f.server.reply(calls(&[
        ("execute_shell", json!({"command": command, "timeout": 120})),
        ("execute_shell", json!({"command": "echo second >> marker; cat marker"})),
    ]));
    f.server.reply(Reply::Text("I will check.".into()));
    let run = f.send("go").await;
    f.advance(&run).await;
    f.stop_during(&run, until_running(&sleep, 1)).await;
    until_running(&sleep, 0).await;

    f.reboot().await;

    assert_eq!(f.steps(&run).await, ["model done", "tool unknown"]);
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "tool unknown", "tool done", "model done"]);
    assert_eq!(marker(&f), "ran\nsecond\n");
    let messages = f.messages(&run).await;
    let second = "<outside source=\"execute_shell\">ran\nsecond\n[exit code 0]</outside>";
    assert_eq!(answers(&messages), [("call_0", STOPPED), ("call_1", second)]);
}

#[tokio::test]
async fn a_call_waiting_for_approval_still_waits_after_a_restart() {
    let mut f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    f.server.reply(Reply::Text("Written.".into()));
    let run = f.ask("go").await;
    assert_eq!(run.status, RunStatus::Waiting);

    assert_eq!(f.reboot().await, [f.thread]);

    assert_eq!(f.advance(&run).await, Advance::Waiting);
    assert_eq!(f.steps(&run).await, ["model done", "tool waiting"]);
    assert!(!f.place.workspace.join("a.txt").exists());
    let step = f.store.store.open_steps(run.id).await.unwrap()[0].id;
    assert!(f.store.store.approve_step(step).await.unwrap());
    f.reboot().await;
    assert_eq!(f.steps(&run).await, ["model done", "tool approved"]);
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
}

#[tokio::test]
async fn cancelling_stops_the_command_and_answers_open_calls() {
    let f = engine().await;
    let sleep = unique_sleep();
    f.server.reply(calls(&[
        ("execute_shell", json!({"command": sleep, "timeout": 120})),
        ("write_file", json!({"path": "a.txt", "content": "hello"})),
    ]));
    f.server.reply(Reply::Text("Still here.".into()));
    let run = f.send("go").await;
    f.advance(&run).await;
    let cancel = CancellationToken::new();

    let (advanced, ()) = tokio::join!(f.engine.advance(run.id, &cancel), async {
        until_running(&sleep, 1).await;
        cancel.cancel();
    });

    assert_eq!(advanced.unwrap(), Advance::Again);
    assert_eq!(running(&sleep), 0);
    assert!(f.store.store.end_run(run.id, RunStatus::Cancelled, None).await.unwrap());
    let messages = f.messages(&run).await;
    let results = answers(&messages);
    let stopped = "The call was stopped while it ran. It may or may not have happened. Check before repeating it.";
    assert_eq!(results, [("call_0", stopped), ("call_1", "Not done: the run was stopped.")]);
    assert!(!f.place.workspace.join("a.txt").exists());
    let next = f.ask("are you there?").await;
    assert_eq!(next.status, RunStatus::Done);
    assert_eq!(f.last(&next).await.content, "Still here.");
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stopped {
    Held,
    Queued,
    Running,
    Unreported,
    ReportQueued,
}

async fn settle(f: &Fixture) -> Changes {
    f.store.store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap()
}

async fn spawn(f: &Fixture, parent: i64, objective: &str) -> i64 {
    let worker = NewWorker {
        parent: Parent::Call { run: parent, message: 1, call: objective.into() },
        objective: objective.into(),
        context: None,
        profile: "full_worker".into(),
        seconds: 300,
        needs: Vec::new(),
        not_before: None,
        run_if_failed: false,
        outside: false,
    };
    let Spawned::New(worker) = f.store.store.spawn(worker).await.unwrap() else { panic!("spawned before") };
    worker
}

/// A worker that an answered message has asked for, brought to where the server is to stop.
async fn worker_until(f: &Fixture, stopped: Stopped) -> Run {
    let chat = f.send("Find moss.").await;
    let worker = spawn(f, chat.id, "Dig").await;
    f.server.reply(Reply::Text("I have asked a worker.".into()));
    assert_eq!(f.drive(&chat).await.status, RunStatus::Done);
    if stopped >= Stopped::Queued {
        settle(f).await;
    }
    let worker = f.store.store.run(worker).await.unwrap();
    if stopped == Stopped::Running {
        f.server.reply(Reply::Slow(Duration::from_secs(60)));
        f.stop_during(&worker, until(|| f.server.requests().len() == 2)).await;
    }
    if stopped >= Stopped::Unreported {
        f.server.reply(Reply::Text("Moss.".into()));
        assert_eq!(f.drive(&worker).await.status, RunStatus::Done);
    }
    if stopped == Stopped::ReportQueued {
        assert_eq!(settle(f).await.queued.len(), 1);
    }
    f.run(&worker).await
}

#[tokio::test]
async fn a_workflow_goes_on_after_a_restart() {
    for (stopped, status) in [
        (Stopped::Held, RunStatus::Held),
        (Stopped::Queued, RunStatus::Queued),
        (Stopped::Running, RunStatus::Running),
        (Stopped::Unreported, RunStatus::Done),
        (Stopped::ReportQueued, RunStatus::Done),
    ] {
        let mut f = engine().await;
        let worker = worker_until(&f, stopped).await;
        assert_eq!(worker.status, status, "{stopped:?}");
        assert_eq!(f.reports().await.len(), usize::from(stopped == Stopped::ReportQueued));
        if stopped < Stopped::Unreported {
            f.server.reply(Reply::Text("Moss.".into()));
        }
        f.server.reply(Reply::Text("It is moss.".into()));

        let service = f.restarted().await;

        let report = f.reported().await;
        assert_eq!(report.status, RunStatus::Done, "{stopped:?}: {report:?}");
        assert_eq!(f.last(&report).await.content, "It is moss.", "{stopped:?}");
        assert_eq!(f.run(&worker).await.status, RunStatus::Done);
        service.shutdown().await;
        // Another start finds nothing left to do.
        let service = f.restarted().await;
        service.shutdown().await;
        let reports = f.reports().await;
        assert_eq!(reports.len(), 1, "{stopped:?}: {reports:?}");
        assert!(reports[0].contains("Moss."), "{stopped:?}: {reports:?}");
        assert_eq!(f.server.requests().len(), if stopped == Stopped::Running { 4 } else { 3 }, "{stopped:?}");
    }
}

#[tokio::test]
async fn a_worker_that_waits_for_another_one_goes_on_after_a_restart() {
    for child_is_done in [false, true] {
        let mut f = engine().await;
        let lead = worker_until(&f, Stopped::Queued).await;
        let child = spawn(&f, lead.id, "Look").await;
        f.server.reply(Reply::Text("I wait for it.".into()));
        assert_eq!(f.drive(&lead).await.status, RunStatus::Waiting);
        settle(&f).await;
        let child = f.store.store.run(child).await.unwrap();
        f.server.reply(Reply::Text("Moss.".into()));
        if child_is_done {
            assert_eq!(f.drive(&child).await.status, RunStatus::Done);
        }
        f.server.reply(Reply::Text("The lead says moss.".into()));
        f.server.reply(Reply::Text("It is moss.".into()));

        let service = f.restarted().await;

        assert_eq!(f.last(&f.reported().await).await.content, "It is moss.");
        assert_eq!((f.run(&lead).await.status, f.run(&child).await.status), (RunStatus::Done, RunStatus::Done));
        let given: Vec<_> = f.messages(&lead).await.into_iter().filter(|m| m.hidden).map(|m| m.content).collect();
        assert!(given.len() == 1 && given[0].contains("Moss."), "{given:?}");
        let reports = f.reports().await;
        assert!(reports.len() == 1 && reports[0].contains("The lead says moss."), "{reports:?}");
        assert_eq!(f.server.requests().len(), 5);
        service.shutdown().await;
    }
}
