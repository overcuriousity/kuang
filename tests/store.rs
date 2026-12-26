#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::Error;
use kuang::store::{
    Message, NewMessage, Origin, Role, Run, RunStatus, StepEnd, StepKind, StepStatus, Store, ToolCall, Usage, Verdict,
};
use oc_kit::OcError;
use serde_json::json;
use support::{TestStore, add_user, store};

fn message(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

fn call(id: &str) -> ToolCall {
    ToolCall { id: id.into(), name: "read_file".into(), arguments: r#"{"path":"a"}"#.into() }
}

fn asks(calls: &[&str]) -> NewMessage {
    NewMessage { tool_calls: calls.iter().map(|id| call(id)).collect(), ..message(Role::Assistant, "") }
}

fn result(call_id: &str, content: &str) -> NewMessage {
    NewMessage { call_id: Some(call_id.into()), ..message(Role::Tool, content) }
}

fn done(messages_outside: bool) -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: "ok".into(),
        backend: Some("local".into()),
        usage: Usage { input: 7, output: 3 },
        outside: messages_outside,
        elapsed: Duration::from_millis(20),
    }
}

async fn step(store: &Store, run: &Run, kind: StepKind, end: StepEnd, messages: Vec<NewMessage>) {
    let step = store.begin_step(run.id, kind, StepStatus::Started, "s", None, &json!({})).await.unwrap();
    assert!(store.end_step(step.id, end, messages).await.unwrap());
}

fn ending(status: StepStatus) -> StepEnd {
    StepEnd { status, ..done(false) }
}

async fn begin(store: &Store, run: &Run, status: StepStatus, call_id: Option<&str>) -> i64 {
    store.begin_step(run.id, StepKind::Tool, status, "s", call_id, &json!({})).await.unwrap().id
}

async fn new_run(t: &TestStore) -> Run {
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap();
    t.store.enqueue(thread.id, message(Role::User, "go")).await.unwrap()
}

fn contents(messages: &[Message]) -> Vec<&str> {
    messages.iter().map(|m| m.content.as_str()).collect()
}

