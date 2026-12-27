#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::engine::{Advance, recover};
use kuang::store::{NewMessage, Origin, Role, Run, RunStatus, StepKind, StepStatus};
use kuang::tools::defs::defs;
use serde_json::json;
use support::engine::{calls, engine};
use support::model_server::Reply;
use support::sandbox::{running, unique_sleep, until_running};
use support::{TestStore, store};
use tokio_util::sync::CancellationToken;

const GIVEN_UP: &str = "The server stopped three times during this call, so do not repeat it and try another way.";

async fn run_in(t: &TestStore, thread: &str) -> Run {
    let thread = t.store.thread(t.user, Some(thread), Origin::Web).await.unwrap().id;
    let first = NewMessage {
        role: Role::User,
        content: "go".into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
    };
    t.store.enqueue(thread, first).await.unwrap()
}

async fn start(t: &TestStore, run: &Run, kind: StepKind, name: &str, call: Option<&str>) {
    t.store.begin_step(run.id, kind, StepStatus::Started, name, call, &json!({})).await.unwrap();
}

/// Every step as `kind status output`.
async fn steps(t: &TestStore) -> Vec<String> {
    let query = "SELECT kind || ' ' || status || ' ' || COALESCE(output, '-') FROM steps ORDER BY id";
    sqlx::query_scalar(query).fetch_all(&t.pool).await.unwrap()
}

async fn answers(t: &TestStore, run: &Run) -> Vec<String> {
    let messages = t.store.context(run).await.unwrap().messages;
    messages.into_iter().filter(|m| m.role == Role::Tool).map(|m| m.content).collect()
}

#[tokio::test]
async fn a_read_that_stops_the_server_three_times_is_given_up() {
    let mut f = engine().await;
    // A page that never comes, so that each attempt is under way when the server stops.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    f.server.reply(calls(&[("fetch_url", json!({"url": url}))]));
    f.server.reply(Reply::Text("It does not load.".into()));
    let run = f.send("read it").await;
    f.advance(&run).await;

    for _ in 0..3 {
        let mut held = None;
        f.stop_during(&run, async { held = Some(listener.accept().await.unwrap()) }).await;
        f.reboot().await;
    }

    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    assert_eq!(f.steps(&run).await, ["model done", "tool failed", "tool failed", "tool failed", "model done"]);
    let answers: Vec<_> =
        f.messages(&run).await.into_iter().filter(|m| m.role == Role::Tool).map(|m| m.content).collect();
    assert_eq!(answers, [GIVEN_UP]);
}

#[tokio::test]
async fn a_later_call_with_the_same_id_has_its_own_attempts() {
    let t = store().await;
    let run = run_in(&t, "a").await;
    for _ in 0..2 {
        start(&t, &run, StepKind::Tool, "read_file", Some("call_0")).await;
        recover(&t.store, &defs()).await.unwrap();
    }
    start(&t, &run, StepKind::Tool, "read_file", Some("call_0")).await;
    let answered = t.store.open_steps(run.id).await.unwrap()[0].id;
    assert!(support::end_as_done(&t.store, answered).await);

    start(&t, &run, StepKind::Tool, "read_file", Some("call_0")).await;
    recover(&t.store, &defs()).await.unwrap();

    assert!(answers(&t, &run).await.is_empty());
}

#[tokio::test]
async fn a_tool_that_is_no_longer_there_counts_as_one_that_changes_things() {
    let t = store().await;
    let run = run_in(&t, "a").await;
    start(&t, &run, StepKind::Tool, "read_file", Some("call_0")).await;

    recover(&t.store, &[]).await.unwrap();

    assert!(steps(&t).await[0].starts_with("tool unknown The server stopped"));
    assert_eq!(answers(&t, &run).await.len(), 1);
}

#[tokio::test]
async fn open_threads_are_named_once_each_and_a_second_call_changes_nothing() {
    let t = store().await;
    let (first, second) = (run_in(&t, "a").await, run_in(&t, "b").await);
    let queued = run_in(&t, "a").await;
    let ended = run_in(&t, "c").await;
    t.store.end_run(ended.id, RunStatus::Done, None).await.unwrap();
    start(&t, &first, StepKind::Compaction, "compaction", None).await;
    t.store.set_status(first.id, RunStatus::Running).await.unwrap();
    start(&t, &second, StepKind::Tool, "execute_shell", Some("call_0")).await;
    t.store.set_status(second.id, RunStatus::Running).await.unwrap();
    t.store.set_status(second.id, RunStatus::Waiting).await.unwrap();

    let threads = recover(&t.store, &defs()).await.unwrap();

    assert_eq!(threads, [first.thread_id, second.thread_id]);
    let (saved, said) = (steps(&t).await, answers(&t, &second).await);
    assert_eq!(saved[0], "compaction failed interrupted");
    assert!(saved[1].starts_with("tool unknown"), "{}", saved[1]);
    assert_eq!(recover(&t.store, &defs()).await.unwrap(), threads);
    assert_eq!((steps(&t).await, answers(&t, &second).await), (saved, said));
    assert_eq!(t.store.run(queued.id).await.unwrap().status, RunStatus::Queued);
}

#[tokio::test]
async fn a_result_that_comes_after_the_run_was_ended_is_not_saved() {
    let f = engine().await;
    let sleep = unique_sleep();
    f.server.reply(calls(&[("execute_shell", json!({"command": sleep, "timeout": 120}))]));
    f.server.reply(Reply::Text("Still here.".into()));
    let run = f.send("go").await;
    f.advance(&run).await;
    let cancel = CancellationToken::new();

    let (advanced, ()) = tokio::join!(f.engine.advance(run.id, &cancel), async {
        until_running(&sleep, 1).await;
        assert!(f.store.store.end_run(run.id, RunStatus::Cancelled, None).await.unwrap());
        tokio::time::sleep(Duration::from_millis(20)).await;
        cancel.cancel();
    });

    assert_eq!(advanced.unwrap(), Advance::Ended(RunStatus::Cancelled));
    assert_eq!(running(&sleep), 0);
    let results: Vec<_> =
        f.messages(&run).await.into_iter().filter(|m| m.role == Role::Tool).map(|m| m.content).collect();
    assert_eq!(
        results,
        ["The call was stopped while it ran. It may or may not have happened. Check before repeating it."]
    );
    assert_eq!(f.steps(&run).await, ["model done", "tool unknown"]);
    assert_eq!(f.ask("are you there?").await.status, RunStatus::Done);
}
