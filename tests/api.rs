#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::api::*;
use support::model_server::Reply;

#[tokio::test]
async fn a_token_can_send_a_message_and_follow_the_reply() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    server.reply(Reply::Text("Two things are due.".into()));

    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "what is due?"})).await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let run = json(res).await["run"].as_i64().unwrap();

    let events = stream.until_ended().await;
    for (name, data) in &events {
        assert_eq!(data["type"], **name);
        assert_eq!((data["thread"].as_i64(), data["run"].as_i64()), (Some(thread), Some(run)));
    }
    assert_eq!((events[0].0.as_str(), events[1].0.as_str()), ("queued", "started"));
    let deltas: String = events.iter().filter_map(|(_, data)| data["text"].as_str()).collect();
    assert_eq!(deltas, "Two things are due.");
    let reply = &events.iter().find(|(name, _)| name == "reply").unwrap().1;
    assert_eq!(reply["markdown"], "Two things are due.");
    assert_eq!(events.last().unwrap().1["status"], "done");

    let detail = json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await;
    assert_eq!((&detail["status"], &detail["thread"]), (&json!("done"), &json!(thread)));
    assert_eq!(
        detail["reply"],
        json!({"message": reply["message"], "text": "Two things are due.", "continues": false})
    );
    let step = &detail["steps"][0];
    assert_eq!((&step["kind"], &step["status"], &step["backend"]), (&json!("model"), &json!("done"), &json!("local")));
    assert!(step["duration_ms"].as_i64().unwrap() >= 0);

    let messages = json(get(&a, &format!("/api/v1/threads/{thread}/messages"), &token).await).await;
    let said: Vec<(&Value, &Value)> =
        messages.as_array().unwrap().iter().map(|m| (&m["role"], &m["content"])).collect();
    assert_eq!(said, [(&json!("user"), &json!("what is due?")), (&json!("assistant"), &json!("Two things are due."))]);
}

#[tokio::test]
async fn a_thread_of_another_user_is_not_found() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "/status"})).await;
    assert_eq!(res.status(), StatusCode::OK);
    server.reply(Reply::Text("ok".into()));
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "hello"})).await;
    let run = json(res).await["run"].as_i64().unwrap();
    let other = support::api::token(&a, "eve").await;
    let step = loop {
        let detail = json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await;
        if detail["status"] == "done" {
            break detail["steps"][0]["id"].as_i64().unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };

    let uris = [
        format!("/api/v1/threads/{thread}/messages"),
        format!("/api/v1/threads/{thread}/events"),
        format!("/api/v1/runs/{run}"),
        format!("/api/v1/status?thread={thread}"),
    ];
    let mut answers = Vec::new();
    for uri in uris {
        answers.push(refusal(get(&a, &uri, &other).await).await);
    }
    let writes = [
        (format!("/api/v1/threads/{thread}/messages"), json!({"text": "hello"})),
        (format!("/api/v1/runs/{run}/cancel"), json!({})),
        (format!("/api/v1/steps/{step}/decision"), json!({"allow": true})),
    ];
    for (uri, body) in writes {
        answers.push(refusal(post(&a, &uri, &other, &body).await).await);
    }
    for answer in answers {
        assert_eq!(answer, (StatusCode::NOT_FOUND, "Not found.".to_owned()));
    }
    assert_eq!(json(get(&a, "/api/v1/threads", &other).await).await, json!([]));
}

#[tokio::test]
async fn a_reader_that_falls_behind_is_told_to_resync() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    // Far more pieces than a reader may fall behind.
    server.reply(Reply::Text("word ".repeat(2000)));
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "go"})).await;
    let run = json(res).await["run"].as_i64().unwrap();
    loop {
        if json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await["status"] == "done" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    assert_eq!(stream.next().await.unwrap().0, "resync");
    let events = stream.until_ended().await;
    assert_eq!(events.last().unwrap().1["status"], "done");
}

#[tokio::test]
async fn every_route_is_in_the_openapi_document() {
    let (a, _server, token) = api_app().await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    let mut routes = Vec::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        routes.extend(item.as_object().unwrap().keys().map(|method| format!("{} {path}", method.to_uppercase())));
    }
    routes.sort();
    assert_eq!(
        routes,
        [
            "GET /api/v1/me",
            "GET /api/v1/openapi.json",
            "GET /api/v1/runs/{id}",
            "GET /api/v1/status",
            "GET /api/v1/threads",
            "GET /api/v1/threads/latest",
            "GET /api/v1/threads/{id}/events",
            "GET /api/v1/threads/{id}/messages",
            "POST /api/v1/runs/{id}/cancel",
            "POST /api/v1/steps/{id}/decision",
            "POST /api/v1/threads",
            "POST /api/v1/threads/{id}/messages",
        ]
    );
}

#[tokio::test]
async fn without_a_token_the_answer_is_401_json() {
    let (a, _server, token) = api_app().await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    for (path, item) in spec["paths"].as_object().unwrap() {
        let uri = path.replace("{id}", "1");
        for method in item.as_object().unwrap().keys() {
            for bad in ["", "kuang_nonsense.token"] {
                let r = request(&method.to_uppercase(), &uri, bad)
                    .header(axum::http::header::ACCEPT, "text/html")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap();
                let answer = refusal(a.send(r).await).await;
                assert_eq!(answer, (StatusCode::UNAUTHORIZED, "Sign in first.".to_owned()), "{method} {path}");
            }
        }
    }
}

#[tokio::test]
async fn an_empty_message_is_refused() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "  "})).await;
    assert_eq!(refusal(res).await, (StatusCode::UNPROCESSABLE_ENTITY, "Write a message first.".to_owned()));
    assert!(server.requests().is_empty());
}
