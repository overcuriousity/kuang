#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::Router;
use axum::routing::get;
use kuang::config::Permission;
use kuang::store::{RunStatus, StepStatus};
use kuang::tools::path::{Event, Outcome};
use serde_json::json;
use support::path::{Fixture, call, fixture};
use support::sandbox::{unique_sleep, until_running};
use support::tools::Site;
use tokio_util::sync::CancellationToken;

const UNSURE: &str = "The call was stopped while it ran. It may or may not have happened. Check before repeating it.";

async fn slow_site() -> Site {
    Site::start(Router::new().route(
        "/",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(2)).await;
            "late"
        }),
    ))
    .await
}

async fn until_started(f: &Fixture) {
    while !f.open().await.iter().any(|(_, status)| *status == StepStatus::Started) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_reused_call_id_is_a_new_call() {
    let f = fixture(&[("write_file", Permission::Ask)]).await;
    f.execute(&call("call_0", "read_file", json!({"path": "a.txt"}))).await;
    let write = call("call_0", "write_file", json!({"path": "a.txt", "content": "x"}));

    assert_eq!(f.execute(&write).await, Outcome::NeedsApproval);
    assert_eq!(f.statuses().await, ["failed", "waiting"]);
}

#[tokio::test]
async fn a_call_in_an_ended_run_does_nothing() {
    let mut f = fixture(&[("write_file", Permission::Ask)]).await;
    let waiting = call("c1", "write_file", json!({"path": "a.txt", "content": "x"}));
    f.execute(&waiting).await;
    let step = f.open().await[0].0;
    assert!(f.path.decide(step, true).await.unwrap());
    f.store.store.end_run(f.run.id, RunStatus::Cancelled, None).await.unwrap();
    f.events();

    assert_eq!(f.execute(&waiting).await, Outcome::Cancelled);
    assert_eq!(f.execute(&call("c2", "read_file", json!({"path": "a.txt"}))).await, Outcome::Cancelled);
    assert_eq!(f.execute(&call("c3", "nothing", json!({}))).await, Outcome::Cancelled);
    assert!(!f.path.decide(step, false).await.unwrap());

    assert!(!f.place.workspace.join("a.txt").exists());
    assert_eq!(f.statuses().await, ["failed"]);
    assert!(f.events().is_empty());
}

#[tokio::test]
async fn a_result_that_comes_after_the_run_ended_is_dropped() {
    let f = fixture(&[]).await;
    let site = slow_site().await;
    let call = call("c1", "fetch_url", json!({"url": site.url("/")}));
    f.store
        .store
        .begin_step(f.run.id, kuang::store::StepKind::Model, StepStatus::Started, "m", None, &json!({}))
        .await
        .unwrap();

    let (outcome, ()) = tokio::join!(f.execute(&call), async {
        while f.open().await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        f.store.store.end_run(f.run.id, RunStatus::Cancelled, None).await.unwrap();
    });

    assert_eq!(outcome, Outcome::Cancelled);
    assert_eq!(f.statuses().await, ["unknown", "unknown"]);
}

#[tokio::test]
async fn a_cancelled_read_is_saved_as_failed() {
    let f = fixture(&[]).await;
    let site = slow_site().await;
    let call = call("c1", "fetch_url", json!({"url": site.url("/")}));
    let cancel = CancellationToken::new();

    let (outcome, ()) = tokio::join!(f.path.execute(&f.run, &call, &cancel), async {
        until_started(&f).await;
        cancel.cancel();
    });

    assert_eq!(outcome.unwrap(), Outcome::Cancelled);
    assert_eq!(f.statuses().await, ["failed"]);
    assert_eq!(f.results().await[0].1, "This call was cancelled.");
}

#[tokio::test]
async fn a_cancelled_command_is_saved_as_unknown() {
    let f = fixture(&[]).await;
    let sleep = unique_sleep();
    let call = call("c1", "execute_shell", json!({"command": sleep}));
    let cancel = CancellationToken::new();

    let (outcome, ()) = tokio::join!(f.path.execute(&f.run, &call, &cancel), async {
        until_running(&sleep, 1).await;
        cancel.cancel();
    });

    assert_eq!(outcome.unwrap(), Outcome::Cancelled);
    assert_eq!(f.statuses().await, ["unknown"]);
    assert_eq!(f.results().await, [("c1".to_owned(), UNSURE.to_owned())]);
}

#[tokio::test]
async fn nothing_starts_once_cancelled() {
    let f = fixture(&[]).await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let call = call("c1", "write_file", json!({"path": "a.txt", "content": "x"}));

    assert_eq!(f.path.execute(&f.run, &call, &cancel).await.unwrap(), Outcome::Cancelled);
    assert!(f.statuses().await.is_empty());
}

#[tokio::test]
async fn a_file_written_after_a_fetch_in_the_same_run_is_not_clean() {
    let f = fixture(&[]).await;
    let site = Site::start(Router::new().route("/", get(|| async { "page" }))).await;

    f.execute(&call("c1", "fetch_url", json!({"url": site.url("/")}))).await;
    // `f.run` still says that nothing outside has been seen.
    f.execute(&call("c2", "write_file", json!({"path": "a.txt", "content": "x"}))).await;
    f.execute(&call("c3", "read_file", json!({"path": "a.txt"}))).await;

    assert_eq!(f.results().await[2].1, "<outside source=\"read_file\">x</outside>");
}

#[tokio::test]
async fn the_line_of_a_call_is_one_short_line() {
    let mut f = fixture(&[]).await;
    let command = format!("true\n\n# {}", "é".repeat(300));

    f.execute(&call("c1", "execute_shell", json!({"command": command, "timeout": "5"}))).await;

    let events = f.events();
    let Some(Event::ToolStarted { line, .. }) = events.first() else { panic!("{events:?}") };
    assert!(line.starts_with("execute_shell: true # é"), "{line}");
    assert!(line.ends_with('…') && line.chars().count() == 120, "{line}");
    let input: String = sqlx::query_scalar("SELECT input FROM steps").fetch_one(&f.store.pool).await.unwrap();
    assert!(input.contains("\"timeout\":5"), "{input}");
}
