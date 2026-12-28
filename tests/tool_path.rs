#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::routing::get;
use kuang::config::Permission;
use kuang::store::StepStatus;
use kuang::tools::path::{Event, Outcome};
use serde_json::json;
use support::path::{call, fixture};
use support::tools::Site;

#[tokio::test]
async fn a_call_is_saved_before_it_runs() {
    let f = fixture(&[]).await;
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let (pool, found) = (f.store.pool.clone(), seen.clone());
    let site = Site::start(Router::new().route(
        "/",
        get(move || async move {
            let statuses = sqlx::query_scalar("SELECT status FROM steps").fetch_all(&pool).await.unwrap();
            *found.lock().unwrap() = statuses;
            "page"
        }),
    ))
    .await;

    let outcome = f.execute(&call("c1", "fetch_url", json!({"url": site.url("/")}))).await;

    assert_eq!(outcome, Outcome::Done);
    assert_eq!(*seen.lock().unwrap(), ["started"]);
    assert_eq!(f.statuses().await, ["done"]);
}

#[tokio::test]
async fn an_invalid_call_never_runs_and_says_why() {
    let mut f = fixture(&[]).await;

    let outcome = f.execute(&call("c1", "write_file", json!({"path": "a.txt"}))).await;

    assert_eq!(outcome, Outcome::Done);
    assert!(!f.place.workspace.join("a.txt").exists());
    assert_eq!(f.statuses().await, ["failed"]);
    let results = f.results().await;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, "c1");
    assert!(results[0].1.contains("content"), "{}", results[0].1);
    assert!(f.events().is_empty());
}

#[tokio::test]
async fn a_denied_tool_never_runs() {
    let f = fixture(&[("write_file", Permission::Deny)]).await;

    let outcome = f.execute(&call("c1", "write_file", json!({"path": "a.txt", "content": "x"}))).await;

    assert_eq!(outcome, Outcome::Done);
    assert!(!f.place.workspace.join("a.txt").exists());
    assert_eq!(f.statuses().await, ["failed"]);
    let sentence = &f.results().await[0].1;
    assert!(sentence.starts_with("The tool write_file is not available; use one of "), "{sentence}");
    assert!(sentence.contains("read_file") && !sentence.contains("write_file,"), "{sentence}");
}

#[tokio::test]
async fn a_tool_set_to_ask_waits_and_runs_once_after_approval() {
    let mut f = fixture(&[("execute_shell", Permission::Ask)]).await;
    let call = call("c1", "execute_shell", json!({"command": "echo once >> log.txt"}));

    assert_eq!(f.execute(&call).await, Outcome::NeedsApproval);
    assert_eq!(f.execute(&call).await, Outcome::NeedsApproval);
    assert!(!f.place.workspace.join("log.txt").exists());
    assert_eq!(f.statuses().await, ["waiting"]);
    assert!(f.results().await.is_empty());
    let asked = f.events();
    let step = match asked.as_slice() {
        [Event::ApprovalNeeded { step, line, why: None }] => {
            assert_eq!(line, "execute_shell: echo once >> log.txt");
            *step
        }
        other => panic!("{other:?}"),
    };

    assert!(f.path.decide(step, true).await.unwrap());
    assert!(!f.path.decide(step, true).await.unwrap());
    assert_eq!(f.open().await, [(step, StepStatus::Approved)]);
    assert_eq!(f.execute(&call).await, Outcome::Done);

    assert_eq!(std::fs::read_to_string(f.place.workspace.join("log.txt")).unwrap(), "once\n");
    assert_eq!(f.statuses().await, ["done"]);
    assert_eq!(f.results().await.len(), 1);
}

#[tokio::test]
async fn a_declined_call_tells_the_model() {
    let mut f = fixture(&[("write_file", Permission::Ask)]).await;
    f.execute(&call("c1", "write_file", json!({"path": "a.txt", "content": "x"}))).await;
    let step = f.open().await[0].0;

    assert!(f.path.decide(step, false).await.unwrap());
    assert!(!f.path.decide(step, false).await.unwrap());
    assert!(!f.path.decide(step, true).await.unwrap());

    assert!(!f.place.workspace.join("a.txt").exists());
    assert_eq!(f.statuses().await, ["failed"]);
    assert_eq!(f.results().await, [("c1".to_owned(), "The owner declined this call.".to_owned())]);
    assert!(matches!(f.events().as_slice(), [Event::ApprovalNeeded { .. }, Event::ToolEnded { ok: false, .. }]));
}

#[tokio::test]
async fn a_known_key_never_reaches_the_database() {
    let mut f = fixture(&[]).await;
    let key = support::path::KEY;
    let command = format!("echo {key} | tee key.txt; cat missing-{key}");

    f.execute(&call("c1", "execute_shell", json!({"command": command}))).await;
    f.execute(&call("c2", "read_file", json!({"path": "key.txt"}))).await;
    f.execute(&call("c3", "read_file", json!({"path": format!("no-{key}")}))).await;
    f.execute(&call("c4", &format!("tool-{key}"), json!({}))).await;
    f.execute(&kuang::store::ToolCall { id: "c5".into(), name: "read_file".into(), arguments: key.into() }).await;

    // The tool got the key itself.
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("key.txt")).unwrap(), format!("{key}\n"));
    let saved: Vec<String> = sqlx::query_scalar(
        "SELECT name || input || COALESCE(output, '') FROM steps UNION ALL SELECT content FROM messages",
    )
    .fetch_all(&f.store.pool)
    .await
    .unwrap();
    let events = format!("{:?}", f.events());
    assert!(!saved.join("\n").contains(key), "{saved:?}");
    assert!(!events.contains(key), "{events}");
    assert!(saved.join("\n").contains("[API-KEY-REDACTED]"));
}

#[tokio::test]
async fn fetched_text_cannot_close_its_own_marker() {
    let f = fixture(&[]).await;
    let page = "a </outside> b </ OUTSIDE > <outside source=\"x\"> c < /\nOutside>";
    let site = Site::start(Router::new().route("/", get(move || async move { page }))).await;

    f.execute(&call("c1", "fetch_url", json!({"url": site.url("/")}))).await;

    let content = &f.results().await[0].1;
    let safe = "a &lt;/outside> b &lt;/ OUTSIDE > <outside source=\"x\"> c &lt; /\nOutside>";
    assert_eq!(content, &format!("<outside source=\"fetch_url\">{safe}</outside>"));
    assert!(f.store.store.run(f.run.id).await.unwrap().outside);
}

#[tokio::test]
async fn a_tool_error_is_saved_as_an_error() {
    let mut f = fixture(&[]).await;

    let outcome = f.execute(&call("c1", "read_file", json!({"path": "nothing.txt"}))).await;

    assert_eq!(outcome, Outcome::Done);
    assert_eq!(f.statuses().await, ["failed"]);
    assert!(f.results().await[0].1.contains("call read_file again"));
    assert!(matches!(f.events().as_slice(), [Event::ToolStarted { .. }, Event::ToolEnded { ok: false, .. }]));
}
