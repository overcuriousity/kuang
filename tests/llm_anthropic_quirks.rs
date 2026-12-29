#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::config::Provider;
use kuang::llm::{Anthropic, Backend, Completion, Finish, LlmError, Request, Timeouts};
use kuang::store::{Message, Role};
use oc_kit::config::Secret;
use serde_json::{Value, json};
use support::llm::{calling, config, message, result, tool};
use support::model_server::{ModelServer, Reply};
use url::Url;

const KEY: &str = "sk-ant-very-secret-1234567890";

async fn ask(url: Url, messages: &[Message]) -> (Result<Completion, LlmError>, String) {
    let mut settings = config("claude", Provider::Anthropic, url);
    settings.api_key = Some(Secret::new(KEY));
    let tools = [tool("read_file")];
    let request = Request { system: "", messages, tools: &tools, max_tokens: 100, schema: None };
    let mut shown = String::new();
    let result = Backend::new(&settings).unwrap().complete(&request, &mut |d: &str| shown.push_str(d)).await;
    (result, shown)
}

async fn hello(server: &ModelServer) -> Result<Completion, LlmError> {
    ask(server.url(), &[message(Role::User, "Hello")]).await.0
}

fn events(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\r\n\r\n")).collect()
}

fn stopping(reason: &str) -> String {
    events(&[
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Half"}}),
        json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ])
}

async fn answer_to(status: u16, body: String) -> Result<Completion, LlmError> {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Status(status, body));
    hello(&server).await
}

