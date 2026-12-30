#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use kuang::config::Permission;
use kuang::store::{NewMessage, Role};
use oc_kit::config::OcConfig;
use oc_kit::config::Secret;
use serde_json::{Value, json};
use support::api::*;
use support::engine::calls;
use support::model_server::{ModelServer, Reply};
use support::{App, app_with, body, signed_in};

/// The run once it has one of these statuses.
async fn run_once(a: &App, token: &str, run: i64, statuses: &[&str]) -> Value {
    for _ in 0..400 {
        let detail = json(get(a, &format!("/api/v1/runs/{run}"), token).await).await;
        if statuses.iter().any(|status| detail["status"] == *status) {
            return detail;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the run does not get to {statuses:?}");
}

async fn send(a: &App, token: &str, thread: i64, text: &str) -> i64 {
    let res = post(a, &format!("/api/v1/threads/{thread}/messages"), token, &json!({"text": text})).await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    json(res).await["run"].as_i64().unwrap()
}

fn raw(method: &str, uri: &str, token: &str, kind: &str, body: impl Into<Body>) -> Request<Body> {
    request(method, uri, token).header(header::CONTENT_TYPE, kind).body(body.into()).unwrap()
}

#[tokio::test]
async fn every_refusal_is_a_sentence_in_json_also_for_a_browser() {
    let (a, _server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let messages = format!("/api/v1/threads/{thread}/messages");
    let large = "a".repeat(1024 * 1024 + 1);
    let json_kind = "application/json";
    let declared = request("POST", &messages, &token)
        .header(header::CONTENT_TYPE, json_kind)
        .header(header::CONTENT_LENGTH, large.len());
    let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>(Bytes::from(large.clone())), Ok("a".into())]);
    let cases = [
        (raw("POST", &messages, &token, json_kind, "{\"text\":"), 400, "The body is not valid JSON."),
        (
            raw("POST", &messages, &token, "text/plain", "hello"),
            415,
            "Send the body as JSON, with the content type application/json.",
        ),
        (declared.body(large.clone().into()).unwrap(), 413, "The request is too large; send at most 1 MiB."),
        (
            raw("POST", &messages, &token, json_kind, Body::from_stream(chunks)),
            413,
            "The request is too large; send at most 1 MiB.",
        ),
        (raw("GET", "/api/v1/nothing", &token, json_kind, ""), 404, "Not found."),
        (raw("GET", "/api/nothing", &token, json_kind, ""), 404, "Not found."),
        (
            raw("DELETE", "/api/v1/threads", &token, json_kind, ""),
            405,
            "This address does not take that method; /api/v1/openapi.json lists what it takes.",
        ),
        (
            raw("GET", "/api/v1/runs/one", &token, json_kind, ""),
            400,
            "The request could not be read; check the address and the body.",
        ),
        (
            raw("GET", "/api/v1/threads/latest?origin=phone", &token, json_kind, ""),
            400,
            "The request could not be read; check the address and the body.",
        ),
    ];
    for (mut request, status, sentence) in cases {
        request.headers_mut().insert(header::ACCEPT, "text/html".parse().unwrap());
        let uri = request.uri().clone();
        let res = a.send(request).await;
        assert_eq!(res.headers()["x-content-type-options"], "nosniff", "{uri}");
        assert_eq!(refusal(res).await, (StatusCode::from_u16(status).unwrap(), sentence.to_owned()), "{uri}");
    }
}

#[tokio::test]
async fn a_field_that_is_not_known_or_missing_is_named() {
    let (a, _server, token) = api_app().await;
    for (uri, body, field) in [
        ("/api/v1/threads", json!({"origin": "web", "colour": "red"}), "colour"),
        ("/api/v1/threads", json!({"name": "garden"}), "origin"),
        ("/api/v1/threads", json!({"name": "garden", "origin": "worker"}), "worker"),
        ("/api/v1/steps/1/decision", json!({}), "allow"),
    ] {
        let (status, sentence) = refusal(post(&a, uri, &token, &body).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(sentence.starts_with("The body does not fit this address: "), "{sentence}");
        assert!(sentence.contains(field), "{sentence}");
    }
}

#[tokio::test]
async fn a_write_with_a_cookie_has_to_come_from_this_site() {
    let a = signed_in().await;
    let write = |origin: Option<&str>| {
        let mut r = Request::post("/api/v1/threads")
            .header(header::HOST, "localhost:8080")
            .header(header::COOKIE, &a.cookie)
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(origin) = origin {
            r = r.header(header::ORIGIN, origin);
        }
        r.body(Body::from(r#"{"name":"garden","origin":"web"}"#)).unwrap()
    };
    let blocked = "This request came from another site and was blocked.".to_owned();
    for origin in [None, Some("https://elsewhere.example")] {
        let answer = refusal(a.send(write(origin)).await).await;
        assert_eq!(answer, (StatusCode::FORBIDDEN, blocked.clone()));
    }
    let res = a.send(write(Some("http://localhost:8080"))).await;
    assert_eq!(res.status(), StatusCode::OK);
    let me = a.get("/api/v1/me").await;
    assert_eq!(body(me).await, r#"{"username":"alice","owner":true}"#);
}

#[tokio::test]
async fn threads_are_opened_by_name_and_the_latest_is_found_by_origin() {
    let (a, _server, token) = api_app().await;
    let latest = "/api/v1/threads/latest?origin=terminal";
    assert_eq!(refusal(get(&a, latest, &token).await).await, (StatusCode::NOT_FOUND, "Not found.".to_owned()));

    let first = thread(&a, &token, "garden").await;
    assert_eq!(thread(&a, &token, " garden ").await, first);
    let unnamed = post(&a, "/api/v1/threads", &token, &json!({"origin": "web"})).await;
    let unnamed = json(unnamed).await;
    assert!(unnamed["name"].as_str().unwrap().starts_with("Chat "));
    assert!(unnamed["created_at"].as_str().unwrap().ends_with('Z'));

    assert_eq!(json(get(&a, latest, &token).await).await["id"], first);
    let threads = json(get(&a, "/api/v1/threads", &token).await).await;
    let ids: Vec<&Value> = threads.as_array().unwrap().iter().map(|t| &t["id"]).collect();
    assert_eq!(ids, [&unnamed["id"], &json!(first)]);

    for name in [String::from("  "), "n".repeat(101)] {
        let res = post(&a, "/api/v1/threads", &token, &json!({"name": name, "origin": "web"})).await;
        let sentence = "Give the thread a name of up to 100 characters, or leave the name out.".to_owned();
        assert_eq!(refusal(res).await, (StatusCode::UNPROCESSABLE_ENTITY, sentence));
    }
}

#[tokio::test]
async fn messages_come_in_pages_without_the_hidden_ones() {
    let (a, _server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let store = kuang::store::Store::new(a.st.pool.clone());
    for n in 0..205 {
        let hidden = n == 1;
        let content = n.to_string();
        let message =
            NewMessage { role: Role::User, content, tool_calls: Vec::new(), call_id: None, hidden, outside: false };
        store.enqueue(thread, message).await.unwrap();
    }
    let page = |after: i64| {
        let uri = format!("/api/v1/threads/{thread}/messages?after={after}");
        let (a, token) = (&a, &token);
        async move { json(get(a, &uri, token).await).await.as_array().unwrap().clone() }
    };
    let first = page(0).await;
    assert_eq!(first.len(), 200);
    assert_eq!((&first[0]["content"], &first[1]["content"]), (&json!("0"), &json!("2")));
    let second = page(first[199]["id"].as_i64().unwrap()).await;
    let said: Vec<&str> = second.iter().map(|m| m["content"].as_str().unwrap()).collect();
    assert_eq!(said, ["201", "202", "203", "204"]);
    assert!(page(second[3]["id"].as_i64().unwrap()).await.is_empty());
}

#[tokio::test]
async fn an_attachment_is_marked_and_one_that_is_too_large_is_refused() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let uri = format!("/api/v1/threads/{thread}/messages");
    let res = post(&a, &uri, &token, &json!({"text": "", "attachment": "a".repeat(200_001)})).await;
    let (status, sentence) = refusal(res).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(sentence, "The attachment has 200001 characters; send at most 200000 at a time.");

    server.reply(Reply::Text("ok".into()));
    let res = post(&a, &uri, &token, &json!({"text": "read this", "attachment": "a list"})).await;
    let run = json(res).await["run"].as_i64().unwrap();
    run_once(&a, &token, run, &["done"]).await;
    let messages = json(get(&a, &uri, &token).await).await;
    assert_eq!(messages[0]["content"], "read this\n\n<outside source=\"attachment\">a list</outside>");
}

#[tokio::test]
async fn a_waiting_call_is_shown_in_full_and_decided_once() {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let token = token(&a, "alice").await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    let content = "long ".repeat(100);
    server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": content}))]));
    server.reply(Reply::Text("Written.".into()));
    let run = send(&a, &token, thread, "write it").await;

    let detail = run_once(&a, &token, run, &["waiting"]).await;
    let step = &detail["steps"][1];
    assert_eq!((&step["status"], &step["name"]), (&json!("waiting"), &json!("write_file")));
    assert_eq!(step["input"], json!({"path": "a.txt", "content": content}));
    assert_eq!((&step["duration_ms"], &step["ended_at"], &detail["reply"]), (&Value::Null, &Value::Null, &Value::Null));
    let asked = loop {
        let (name, data) = stream.next().await.unwrap();
        if name == "approval_needed" {
            break serde_json::from_str::<Value>(&data).unwrap();
        }
    };
    assert_eq!(asked["step"], step["id"]);
    assert_eq!(asked["line"], "write_file: a.txt");

    let uri = format!("/api/v1/steps/{}/decision", step["id"]);
    let res = post(&a, &uri, &token, &json!({"allow": false})).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let detail = run_once(&a, &token, run, &["done"]).await;
    assert_eq!(detail["reply"]["text"], "Written.");
    assert_eq!(detail["steps"][1]["output"], "The owner declined this call.");
    let res = post(&a, &uri, &token, &json!({"allow": true})).await;
    assert_eq!(refusal(res).await, (StatusCode::CONFLICT, "This run has already ended.".to_owned()));
}

#[tokio::test]
async fn a_cancelled_run_has_no_reply() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    server.reply(Reply::Slow(Duration::from_secs(60)));
    let run = send(&a, &token, thread, "hello").await;
    let res = post(&a, &format!("/api/v1/runs/{run}/cancel"), &token, &json!({})).await;
    assert_eq!(res.status(), StatusCode::NO_CONTENT);
    let detail = run_once(&a, &token, run, &["cancelled"]).await;
    assert_eq!(detail["reply"], Value::Null);
    assert!(detail["ended_at"].is_string());
}

#[tokio::test]
async fn a_stream_carries_only_its_thread_and_ends_when_the_server_stops() {
    let (a, server, token) = api_app().await;
    let (garden, kitchen) = (thread(&a, &token, "garden").await, thread(&a, &token, "kitchen").await);
    let mut stream = Stream::open(&a, &token, garden).await;
    server.reply(Reply::Text("Elsewhere.".into()));
    let elsewhere = send(&a, &token, kitchen, "one").await;
    run_once(&a, &token, elsewhere, &["done"]).await;
    server.reply(Reply::Text("Here.".into()));
    let here = send(&a, &token, garden, "two").await;
    for (_, data) in stream.until_ended().await {
        assert_eq!(data["run"], here);
    }

    let stopping = a.st.service.clone();
    tokio::spawn(async move { stopping.shutdown().await });
    assert_eq!(stream.next().await, None);
}

#[tokio::test]
async fn the_status_shows_no_key() {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.backends[0].api_key = Some(Secret::new("sk-very-secret"));
    })
    .await;
    let (alice, eve) = (token(&a, "alice").await, token(&a, "eve").await);
    let thread = thread(&a, &alice, "garden").await;
    let res = get(&a, &format!("/api/v1/status?thread={thread}"), &alice).await;
    let text = body(res).await;
    assert!(!text.contains("sk-very-secret"), "{text}");
    let status: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(status["backends"][0]["name"], "local");
    assert!(status["context_used"].as_u64().unwrap() > 0);
    let guest = json(get(&a, "/api/v1/status", &eve).await).await;
    assert_eq!(guest["shell"], json!({"available": false, "reason": "Commands are for the owner only."}));
}

#[tokio::test]
async fn one_address_has_a_limit_of_its_own_also_behind_a_trusted_proxy() {
    let cfg = OcConfig { trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()], ..OcConfig::default() };
    let a = app_with(cfg, |_| {}).await;
    let from = |address: &str| {
        let r = request("GET", "/api/v1/me", "").header("x-forwarded-for", address);
        a.send(r.body(Body::empty()).unwrap())
    };
    let mut answered = 0;
    let refused = loop {
        let res = from("192.0.2.1").await;
        if res.status() != StatusCode::UNAUTHORIZED {
            break res;
        }
        answered += 1;
        assert!(answered < 100, "there is no limit");
    };
    assert!(answered >= 30, "{answered}");
    let sentence = "Too many requests; wait a minute and try again.".to_owned();
    assert_eq!(refused.headers()[header::RETRY_AFTER], "1");
    assert_eq!(refusal(refused).await, (StatusCode::TOO_MANY_REQUESTS, sentence));
    assert_eq!(from("192.0.2.2").await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_question_about_a_task_says_who_asks_and_what_it_does() {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.tools.insert("task".into(), Permission::Ask);
    })
    .await;
    let token = token(&a, "alice").await;
    let thread = thread(&a, &token, "garden").await;
    let task = json!({"action": "add", "content": "Mail", "execution_mode": "autonomous_silent",
                      "ai_prompt": "Sum up the new mail.", "schedule_type": "daily", "at": "09:00"});
    server.reply(calls(&[("worker_delegation", json!({"objective": "Plan", "profile": "orchestrator"}))]));
    server.reply(Reply::Text("Asked.".into()));
    let run = send(&a, &token, thread, "go").await;
    run_once(&a, &token, run, &["done"]).await;
    server.reply(calls(&[("task", task.clone())]));
    a.st.service.resume().await.unwrap();

    let uri = format!("/api/v1/threads/{thread}/workers");
    let approval = loop {
        let workers = json(get(&a, &uri, &token).await).await;
        if workers[0]["approval"].is_object() {
            break workers[0]["approval"].clone();
        }
        assert_ne!(workers[0]["status"], "done", "{workers}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    assert_eq!(
        (&approval["input"], &approval["why"]),
        (
            &task,
            &json!(
                "A worker asks for this and not you. It adds a task that a worker with the profile \
                   full_worker does by itself, daily at 09:00."
            )
        )
    );

    // The chat then answers to the report of the worker, and asks for the same.
    let mut stream = Stream::open(&a, &token, thread).await;
    server.reply(Reply::Text("It is planned.".into()));
    server.reply(calls(&[("task", task)]));
    let uri = format!("/api/v1/steps/{}/decision", approval["step"]);
    assert_eq!(post(&a, &uri, &token, &json!({"allow": false})).await.status(), StatusCode::NO_CONTENT);
    let asked = loop {
        let (name, data) = stream.next().await.unwrap();
        if name == "approval_needed" {
            break serde_json::from_str::<Value>(&data).unwrap();
        }
    };
    let why = asked["why"].as_str().unwrap();
    assert!(why.starts_with("Work in the background has led to this and no message of yours. "), "{why}");
    let detail = run_once(&a, &token, asked["run"].as_i64().unwrap(), &["waiting"]).await;
    assert_eq!(detail["steps"][1]["why"], why);
    assert_eq!(detail["steps"][0]["why"], Value::Null);
}