#[tokio::test]
async fn a_step_result_and_its_messages_are_saved_together() {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap();
    let run = t.store.enqueue(thread.id, message(Role::User, "hi")).await.unwrap();
    sqlx::query(
        "CREATE TRIGGER boom BEFORE INSERT ON messages WHEN new.content = 'boom' BEGIN SELECT RAISE(ABORT, 'boom'); END",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let step = t.store.begin_step(run.id, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();

    let messages = vec![message(Role::Assistant, "first"), message(Role::Assistant, "boom")];
    assert!(t.store.end_step(step.id, done(false), messages).await.is_err());

    let status: String =
        sqlx::query_scalar("SELECT status FROM steps WHERE id = ?").bind(step.id).fetch_one(&t.pool).await.unwrap();
    assert_eq!(status, "started");
    let run = t.store.next_run(thread.id).await.unwrap().unwrap();
    assert_eq!((run.rounds, run.tokens, run.active_ms), (0, 0, 0));
    assert_eq!(contents(&t.store.context(&run).await.unwrap()), ["hi"]);

    assert!(t.store.end_step(step.id, done(false), vec![message(Role::Assistant, "first")]).await.unwrap());
    assert!(!t.store.end_step(step.id, done(false), vec![message(Role::Assistant, "again")]).await.unwrap());
    let run = t.store.next_run(thread.id).await.unwrap().unwrap();
    assert_eq!((run.rounds, run.tokens, run.active_ms), (1, 10, 20));
    assert_eq!(contents(&t.store.context(&run).await.unwrap()), ["hi", "first"]);
}

#[tokio::test]
async fn a_queued_message_is_not_seen_by_the_run_before_it() {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap();
    let first = t.store.enqueue(thread.id, message(Role::User, "one")).await.unwrap();
    let second = t.store.enqueue(thread.id, message(Role::User, "two")).await.unwrap();
    step(&t.store, &first, StepKind::Model, done(false), vec![message(Role::Assistant, "answer one")]).await;

    assert_eq!(contents(&t.store.context(&first).await.unwrap()), ["one", "answer one"]);
    assert_eq!(contents(&t.store.context(&second).await.unwrap()), ["one", "answer one", "two"]);
    assert_eq!(t.store.next_run(thread.id).await.unwrap().unwrap().id, first.id);
}

#[tokio::test]
async fn ending_a_run_answers_its_open_tool_calls() {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap();
    let run = t.store.enqueue(thread.id, message(Role::User, "go")).await.unwrap();
    // Some model servers number their calls from zero in every answer.
    step(&t.store, &run, StepKind::Model, done(false), vec![asks(&["call_0"])]).await;
    step(&t.store, &run, StepKind::Tool, done(false), vec![result("call_0", "read")]).await;
    step(&t.store, &run, StepKind::Model, done(false), vec![asks(&["call_0", "call_1"])]).await;
    let open = t
        .store
        .begin_step(run.id, StepKind::Tool, StepStatus::Waiting, "read_file", Some("call_0"), &json!({}))
        .await
        .unwrap();

    assert!(t.store.end_run(run.id, RunStatus::Cancelled, None).await.unwrap());
    assert!(!t.store.end_run(run.id, RunStatus::Failed, Some("late")).await.unwrap());
    assert!(!t.store.set_status(run.id, RunStatus::Running).await.unwrap());
    let late = t.store.end_step(open.id, ending(StepStatus::Failed), vec![result("call_0", "late")]).await;
    assert!(!late.unwrap());

    assert!(t.store.next_run(thread.id).await.unwrap().is_none());
    let messages = t.store.context(&run).await.unwrap();
    let not_done = "Not done: the run was stopped.";
    assert_eq!(contents(&messages), ["go", "", "read", "", not_done, not_done]);
    let ids: Vec<_> = messages[4..].iter().map(|m| (m.role, m.call_id.as_deref())).collect();
    assert_eq!(ids, [(Role::Tool, Some("call_0")), (Role::Tool, Some("call_1"))]);
    assert_eq!(messages[3].tool_calls, [call("call_0"), call("call_1")]);
    let (status, error): (String, Option<String>) =
        sqlx::query_as("SELECT status, error FROM runs WHERE id = ?").bind(run.id).fetch_one(&t.pool).await.unwrap();
    assert_eq!((status.as_str(), error), ("cancelled", None));
    let late = t.store.begin_step(run.id, StepKind::Tool, StepStatus::Started, "s", None, &json!({})).await;
    assert!(matches!(late, Err(Error::RunEnded)));
    assert_eq!(Error::RunEnded.to_string(), "This run has already ended.");
}

#[tokio::test]
async fn outside_content_marks_the_run_and_every_later_message() {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap();
    let run = t.store.enqueue(thread.id, message(Role::User, "fetch")).await.unwrap();
    let next = t.store.enqueue(thread.id, message(Role::User, "and then")).await.unwrap();
    assert!(!run.outside);
    step(&t.store, &run, StepKind::Tool, done(true), vec![result("c", "page")]).await;
    step(&t.store, &run, StepKind::Model, done(false), vec![message(Role::Assistant, "it says")]).await;

    assert!(t.store.next_run(thread.id).await.unwrap().unwrap().outside);
    assert!(t.store.context(&run).await.unwrap().last().unwrap().outside);

    // A later run reads the marked messages, so what it writes is marked too.
    t.store.end_run(run.id, RunStatus::Done, None).await.unwrap();
    step(&t.store, &next, StepKind::Model, done(false), vec![message(Role::Assistant, "still")]).await;
    let messages = t.store.context(&next).await.unwrap();
    assert!(!messages.iter().find(|m| m.content == "and then").unwrap().outside);
    assert!(messages.last().unwrap().outside);
}

#[tokio::test]
async fn a_new_chat_turn_has_an_unknown_verdict() {
    let t = store().await;
    let thread = t.store.thread(t.user, None, Origin::Terminal).await.unwrap();
    let run = t.store.enqueue(thread.id, message(Role::User, "hi")).await.unwrap();

    assert_eq!(run.verdict, Verdict::Unknown);
    assert_eq!(run.status, RunStatus::Queued);

    // Two new threads in the same minute still get their own names.
    let other = t.store.thread(t.user, None, Origin::Terminal).await.unwrap();
    assert_ne!(other.id, thread.id);
    assert!(thread.name.starts_with("Chat 20"), "{}", thread.name);
    let reopened = t.store.thread(t.user, Some(&thread.name), Origin::Web).await.unwrap();
    assert_eq!((reopened.id, reopened.origin), (thread.id, Origin::Terminal));
}

#[tokio::test]
async fn a_thread_of_another_user_is_not_found() {
    let t = store().await;
    let other = add_user(&t.pool, "eve").await;
    let mine = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap();
    let theirs = t.store.thread(other, Some("a"), Origin::Web).await.unwrap();

    assert_ne!(mine.id, theirs.id);
    assert_eq!(t.store.owned_thread(t.user, mine.id).await.unwrap().id, mine.id);
    let refused = t.store.owned_thread(t.user, theirs.id).await;
    assert!(matches!(refused, Err(Error::Kit(OcError::NotFound))));
    let listed: Vec<i64> = t.store.threads(t.user).await.unwrap().iter().map(|t| t.id).collect();
    assert_eq!(listed, [mine.id]);
    assert_eq!(t.store.latest_thread(t.user, Origin::Web).await.unwrap().unwrap().id, mine.id);
    assert!(t.store.latest_thread(t.user, Origin::Terminal).await.unwrap().is_none());
}

#[tokio::test]
async fn a_call_stopped_while_it_ran_is_not_reported_as_not_done() {
    let t = store().await;
    let run = new_run(&t).await;
    step(&t.store, &run, StepKind::Model, done(false), vec![asks(&["call_0"])]).await;
    step(&t.store, &run, StepKind::Tool, done(false), vec![result("call_0", "read")]).await;
    step(&t.store, &run, StepKind::Model, done(false), vec![asks(&["call_0", "call_1", "call_2"])]).await;
    let running = begin(&t.store, &run, StepStatus::Started, Some("call_0")).await;
    begin(&t.store, &run, StepStatus::Waiting, Some("call_1")).await;

    assert!(t.store.end_run(run.id, RunStatus::Cancelled, None).await.unwrap());

    let messages = t.store.context(&run).await.unwrap();
    let answers: Vec<_> = messages[4..].iter().map(|m| (m.call_id.as_deref().unwrap(), m.content.as_str())).collect();
    let not_done = "Not done: the run was stopped.";
    let ran = "The call was stopped while it ran. It may or may not have happened. Check before repeating it.";
    assert_eq!(answers, [("call_0", ran), ("call_1", not_done), ("call_2", not_done)]);
    let status: String =
        sqlx::query_scalar("SELECT status FROM steps WHERE id = ?").bind(running).fetch_one(&t.pool).await.unwrap();
    assert_eq!(status, "unknown");
}

#[tokio::test]
async fn a_step_only_moves_the_way_recovery_can_repair() {
    use StepStatus::{Approved, Done, Failed, Started, Unknown, Waiting};
    let t = store().await;
    let run = new_run(&t).await;

    for status in [Approved, Done, Unknown] {
        let refused = t.store.begin_step(run.id, StepKind::Tool, status, "s", None, &json!({})).await;
        assert!(matches!(refused, Err(Error::Impossible)), "{status:?}");
    }
    let waiting = begin(&t.store, &run, Waiting, None).await;
    for status in [Waiting, Approved, Started] {
        let refused = t.store.end_step(waiting, ending(status), Vec::new()).await;
        assert!(matches!(refused, Err(Error::Impossible)), "{status:?}");
    }
    let rejected = begin(&t.store, &run, Failed, None).await;
    for id in [waiting, rejected] {
        for status in [Done, Unknown] {
            assert!(!t.store.end_step(id, ending(status), vec![message(Role::Assistant, "no")]).await.unwrap());
        }
    }
    assert!(t.store.approve_step(waiting).await.unwrap());
    for status in [Done, Unknown] {
        assert!(!t.store.end_step(waiting, ending(status), Vec::new()).await.unwrap());
    }
    assert_eq!(contents(&t.store.context(&run).await.unwrap()), ["go"]);
    assert_eq!(t.store.run(run.id).await.unwrap().tokens, 0);

    assert!(t.store.end_step(waiting, ending(Failed), Vec::new()).await.unwrap());
    assert!(t.store.end_step(rejected, ending(Failed), Vec::new()).await.unwrap());
    let still_waiting = begin(&t.store, &run, Waiting, None).await;
    assert!(t.store.end_step(still_waiting, ending(Failed), Vec::new()).await.unwrap());
    for status in [Done, Failed, Unknown] {
        let started = begin(&t.store, &run, Started, None).await;
        assert!(t.store.end_step(started, ending(status), Vec::new()).await.unwrap());
    }
}

#[tokio::test]
async fn an_approved_call_starts_once_and_only_in_an_open_run() {
    let t = store().await;
    let run = new_run(&t).await;
    let first = begin(&t.store, &run, StepStatus::Waiting, Some("c1")).await;
    let second = begin(&t.store, &run, StepStatus::Waiting, Some("c2")).await;
    let third = begin(&t.store, &run, StepStatus::Started, None).await;
    let over = begin(&t.store, &run, StepStatus::Started, None).await;
    assert!(t.store.end_step(over, done(false), Vec::new()).await.unwrap());

    assert!(!t.store.start_step(first).await.unwrap());
    assert!(t.store.approve_step(first).await.unwrap());
    assert!(!t.store.approve_step(first).await.unwrap());
    let open = t.store.open_steps(run.id).await.unwrap();
    let seen: Vec<_> = open.iter().map(|s| (s.id, s.status, s.call_id.as_deref())).collect();
    assert_eq!(
        seen,
        [
            (first, StepStatus::Approved, Some("c1")),
            (second, StepStatus::Waiting, Some("c2")),
            (third, StepStatus::Started, None)
        ]
    );
    assert!(t.store.start_step(first).await.unwrap());
    assert!(!t.store.start_step(first).await.unwrap());

    assert!(t.store.approve_step(second).await.unwrap());
    // A run ended behind the store's back still must not start anything.
    sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = ?").bind(run.id).execute(&t.pool).await.unwrap();
    assert!(!t.store.start_step(second).await.unwrap());
}

#[tokio::test]
async fn a_run_moves_between_its_open_states() {
    let t = store().await;
    let run = new_run(&t).await;
    let status = async || t.store.run(run.id).await.unwrap().status;

    for (to, saved, after) in [
        (RunStatus::Waiting, false, RunStatus::Queued),
        (RunStatus::Running, true, RunStatus::Running),
        (RunStatus::Running, false, RunStatus::Running),
        (RunStatus::Waiting, true, RunStatus::Waiting),
        (RunStatus::Running, true, RunStatus::Running),
    ] {
        assert_eq!(t.store.set_status(run.id, to).await.unwrap(), saved, "{to:?}");
        assert_eq!(status().await, after);
    }
    for to in [RunStatus::Queued, RunStatus::Done, RunStatus::Failed, RunStatus::Cancelled] {
        assert!(matches!(t.store.set_status(run.id, to).await, Err(Error::Impossible)), "{to:?}");
    }
    for to in [RunStatus::Queued, RunStatus::Running, RunStatus::Waiting] {
        assert!(matches!(t.store.end_run(run.id, to, None).await, Err(Error::Impossible)), "{to:?}");
    }
    assert_eq!(status().await, RunStatus::Running);
    assert!(matches!(t.store.run(run.id + 1).await, Err(Error::Kit(OcError::NotFound))));
}

#[tokio::test]
async fn an_active_summary_of_outside_content_marks_the_run() {
    let t = store().await;
    let run = new_run(&t).await;
    let summary = "INSERT INTO summaries (thread_id, content, outside, active, created_at) VALUES (?, 's', 1, ?, '')";
    sqlx::query(summary).bind(run.thread_id).bind(false).execute(&t.pool).await.unwrap();
    begin(&t.store, &run, StepStatus::Started, None).await;
    assert!(!t.store.run(run.id).await.unwrap().outside);

    sqlx::query(summary).bind(run.thread_id).bind(true).execute(&t.pool).await.unwrap();
    begin(&t.store, &run, StepStatus::Started, None).await;
    assert!(t.store.run(run.id).await.unwrap().outside);
}

#[tokio::test]
async fn an_outside_message_marks_its_step_and_run() {
    let t = store().await;
    let run = new_run(&t).await;
    let id = begin(&t.store, &run, StepStatus::Started, None).await;
    let fetched = NewMessage { outside: true, ..result("c", "page") };
    assert!(t.store.end_step(id, done(false), vec![fetched]).await.unwrap());

    let outside: bool =
        sqlx::query_scalar("SELECT outside FROM steps WHERE id = ?").bind(id).fetch_one(&t.pool).await.unwrap();
    assert!(outside);
    assert!(t.store.run(run.id).await.unwrap().outside);
}
