//! What outlasts a request: a compaction and an answer in parts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Response, StatusCode, header};
use serde_json::{Value, json};
use support::api::*;
use support::llm::until;
use support::model_server::{ModelServer, Reply};
use support::{App, app_with};
use tower::ServiceExt;

async fn send(a: &App, token: &str, thread: i64, text: &str) -> Response<Body> {
    post(a, &format!("/api/v1/threads/{thread}/messages"), token, &json!({"text": text})).await
}

async fn ended(a: &App, token: &str, run: i64) -> Value {
    for _ in 0..400 {
        let detail = json(get(a, &format!("/api/v1/runs/{run}"), token).await).await;
        if detail["ended_at"].is_string() {
            return detail;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the run does not end");
}

async fn answered(a: &App, token: &str, thread: i64, text: &str) -> Value {
    let res = send(a, token, thread, text).await;
    let run = json(res).await["run"].as_i64().unwrap();
    ended(a, token, run).await
}

/// A thread with enough in it for `/compact`, and the request that asks for it.
async fn long_thread() -> (App, ModelServer, String, i64, Request<Body>) {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(Default::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.context.keep_recent = 2;
    })
    .await;
    let token = token(&a, "mario").await;
    let thread = thread(&a, &token, "garden").await;
    for _ in 0..2 {
        server.reply(Reply::Text("Noted.".into()));
        answered(&a, &token, thread, &"ab ".repeat(400)).await;
    }
    let compact = request("POST", &format!("/api/v1/threads/{thread}/messages"), &token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"text":"/compact"}"#))
        .unwrap();
    (a, server, token, thread, compact)
}

async fn summaries(a: &App) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM summaries WHERE active").fetch_one(&a.st.pool).await.unwrap()
}

#[tokio::test]
async fn a_compaction_goes_on_when_the_client_has_gone() {
    let (a, server, _token, _thread, compact) = long_thread().await;
    server.reply(Reply::Slow(Duration::from_millis(300)));

    tokio::select! {
        answer = a.send(compact) => panic!("answered first: {}", answer.status()),
        () = until(|| server.requests().len() == 3) => {}
    }

    for _ in 0..100 {
        if summaries(&a).await == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the thread was not shortened");
}

#[tokio::test]
async fn a_compaction_may_take_longer_than_other_requests() {
    let (a, server, _token, _thread, compact) = long_thread().await;
    server.reply(Reply::Hold(Duration::from_secs(60)));
    let asked = tokio::spawn(a.router.clone().oneshot(compact));
    until(|| server.requests().len() == 3).await;

    // Yielding and never sleeping, so that the paused clock moves only when it is told to.
    tokio::time::pause();
    for second in 0..90 {
        if second < 45 {
            assert!(!asked.is_finished(), "given up after {second} seconds");
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }
    until(|| asked.is_finished()).await;
    tokio::time::resume();

    let res = asked.await.unwrap().unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(json(res).await["reply"].as_str().unwrap().starts_with("Shortened the context"));
}

#[tokio::test]
async fn an_answer_that_was_cut_off_and_continued_is_returned_whole() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    server.reply(Reply::Truncated("The first half, ".into()));
    server.reply(Reply::Text("and the second.".into()));

    let detail = answered(&a, &token, thread, "tell me").await;

    assert_eq!(detail["reply"]["text"], "The first half, and the second.");
    let messages = json(get(&a, &format!("/api/v1/threads/{thread}/messages"), &token).await).await;
    assert_eq!(detail["reply"]["message"], messages.as_array().unwrap().last().unwrap()["id"]);

    server.reply(Reply::Truncated("Only a start".into()));
    server.reply(Reply::Status(500, "{}".into()));
    let detail = answered(&a, &token, thread, "more").await;
    assert_eq!((&detail["status"], &detail["reply"]["text"]), (&json!("failed"), &json!("Only a start")));
}
