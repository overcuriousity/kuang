#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::config::Permission;
use kuang::store::{Origin, RunStatus};
use serde_json::json;
use support::engine::{calls, engine, engine_with, run_id, until};
use support::model_server::Reply;

#[tokio::test]
async fn a_second_message_waits_for_the_first_and_both_are_answered() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    f.server.reply(Reply::Slow(Duration::from_millis(300)));
    f.server.reply(Reply::Text("Second answer.".into()));

    let first = run_id(service.send(&mario, f.thread, "first", None).await.unwrap());
    let second = run_id(service.send(&mario, f.thread, "second", None).await.unwrap());

    until(|| f.server.requests().len() == 1).await;
    assert_eq!(f.store.store.run(first).await.unwrap().status, RunStatus::Running);
    assert_eq!(f.store.store.run(second).await.unwrap().status, RunStatus::Queued);
    assert_eq!(f.ended(first).await.status, RunStatus::Done);
    let second = f.ended(second).await;
    assert_eq!(second.status, RunStatus::Done);
    assert_eq!(f.last(&second).await.content, "Second answer.");
    let requests = f.server.requests();
    assert_eq!(requests.len(), 2);
    let said = |request: &serde_json::Value| -> Vec<String> {
        let messages = request["messages"].as_array().unwrap()[1..].iter();
        messages.map(|m| m["content"].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(said(&requests[0]), ["first"]);
    assert_eq!(said(&requests[1]), ["first", "ok", "second"]);
}

#[tokio::test]
async fn two_threads_run_side_by_side() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    let other = f.store.store.thread(mario.id, Some("b"), Origin::Web).await.unwrap().id;
    f.server.reply(Reply::Slow(Duration::from_millis(500)));
    f.server.reply(Reply::Slow(Duration::from_millis(500)));

    let first = run_id(service.send(&mario, f.thread, "one", None).await.unwrap());
    let second = run_id(service.send(&mario, other, "two", None).await.unwrap());

    until(|| f.server.requests().len() == 2).await;
    for run in [first, second] {
        assert_eq!(f.store.store.run(run).await.unwrap().status, RunStatus::Running);
    }
    for run in [first, second] {
        assert_eq!(f.ended(run).await.status, RunStatus::Done);
    }
}

#[tokio::test]
async fn a_waiting_run_does_not_block_other_threads() {
    let f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (service, mario) = (f.service(), f.user().await);
    let other = f.store.store.thread(mario.id, Some("b"), Origin::Web).await.unwrap().id;
    f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    let waiting = run_id(service.send(&mario, f.thread, "write it", None).await.unwrap());
    let step = f.waiting_step(waiting).await;
    let behind = run_id(service.send(&mario, f.thread, "and then?", None).await.unwrap());

    f.server.reply(Reply::Text("Here.".into()));
    let beside = run_id(service.send(&mario, other, "are you there?", None).await.unwrap());

    assert_eq!(f.ended(beside).await.status, RunStatus::Done);
    assert_eq!(f.store.store.run(waiting).await.unwrap().status, RunStatus::Waiting);
    assert_eq!(f.store.store.run(behind).await.unwrap().status, RunStatus::Queued);

    f.server.reply(Reply::Text("Written.".into()));
    f.server.reply(Reply::Text("Nothing more.".into()));
    service.decide(&mario, step, true).await.unwrap();
    for run in [waiting, behind] {
        assert_eq!(f.ended(run).await.status, RunStatus::Done);
    }
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
}
