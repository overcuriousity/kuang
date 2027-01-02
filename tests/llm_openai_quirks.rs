#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use kuang::config::{BackendConfig, Provider};
use kuang::llm::{Backend, Completion, Finish, LlmError, OpenAi, Request};
use kuang::store::{Message, Role, ToolCall};
use kuang::tools::defs::ToolDef;
use oc_kit::config::Secret;
use serde_json::{Value, json};
use support::model_server::{ModelServer, Reply};
use time::OffsetDateTime;
use url::Url;

const KEY: &str = "sk-very-secret-1234567890";

fn config(url: Url) -> BackendConfig {
    BackendConfig {
        name: "local".into(),
        provider: Provider::Openai,
        base_url: Some(url),
        api_key: Some(Secret::new(KEY)),
        model: "m".into(),
        context_size: 32768,
        max_tokens: 4096,
        reasoning: false,
        images: false,
        allowance: None,
    }
}

async fn complete(backend: &BackendConfig, req: &Request<'_>) -> Result<Completion, LlmError> {
    Backend::OpenAi(OpenAi::new(backend).unwrap()).complete(req, &mut |_| {}).await
}

const EMPTY: Request<'static> = Request { system: "", messages: &[], tools: &[], max_tokens: 9, schema: None };

async fn answer_to(body: impl Into<String>) -> Result<Completion, LlmError> {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(200, body.into()));
    complete(&config(server.url()), &EMPTY).await
}

fn events(choices: &[Value]) -> String {
    let mut body: String = choices.iter().map(|c| format!("data: {}\r\n\r\n", json!({"choices": [c]}))).collect();
    body.push_str("data: [DONE]");
    body
}

fn calls(entries: Value) -> Value {
    json!({"delta": {"tool_calls": entries}})
}

fn named(completion: &Completion) -> Vec<(&str, &str)> {
    completion.calls.iter().map(|c| (c.name.as_str(), c.arguments.as_str())).collect()
}