#[tokio::test]
async fn text_calls_and_usage_are_read_from_the_stream() {
    let server = ModelServer::anthropic().await;
    let calls = vec![("read_file".into(), r#"{"path":"a.txt"}"#.into()), ("read_file".into(), String::new())];
    server.reply(Reply::Calls(Some("Grüße, ich lese.".into()), calls));
    let (result, shown) = ask(server.url(), &[message(Role::User, "Hello")]).await;
    let completion = result.unwrap();
    assert_eq!(completion.content, "Grüße, ich lese.");
    assert_eq!(shown, completion.content);
    assert_eq!(completion.finish, Finish::ToolCalls);
    let calls: Vec<_> = completion.calls.iter().map(|c| (c.id.as_str(), c.arguments.as_str())).collect();
    assert_eq!(calls, [("toolu_0", r#"{"path":"a.txt"}"#), ("toolu_1", "{}")]);
    // Cached input counts too.
    assert_eq!((completion.usage.input, completion.usage.output), (11, 7));
}

#[tokio::test]
async fn the_key_and_version_travel_as_headers_and_no_sampling_is_asked_for() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    hello(&server).await.unwrap();
    let (path, headers) = server.seen().remove(0);
    assert_eq!(path, "/v1/messages");
    assert_eq!(headers["x-api-key"], KEY);
    assert_eq!(headers["anthropic-version"], "2026-10-21");
    assert!(!headers.contains_key("authorization"));
    let body = server.requests().remove(0);
    for absent in ["system", "temperature", "top_p", "thinking", "tool_choice"] {
        assert_eq!(body.get(absent), None, "{absent}");
    }
}

#[tokio::test]
async fn a_base_url_with_the_version_does_not_get_it_twice() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let url = server.url().join("v1/").unwrap();
    ask(url, &[message(Role::User, "Hello")]).await.0.unwrap();
    assert_eq!(server.seen()[0].0, "/v1/messages");
}

#[tokio::test]
async fn history_from_another_backend_is_made_acceptable() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let mut call = calling("", &["functions.read:0"]);
    call.tool_calls[0].arguments = "[1".into();
    let history =
        [message(Role::User, "Read."), call, result("functions.read:0", ""), message(Role::User, "And then?")];
    ask(server.url(), &history).await.0.unwrap();
    let messages = server.requests()[0]["messages"].clone();
    assert_eq!(
        messages[1]["content"],
        json!([{"type": "tool_use", "id": "functions_read_0", "name": "read_file", "input": {}}])
    );
    assert_eq!(messages[2]["content"][0]["tool_use_id"], "functions_read_0");
    assert_eq!(messages[2]["content"][1]["text"], "And then?");
}

#[tokio::test]
async fn an_answer_that_is_not_complete_does_not_look_finished() {
    for reason in ["max_tokens", "model_context_window_exceeded"] {
        assert_eq!(answer_to(200, stopping(reason)).await.unwrap().finish, Finish::Length, "{reason}");
    }
    assert_eq!(answer_to(200, stopping("stop_sequence")).await.unwrap().finish, Finish::Stop);
    let declined = "The model declined to answer. Rephrase the request or use another model.";
    assert_eq!(answer_to(200, stopping("refusal")).await, Err(LlmError::BadResponse(declined.into())));
    let early = "The model server stopped the answer early with the reason pause_turn. Try again.";
    assert_eq!(answer_to(200, stopping("pause_turn")).await, Err(LlmError::BadResponse(early.into())));
}

#[tokio::test]
async fn a_stream_without_a_stop_reason_is_an_error() {
    let body = events(&[json!({"type": "message_start", "message": {}}), json!({"type": "message_stop"})]);
    assert!(matches!(answer_to(200, body).await, Err(LlmError::BadResponse(_))));
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Cut(200));
    assert!(matches!(hello(&server).await, Err(LlmError::BadResponse(_))));
}

#[tokio::test]
async fn an_error_inside_a_stream_says_what_kind_it_is() {
    let failing =
        |kind: &str, text: &str| events(&[json!({"type": "error", "error": {"type": kind, "message": text}})]);
    assert_eq!(answer_to(200, failing("overloaded_error", "Overloaded")).await, Err(LlmError::Status(529)));
    let busy = answer_to(200, failing("rate_limit_error", "Slow down")).await;
    assert_eq!(busy, Err(LlmError::RateLimited { retry_after: None }));
    let full = answer_to(200, failing("invalid_request_error", "prompt is too long")).await;
    assert_eq!(full, Err(LlmError::ContextTooLarge));
    let other = answer_to(200, failing("invalid_request_error", &format!("bad {KEY}"))).await;
    let sentence = "The model server reported an error: bad [API-KEY-REDACTED].";
    assert_eq!(other, Err(LlmError::BadResponse(sentence.into())));
}

#[tokio::test]
async fn silence_counts_only_once_content_has_arrived() {
    let idle = Duration::from_millis(200);
    let timeouts = Timeouts { connect: Duration::from_secs(5), idle, total: Duration::from_secs(5) };
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Hold(idle * 3));
    server.reply(Reply::Stall(idle * 3));
    let settings = config("claude", Provider::Anthropic, server.url());
    let backend = Backend::Anthropic(Anthropic::with_timeouts(&settings, timeouts).unwrap());
    let messages = [message(Role::User, "Hello")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let held = backend.complete(&request, &mut |_| {}).await;
    assert_eq!(held.unwrap().content, "ok");
    assert_eq!(backend.complete(&request, &mut |_| {}).await, Err(LlmError::TimedOut));
}

#[tokio::test]
async fn an_id_used_again_is_renamed_together_with_its_result() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let history = [
        message(Role::User, "Read."),
        calling("", &["call_0"]),
        result("call_0", "one"),
        calling("", &["call_0", "a.b", "a_b"]),
        result("a_b", "under"),
        result("call_0", "two"),
        result("a.b", "dot"),
    ];
    ask(server.url(), &history).await.0.unwrap();
    let messages = server.requests()[0]["messages"].clone();
    let pairs = |message: &Value, key: &str, other: &str| -> Vec<(String, Value)> {
        let blocks = message["content"].as_array().unwrap().iter();
        blocks.map(|b| (b[key].as_str().unwrap().to_owned(), b[other].clone())).collect()
    };
    assert_eq!(pairs(&messages[1], "id", "type")[0].0, "call_0");
    assert_eq!(pairs(&messages[2], "tool_use_id", "content"), [("call_0".to_owned(), json!("one"))]);
    let uses: Vec<_> = pairs(&messages[3], "id", "type").into_iter().map(|p| p.0).collect();
    assert_eq!(uses, ["call_0_2", "a_b", "a_b_2"]);
    let results = pairs(&messages[4], "tool_use_id", "content");
    let expected = [("a_b_2", "under"), ("call_0_2", "two"), ("a_b", "dot")];
    assert_eq!(results, expected.map(|(id, content)| (id.to_owned(), json!(content))));
}

#[tokio::test]
async fn a_blank_newest_message_still_leaves_the_user_to_be_answered() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let history = [message(Role::User, "Hello"), message(Role::Assistant, "Hi."), message(Role::User, " \n")];
    ask(server.url(), &history).await.0.unwrap();
    let messages = server.requests()[0]["messages"].clone();
    assert_eq!(messages.as_array().unwrap().len(), 3);
    assert_eq!(messages[2], json!({"role": "user", "content": [{"type": "text", "text": "Continue."}]}));
}

#[tokio::test]
async fn refused_requests_are_told_apart() {
    let body = |kind: &str| json!({"type": "error", "error": {"type": kind, "message": "no"}}).to_string();
    assert_eq!(answer_to(401, body("authentication_error")).await, Err(LlmError::Unauthorized));
    assert_eq!(answer_to(413, body("request_too_large")).await, Err(LlmError::ContextTooLarge));
    assert_eq!(answer_to(529, body("overloaded_error")).await, Err(LlmError::Status(529)));
    assert_eq!(answer_to(400, body("invalid_request_error")).await, Err(LlmError::Status(400)));
}
