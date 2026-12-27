#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::Router;
use axum::routing::get;
use kuang::config::Permission;
use kuang::store::{RunStatus, StepStatus};
use kuang::tools::path::{Event, Outcome, marked};
use serde_json::json;
use support::path::{Fixture, KEY, call, fixture};
use support::sandbox::{parent, pids, unique_sleep, until_running};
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

    let (outcome, ()) = tokio::join!(f.path.execute(&f.run, &f.scope, 1, &call, &cancel), async {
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

    let (outcome, ()) = tokio::join!(f.path.execute(&f.run, &f.scope, 1, &call, &cancel), async {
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

    assert_eq!(f.path.execute(&f.run, &f.scope, 1, &call, &cancel).await.unwrap(), Outcome::Cancelled);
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

/// Everything that was saved about calls and their results.
async fn saved(f: &Fixture) -> String {
    let query = "SELECT name || input || COALESCE(call_id, '') || COALESCE(output, '') FROM steps
                 UNION ALL SELECT content || COALESCE(call_id, '') FROM messages";
    let rows: Vec<String> = sqlx::query_scalar(query).fetch_all(&f.store.pool).await.unwrap();
    rows.join("\n")
}

fn assert_no_part_of_the_key(saved: &str) {
    let found = |part: &str| saved.find(part).map(|at| saved[at..].chars().take(60).collect::<String>());
    assert_eq!(found(&KEY[..8]), None);
    assert_eq!(found(&KEY[KEY.len() - 8..]), None);
}

/// The key sits where shortening keeps only its first 21 characters.
fn across_the_cut() -> String {
    format!("{}{KEY}{}", "a".repeat(19_979), "b".repeat(20_000))
}

#[tokio::test]
async fn a_key_cut_by_shortening_command_output_leaves_no_part_behind() {
    let f = fixture(&[]).await;
    std::fs::write(f.place.workspace.join("long.txt"), across_the_cut()).unwrap();

    f.execute(&call("c1", "execute_shell", json!({"command": "cat long.txt"}))).await;
    f.execute(&call("c2", "execute_shell", json!({"command": "cat long.txt >&2"}))).await;

    assert_no_part_of_the_key(&saved(&f).await);
}

#[tokio::test]
async fn a_key_cut_by_shortening_a_file_or_a_page_leaves_no_part_behind() {
    let f = fixture(&[]).await;
    std::fs::write(f.place.workspace.join("long.txt"), across_the_cut()).unwrap();
    let site = Site::start(Router::new().route("/", get(|| async { across_the_cut() }))).await;

    f.execute(&call("c1", "read_file", json!({"path": "long.txt"}))).await;
    f.execute(&call("c2", "fetch_url", json!({"url": site.url("/")}))).await;

    assert_eq!(f.statuses().await, ["done", "done"]);
    assert_no_part_of_the_key(&saved(&f).await);
}

#[tokio::test]
async fn a_key_cut_at_the_file_limit_leaves_no_part_behind() {
    let f = fixture(&[]).await;
    let content = format!("{}{KEY}", "a".repeat(8 * 1024 * 1024 - 12));
    std::fs::write(f.place.workspace.join("huge.txt"), content).unwrap();

    f.execute(&call("c1", "read_file", json!({"path": "huge.txt"}))).await;

    assert_eq!(f.statuses().await, ["done"]);
    assert_no_part_of_the_key(&saved(&f).await);
}

#[tokio::test]
async fn a_key_cut_where_output_loses_its_middle_leaves_no_part_behind() {
    let f = fixture(&[]).await;
    // Characters of four bytes, so that the first 64 KiB are few enough to be shown whole.
    let wide = "\u{10348}";
    // 12 bytes of the key end the first 64 KiB, or start the last.
    let head = format!("{}{KEY}{}", wide.repeat(16_381), "b".repeat(200_000));
    let tail = format!("{}{KEY}{}", "b".repeat(200_000), wide.repeat(16_381));
    std::fs::write(f.place.workspace.join("head.txt"), head).unwrap();
    std::fs::write(f.place.workspace.join("tail.txt"), tail).unwrap();

    f.execute(&call("c1", "execute_shell", json!({"command": "cat head.txt"}))).await;
    f.execute(&call("c2", "execute_shell", json!({"command": "cat tail.txt"}))).await;

    assert_no_part_of_the_key(&saved(&f).await);
}

#[tokio::test]
async fn a_file_with_a_key_that_the_agent_wrote_stays_its_own() {
    let f = fixture(&[]).await;

    f.execute(&call("c1", "write_file", json!({"path": "a.txt", "content": KEY}))).await;
    f.execute(&call("c2", "read_file", json!({"path": "a.txt"}))).await;

    assert_eq!(f.results().await[1].1, "[API-KEY-REDACTED]");
}

#[tokio::test]
async fn a_key_in_a_call_id_is_not_saved() {
    let f = fixture(&[("write_file", Permission::Ask)]).await;
    let write = call(&format!("id-{KEY}"), "write_file", json!({"path": "a.txt", "content": "x"}));

    assert_eq!(f.execute(&write).await, Outcome::NeedsApproval);
    assert!(f.path.decide(f.open().await[0].0, true).await.unwrap());
    assert_eq!(f.execute(&write).await, Outcome::Done);
    f.execute(&call(&format!("id2-{KEY}"), "nothing", json!({}))).await;

    assert_eq!(f.statuses().await, ["done", "failed"]);
    assert_eq!(f.results().await[0].0, "id-[API-KEY-REDACTED]");
    assert_no_part_of_the_key(&saved(&f).await);
}

#[tokio::test]
async fn a_cancelled_command_that_could_not_be_stopped_says_so() {
    let f = fixture(&[]).await;
    let sleep = unique_sleep();
    let call = call("c1", "execute_shell", json!({"command": sleep}));
    let cancel = CancellationToken::new();
    let signal = |name: &str, pid: u32| {
        std::process::Command::new("kill").arg(format!("-{name}")).arg(pid.to_string()).status().unwrap()
    };
    let mut supervisor = 0;

    let (outcome, ()) = tokio::join!(f.path.execute(&f.run, &f.scope, 1, &call, &cancel), async {
        until_running(&sleep, 1).await;
        supervisor = pids(&sleep)[0];
        while !std::fs::read(format!("/proc/{supervisor}/cmdline")).unwrap().ends_with(b"\0sandbox-run\0") {
            supervisor = parent(supervisor);
        }
        assert!(signal("STOP", supervisor).success());
        cancel.cancel();
    });
    assert!(signal("CONT", supervisor).success());
    until_running(&sleep, 0).await;

    assert_eq!(outcome.unwrap(), Outcome::Cancelled);
    let warning = "The command could not be stopped completely, so parts of it may still be running.";
    assert_eq!(f.results().await[0].1, format!("{UNSURE} {warning}"));
}

#[tokio::test]
async fn a_rejected_call_is_saved_whole_or_not_at_all() {
    let f = fixture(&[]).await;
    sqlx::query("CREATE TRIGGER boom BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'boom'); END")
        .execute(&f.store.pool)
        .await
        .unwrap();

    let done = f.path.execute(&f.run, &f.scope, 1, &call("c1", "nothing", json!({})), &CancellationToken::new()).await;

    assert!(done.is_err());
    assert!(f.statuses().await.is_empty());
}

#[tokio::test]
async fn characters_that_cannot_be_seen_are_shown_in_the_line_of_a_call() {
    let mut f = fixture(&[("execute_shell", Permission::Ask)]).await;

    f.execute(&call("c1", "execute_shell", json!({"command": "echo \u{202e}a\u{200b}b\u{feff}"}))).await;

    let events = f.events();
    let Some(Event::ApprovalNeeded { line, .. }) = events.first() else { panic!("{events:?}") };
    assert_eq!(line, r"execute_shell: echo \u{202e}a\u{200b}b\u{feff}");
}

#[test]
fn characters_that_cannot_be_seen_do_not_hide_a_closing_marker() {
    let text = "</\u{200b}outside> <\u{2060}/ \u{feff}OUTSIDE>";
    let safe = "&lt;/\u{200b}outside> &lt;\u{2060}/ \u{feff}OUTSIDE>";

    assert_eq!(marked("x", text), format!("<outside source=\"x\">{safe}</outside>"));
}