#[tokio::test]
async fn whole_calls_without_index_or_id_stay_apart_and_get_ids() {
    let one = calls(json!([{"function": {"name": "read_file", "arguments": {"path": "a"}}}]));
    let two = calls(json!([{"function": {"name": "read_file", "arguments": "{\"path\":\"b\"}"}}]));
    let completion = answer_to(events(&[one, two, json!({"delta": {}, "finish_reason": "stop"})])).await.unwrap();
    assert_eq!(named(&completion), [("read_file", r#"{"path":"a"}"#), ("read_file", r#"{"path":"b"}"#)]);
    assert!(completion.calls.iter().all(|c| !c.id.is_empty()));
    assert_ne!(completion.calls[0].id, completion.calls[1].id);
    assert_eq!(completion.finish, Finish::ToolCalls);
}

#[tokio::test]
async fn pieces_without_index_are_joined_by_position() {
    let start = calls(json!([{"function": {"name": "a", "arguments": "{\"x\":"}},
        {"function": {"name": "b", "arguments": "{\"y\":"}}]));
    let rest = calls(json!([{"function": {"arguments": "1}"}}, {"function": {"arguments": "2}"}}]));
    let tail = calls(json!([{"function": {"name": "c", "arguments": "{\"z\""}}]));
    let end = calls(json!([{"function": {"arguments": ":3}"}}]));
    let completion = answer_to(events(&[start, rest, tail, end])).await.unwrap();
    assert_eq!(named(&completion), [("a", r#"{"x":1}"#), ("b", r#"{"y":2}"#), ("c", r#"{"z":3}"#)]);
}

#[tokio::test]
async fn calls_that_share_an_index_but_not_an_id_stay_apart() {
    let one = calls(json!([{"index": 0, "id": "1", "function": {"name": "a", "arguments": "{}"}}]));
    let two = calls(json!([{"index": 0, "id": "2", "function": {"name": "b", "arguments": "{}"}}]));
    let completion = answer_to(events(&[one, two])).await.unwrap();
    assert_eq!(named(&completion), [("a", "{}"), ("b", "{}")]);
}

#[tokio::test]
async fn calls_that_share_an_index_without_ids_but_not_a_name_stay_apart() {
    let one = calls(json!([{"index": 0, "function": {"name": "a", "arguments": "{}"}}]));
    let two = calls(json!([{"index": 0, "function": {"name": "b", "arguments": "{\"x\":"}}]));
    let rest = calls(json!([{"index": 0, "function": {"arguments": "1}"}}]));
    let completion = answer_to(events(&[one, two, rest])).await.unwrap();
    assert_eq!(named(&completion), [("a", "{}"), ("b", r#"{"x":1}"#)]);
}

fn ended(reason: Value) -> String {
    events(&[json!({"delta": {"content": "x"}, "finish_reason": reason})])
}

#[tokio::test]
async fn known_finish_reasons_are_understood() {
    for (reason, finish) in [
        (json!(null), Finish::Stop),
        (json!(""), Finish::Stop),
        (json!("eos"), Finish::Stop),
        (json!("eos_token"), Finish::Stop),
        (json!("STOP"), Finish::Stop),
        (json!("end_turn"), Finish::Stop),
        (json!("function_call"), Finish::Stop),
        (json!("max_tokens"), Finish::Length),
    ] {
        assert_eq!(answer_to(ended(reason.clone())).await.unwrap().finish, finish, "{reason}");
    }
}

#[tokio::test]
async fn an_unknown_finish_reason_is_not_a_complete_answer() {
    for reason in ["content_filter", "error"] {
        let sentence = format!("The model server stopped the answer early with the reason {reason}. Try again.");
        assert_eq!(answer_to(ended(json!(reason))).await, Err(LlmError::BadResponse(sentence)));
    }
}

#[tokio::test]
async fn an_empty_finish_reason_does_not_complete_a_stream() {
    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Half\"},\"finish_reason\":\"\"}]}\n\n";
    assert!(matches!(answer_to(body).await, Err(LlmError::BadResponse(_))));
}

#[tokio::test]
async fn the_model_server_refuses_a_history_that_real_servers_refuse() {
    let call = |id: &str| ToolCall { id: id.into(), name: "read_file".into(), arguments: "{}".into() };
    let asked = |ids: &[&str]| message(Role::Assistant, "", ids.iter().map(|id| call(id)).collect(), None);
    let result = |id| message(Role::Tool, "r", Vec::new(), Some(id));
    let user = || message(Role::User, "u", Vec::new(), None);
    for (history, accepted) in [
        (vec![asked(&["a", "b"]), result("b"), result("a"), user()], true),
        (vec![asked(&["a"])], false),
        (vec![asked(&["a", "b"]), result("a")], false),
        (vec![asked(&["a"]), user(), result("a")], false),
        (vec![asked(&["a"]), result("z")], false),
        (vec![user(), result("a")], false),
    ] {
        let server = ModelServer::start().await;
        server.reply(Reply::Text("ok".into()));
        let request = Request { system: "", messages: &history, tools: &[], max_tokens: 9, schema: None };
        let result = complete(&config(server.url()), &request).await;
        match result {
            Ok(_) => assert!(accepted, "{history:?}"),
            Err(e) => assert_eq!((e, accepted), (LlmError::Status(400), false), "{history:?}"),
        }
    }
}

#[tokio::test]
async fn text_may_come_before_the_calls() {
    let server = ModelServer::start().await;
    server.reply(Reply::Calls(Some("Let me look.".into()), vec![("read_file".into(), "{}".into())]));
    let completion = complete(&config(server.url()), &EMPTY).await.unwrap();
    assert_eq!(completion.content, "Let me look.");
    assert_eq!(named(&completion), [("read_file", "{}")]);
}

#[tokio::test]
async fn a_cut_off_answer_reports_its_length_limit() {
    let server = ModelServer::start().await;
    server.reply(Reply::Truncated("Half".into()));
    server.reply(Reply::Empty);
    let completion = complete(&config(server.url()), &EMPTY).await.unwrap();
    assert_eq!((completion.content.as_str(), completion.finish), ("Half", Finish::Length));
    assert_eq!(complete(&config(server.url()), &EMPTY).await.unwrap().content, "");
}

#[tokio::test]
async fn an_error_inside_a_stream_is_not_an_answer() {
    let full = "data: {\"error\":{\"message\":\"the request exceeds the available context size\"}}\n\n";
    assert_eq!(answer_to(full).await, Err(LlmError::ContextTooLarge));
    let echo = format!("data: {{\"choices\":[]}}\n\nerror: {{\"message\":\"bad\\n\\t  key {KEY}\"}}\n\n");
    let error = answer_to(echo).await.unwrap_err();
    assert_eq!(error.to_string(), "The model server reported an error: bad key [API-KEY-REDACTED].");
}

#[tokio::test]
async fn a_page_that_is_no_answer_is_refused() {
    assert!(matches!(answer_to("<html>hello</html>").await, Err(LlmError::BadResponse(_))));
    assert!(matches!(answer_to("{}").await, Err(LlmError::BadResponse(_))));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn an_echoed_key_reaches_neither_the_error_nor_the_log() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt().with_writer(move || writer.clone()).finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let server = ModelServer::start().await;
    server.reply(Reply::Status(401, format!(r#"{{"error":"wrong key {KEY}"}}"#)));
    server.reply(Reply::Status(500, format!("{}{KEY}", "x".repeat(1990))));
    let first = complete(&config(server.url()), &EMPTY).await.unwrap_err();
    let second = complete(&config(server.url()), &EMPTY).await.unwrap_err();
    assert_eq!((&first, &second), (&LlmError::Unauthorized, &LlmError::Status(500)));
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("wrong key [API-KEY-REDACTED]"), "{text}");
    assert!(!text.contains("sk-very"), "{text}");
}

#[tokio::test]
async fn a_rate_limit_carries_the_wait_the_server_asks_for() {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(429, "7".into()));
    let error = complete(&config(server.url()), &EMPTY).await.unwrap_err();
    assert_eq!(error, LlmError::RateLimited { retry_after: Some(Duration::from_secs(7)) });
}

#[tokio::test]
async fn a_server_that_is_down_is_unreachable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap()).parse().unwrap();
    drop(listener);
    assert_eq!(complete(&config(url), &EMPTY).await, Err(LlmError::Unreachable));
}

#[tokio::test]
async fn a_redirect_is_not_followed_and_the_key_is_sent_only_to_the_server() {
    let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let record = seen.clone();
    let app = Router::new().fallback(move |uri: axum::http::Uri, headers: HeaderMap| async move {
        let key = headers[header::AUTHORIZATION].to_str().unwrap().to_owned();
        record.lock().unwrap().push((uri.path().to_owned(), key));
        (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/elsewhere")])
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap()).parse().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert_eq!(complete(&config(url), &EMPTY).await, Err(LlmError::Status(307)));
    let seen = seen.lock().unwrap();
    assert_eq!(*seen, [("/v1/chat/completions".to_owned(), format!("Bearer {KEY}"))]);
}

fn message(role: Role, content: &str, tool_calls: Vec<ToolCall>, call_id: Option<&str>) -> Message {
    Message {
        id: 1,
        thread_id: 1,
        run_id: 1,
        role,
        content: content.into(),
        tool_calls,
        call_id: call_id.map(str::to_owned),
        hidden: false,
        outside: false,
        correction: false,
        images: Vec::new(),
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

#[tokio::test]
async fn history_and_tools_are_sent_in_the_openai_shape() {
    let server = ModelServer::start().await;
    server.reply(Reply::Text("ok".into()));
    let broken = ToolCall { id: "c1".into(), name: "read_file".into(), arguments: "{\"path\"".into() };
    let messages =
        [message(Role::Assistant, "", vec![broken], None), message(Role::Tool, "no such file", Vec::new(), Some("c1"))];
    let tools = [ToolDef {
        name: "read_file".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object"}),
        read_only: true,
        repeatable: true,
        outside: false,
    }];
    let mut backend = config(server.url());
    backend.reasoning = true;
    let request = Request { system: "", messages: &messages, tools: &tools, max_tokens: 9, schema: None };
    complete(&backend, &request).await.unwrap();
    let sent = &server.requests()[0];
    assert_eq!(sent["max_completion_tokens"], 9);
    assert_eq!(sent.get("max_tokens"), None);
    assert_eq!(
        sent["messages"],
        json!([
            {"role": "assistant", "content": "", "tool_calls":
                [{"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "no such file"},
        ])
    );
    assert_eq!(
        sent["tools"],
        json!([{"type": "function", "function":
            {"name": "read_file", "description": "Read a file.", "parameters": {"type": "object"}}}])
    );
}

#[tokio::test]
async fn a_model_server_is_not_asked_to_compress_its_answer() {
    let server = ModelServer::start().await;
    server.reply(Reply::Text("ok".into()));
    complete(&config(server.url()), &EMPTY).await.unwrap();
    assert!(!server.seen()[0].1.contains_key(header::ACCEPT_ENCODING));
}

#[tokio::test]
async fn neighbouring_user_messages_are_sent_as_one() {
    let server = ModelServer::start().await;
    server.reply(Reply::Text("ok".into()));
    let user = |text: &str| message(Role::User, text, Vec::new(), None);
    let answer = message(Role::Assistant, "yes", Vec::new(), None);
    let messages = [user("one"), user("two"), answer, user("three")];
    complete(&config(server.url()), &Request { messages: &messages, ..EMPTY }).await.unwrap();
    let sent = &server.requests()[0]["messages"];
    assert_eq!(
        *sent,
        json!([
            {"role": "user", "content": "one\n\ntwo"},
            {"role": "assistant", "content": "yes"},
            {"role": "user", "content": "three"},
        ])
    );
}
