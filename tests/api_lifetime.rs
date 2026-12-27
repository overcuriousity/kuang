//! What outlasts a request: a compaction, an answer in parts and an open event stream.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::Extension;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode, header};
use kuang::api::Recheck;
use kuang::config::{BackendConfig, Settings};
use serde_json::{Value, json};
use support::api::*;
use support::llm::until;
use support::model_server::{ModelServer, Reply};
use support::{App, app_with, signed_in};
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
    long_thread_with(|_| {}).await
}

async fn long_thread_with(change: impl FnOnce(&mut Settings)) -> (App, ModelServer, String, i64, Request<Body>) {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(Default::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.context.keep_recent = 2;
        change(s);
    })
    .await;
    let token = token(&a, "alice").await;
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
async fn a_compaction_that_outlasts_its_request_says_that_it_may_still_finish() {
    // Each is given up after two minutes of silence, so that together they take longer than the request may.
    let (a, server, _token, _thread, compact) = long_thread_with(|s| {
        for name in ["second", "third"] {
            let backend = BackendConfig { name: name.into(), ..s.backends[0].clone() };
            s.backends.push(backend);
            s.roles.base.push(name.into());
        }
    })
    .await;
    for _ in 0..4 {
        server.reply(Reply::Hold(Duration::from_secs(1000)));
    }
    let asked = tokio::spawn(a.router.clone().oneshot(compact));
    until(|| server.requests().len() == 3).await;

    tokio::time::pause();
    for _ in 0..340 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }
    until(|| asked.is_finished()).await;
    tokio::time::resume();

    let (status, sentence) = refusal(asked.await.unwrap().unwrap()).await;
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(sentence, "This took too long to wait for. A long /compact may still finish; look again in a moment.");
}

#[tokio::test]
async fn separate_parts_of_an_answer_are_separate_paragraphs() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    // The call is cut off, not the text before it, so what comes next is a new text.
    server.reply(Reply::Status(
        200,
        concat!(
            r#"{"choices":[{"index":0,"finish_reason":"length","message":{"role":"assistant","content":"I look it up.","#,
            r#""tool_calls":[{"id":"c1","type":"function","function":{"name":"search_web","arguments":"{\"que"}}]}}]}"#
        )
        .into(),
    ));
    server.reply(Reply::Truncated("There is nothing ".into()));
    server.reply(Reply::Text("to find.".into()));

    let detail = answered(&a, &token, thread, "tell me").await;

    assert_eq!(detail["reply"]["text"], "I look it up.\n\nThere is nothing to find.");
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

/// An app that looks at the credentials of its streams far more often than a server does.
fn rechecking(mut a: App) -> App {
    a.router = a.router.layer(Extension(Recheck(Duration::from_millis(50))));
    a
}

/// Nothing is lost while the credentials hold, which is over several checks.
async fn holds(stream: &mut Stream) {
    let silent = tokio::time::timeout(Duration::from_millis(400), stream.next()).await;
    assert!(silent.is_err(), "{silent:?}");
}

#[tokio::test]
async fn a_stream_ends_when_its_token_is_revoked() {
    let (a, _server, token) = api_app().await;
    let a = rechecking(a);
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    holds(&mut stream).await;

    let id = token.strip_prefix("kuang_").unwrap().split_once('.').unwrap().0;
    let user = oc_kit::identity::users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    oc_kit::identity::tokens::revoke(&a.st.pool, user.id, id, time::OffsetDateTime::now_utc()).await.unwrap();

    assert_eq!(stream.next().await, None);
}

#[tokio::test]
async fn a_stream_ends_when_its_session_is_signed_out() {
    let a = rechecking(signed_in().await);
    let token = token(&a, "alice").await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::read(a.get(&format!("/api/v1/threads/{thread}/events")).await);
    holds(&mut stream).await;

    assert!(a.post("/auth/sign-out", "").await.status().is_redirection());

    assert_eq!(stream.next().await, None);
}

#[tokio::test]
async fn a_stream_ends_when_its_account_is_disabled() {
    let (a, _server, token) = api_app().await;
    let a = rechecking(a);
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;

    let user = oc_kit::identity::users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    oc_kit::identity::users::disable(&a.st.pool, user.id, time::OffsetDateTime::now_utc()).await.unwrap();

    assert_eq!(stream.next().await, None);
}

#[tokio::test]
async fn a_user_has_at_most_16_streams_open() {
    let (a, _server, alice) = api_app().await;
    let eve = token(&a, "eve").await;
    let (garden, hers) = (thread(&a, &alice, "garden").await, thread(&a, &eve, "garden").await);
    let uri = format!("/api/v1/threads/{garden}/events");
    let mut open = Vec::new();
    for _ in 0..16 {
        open.push(Stream::open(&a, &alice, garden).await);
    }

    let res = get(&a, &uri, &alice).await;
    assert_eq!(res.headers()[header::RETRY_AFTER], "10");
    let refused = refusal(res).await;

    let sentence = "You have 16 event streams open; close one, then try again.".to_owned();
    assert_eq!(refused, (StatusCode::TOO_MANY_REQUESTS, sentence));
    Stream::open(&a, &eve, hers).await;
    open.pop();
    Stream::open(&a, &alice, garden).await;
}

#[tokio::test]
async fn the_openapi_document_says_how_to_sign_in_and_what_can_go_wrong() {
    let (a, _server, token) = api_app().await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;

    let schemes = &spec["components"]["securitySchemes"];
    assert_eq!((&schemes["bearer"]["type"], &schemes["bearer"]["scheme"]), (&json!("http"), &json!("bearer")));
    assert_eq!((&schemes["session"]["type"], &schemes["session"]["in"]), (&json!("apiKey"), &json!("cookie")));
    assert_eq!(spec["security"], json!([{"bearer": []}, {"session": []}]));
    let declared = |path: &str, method: &str| -> Vec<String> {
        spec["paths"][path][method]["responses"].as_object().unwrap().keys().cloned().collect()
    };
    assert_eq!(declared("/api/v1/me", "get"), ["200", "401", "429"]);
    assert_eq!(declared("/api/v1/runs/{id}", "get"), ["200", "400", "401", "404", "429"]);
    assert_eq!(
        declared("/api/v1/threads/{id}/messages", "post"),
        ["200", "202", "400", "401", "403", "404", "409", "413", "415", "422", "429"]
    );
    assert_eq!(declared("/api/v1/runs/{id}/cancel", "post"), ["204", "400", "401", "403", "404", "429"]);
    let about = spec["info"]["description"].as_str().unwrap();
    for part in ["30 at once", "cookie", "Origin"] {
        assert!(about.contains(part), "{part}: {about}");
    }
    let events = spec["paths"]["/api/v1/threads/{id}/events"]["get"]["description"].as_str().unwrap();
    for part in ["resync", "every connect", "`ended`", "16", "Skip events"] {
        assert!(events.contains(part), "{part}: {events}");
    }
    assert!(spec["components"]["schemas"].to_string().contains("[\"queued\"]"));
}
