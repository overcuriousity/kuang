#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::Error;
use kuang::config::Permission;
use kuang::store::{Origin, RunStatus, StepKind, StepStatus, Verdict};
use oc_kit::OcError;
use serde_json::json;
use support::engine::{calls, engine, engine_with, reply, run_id, until};
use support::model_server::Reply;

#[tokio::test]
async fn new_starts_empty_and_greets() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    f.server.reply(Reply::Text("Noted.".into()));
    let old = run_id(service.send(&mario, f.thread, "My cat is called Tom.", None).await.unwrap());
    f.ended(old).await;
    sqlx::query("INSERT INTO summaries (thread_id, content, outside, created_at) VALUES (?, 'A dog, Rex.', 1, '')")
        .bind(f.thread)
        .execute(&f.store.pool)
        .await
        .unwrap();
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let slow = run_id(service.send(&mario, f.thread, "What else?", None).await.unwrap());
    let queued = run_id(service.send(&mario, f.thread, "And then?", None).await.unwrap());
    until(|| f.server.requests().len() == 2).await;

    f.server.reply(Reply::Text("Kuang is ready.".into()));
    let greeting = run_id(service.send(&mario, f.thread, "/new", None).await.unwrap());

    let run = f.ended(greeting).await;
    assert_eq!(run.status, RunStatus::Done);
    assert!(!run.outside);
    for cancelled in [slow, queued] {
        assert_eq!(f.store.store.run(cancelled).await.unwrap().status, RunStatus::Cancelled);
    }
    let requests = f.server.requests();
    assert_eq!(requests.len(), 3);
    let sent = requests[2]["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].to_string().contains("Rex"));
    assert!(sent[1]["content"].as_str().unwrap().starts_with("[SYSTEM EVENT] New conversation started."));
    let now = f.store.store.thread_context(f.thread).await.unwrap();
    let shown: Vec<_> = now.messages.iter().filter(|m| !m.hidden).map(|m| m.content.as_str()).collect();
    assert_eq!(shown, ["Kuang is ready."]);
    assert!(now.summary.is_none());
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE archived_at IS NOT NULL")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(kept, 4);
}

#[tokio::test]
async fn good_and_bad_set_the_verdict_of_the_last_run() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    let say = async |text| reply(service.send(&mario, f.thread, text, None).await.unwrap());
    assert_eq!(say("/good").await, "There is no finished answer to rate yet.");
    let mut runs = Vec::new();
    for text in ["one", "two"] {
        f.server.reply(Reply::Text("Yes.".into()));
        runs.push(run_id(service.send(&mario, f.thread, text, None).await.unwrap()));
        f.ended(runs[runs.len() - 1]).await;
    }
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    runs.push(run_id(service.send(&mario, f.thread, "three", None).await.unwrap()));
    // Stopped before it began, so there is nothing in it to rate.
    let queued = run_id(service.send(&mario, f.thread, "four", None).await.unwrap());
    service.cancel(&mario, queued).await.unwrap();
    runs.push(queued);
    let verdicts = async || {
        let mut verdicts = Vec::new();
        for run in &runs {
            verdicts.push(f.store.store.run(*run).await.unwrap().verdict);
        }
        verdicts
    };

    assert_eq!(say("/good").await, "Noted: the last answer was right.");
    assert_eq!(verdicts().await, [Verdict::Unknown, Verdict::Met, Verdict::Unknown, Verdict::Unknown]);

    assert_eq!(say("/bad").await, "Noted: the last answer was wrong.");
    assert_eq!(verdicts().await, [Verdict::Unknown, Verdict::NotMet, Verdict::Unknown, Verdict::Unknown]);
}

#[tokio::test]
async fn a_path_at_the_start_is_not_a_command() {
    let f = engine().await;
    let (service, mario) = (f.service(), f.user().await);
    f.server.reply(Reply::Text("Then fill it.".into()));

    let run = run_id(service.send(&mario, f.thread, "/etc/hosts is empty", None).await.unwrap());

    let run = f.ended(run).await;
    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.messages(&run).await[0].content, "/etc/hosts is empty");
    let answer = reply(service.send(&mario, f.thread, "/etc is empty", None).await.unwrap());
    assert_eq!(answer, "Unknown command. /commands lists them.");
    assert_eq!(f.server.requests().len(), 1);
}

#[tokio::test]
async fn only_the_owner_can_approve_a_call() {
    let f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (service, mario, guest) = (f.service(), f.user().await, f.user_named("guest").await);
    let write = json!({"path": "a.txt", "content": "hello"});
    f.server.reply(calls(&[("write_file", write.clone())]));
    f.server.reply(Reply::Text("Written.".into()));
    let run = run_id(service.send(&mario, f.thread, "write it", None).await.unwrap());
    let step = f.waiting_step(run).await;

    let refused = service.decide(&guest, step, true).await;
    assert!(matches!(refused, Err(Error::Kit(OcError::NotFound))), "{refused:?}");
    assert_eq!(f.store.store.open_steps(run).await.unwrap()[0].status, StepStatus::Waiting);

    // Also not a call in a thread of their own.
    let theirs = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let own = f.store.store.enqueue(theirs, f.first("go")).await.unwrap().id;
    let begun = f.store.store.begin_step(own, StepKind::Tool, StepStatus::Waiting, "write_file", None, &write).await;
    let refused = service.decide(&guest, begun.unwrap().id, true).await;
    assert!(matches!(refused, Err(Error::Kit(OcError::Forbidden))), "{refused:?}");
    assert!(!f.place.workspace.join("a.txt").exists());

    service.decide(&mario, step, true).await.unwrap();

    assert_eq!(f.ended(run).await.status, RunStatus::Done);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
}
