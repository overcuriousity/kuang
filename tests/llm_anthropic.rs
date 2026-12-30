#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::config::Provider;
use kuang::llm::Request;
use kuang::store::{Message, Role};
use serde_json::{Value, json};
use support::llm::{backend, calling, message, picture, result, seeing, tool};
use support::model_server::{ModelServer, Reply};

/// What the server received for this history.
async fn sent(messages: &[Message]) -> Value {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let tools = [tool("read_file"), tool("shell")];
    let request = Request { system: "Be brief.", messages, tools: &tools, max_tokens: 100, schema: None };
    let named = backend("claude", Provider::Anthropic, server.url());
    named.backend.complete(&request, &mut |_| {}).await.unwrap();
    server.requests().remove(0)
}

#[tokio::test]
async fn a_tool_result_becomes_a_user_block() {
    let history = [
        message(Role::User, "Read both."),
        calling("Reading.", &["toolu_1", "toolu_2"]),
        result("toolu_1", "one"),
        result("toolu_2", "two"),
    ];
    let messages = sent(&history).await["messages"].clone();
    assert_eq!(
        messages[1],
        json!({"role": "assistant", "content": [
            {"type": "text", "text": "Reading."},
            {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "a"}},
            {"type": "tool_use", "id": "toolu_2", "name": "read_file", "input": {"path": "a"}},
        ]})
    );
    assert_eq!(
        messages[2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "one"},
            {"type": "tool_result", "tool_use_id": "toolu_2", "content": "two", "cache_control": {"type": "ephemeral"}},
        ]})
    );
    assert_eq!(messages.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn neighbouring_user_messages_are_merged() {
    let history = [message(Role::Assistant, "Earlier."), message(Role::User, "One."), message(Role::User, "Two.")];
    let messages = sent(&history).await["messages"].clone();
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[2]["content"],
        json!([
            {"type": "text", "text": "One."},
            {"type": "text", "text": "Two.", "cache_control": {"type": "ephemeral"}},
        ])
    );
    assert_eq!(messages.as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn the_system_prompt_and_tools_are_marked_for_caching() {
    let body = sent(&[message(Role::User, "Hello")]).await;
    let mark = json!({"type": "ephemeral"});
    assert_eq!(body["system"], json!([{"type": "text", "text": "Be brief.", "cache_control": mark}]));
    assert_eq!(body["tools"][0].get("cache_control"), None);
    assert_eq!(body["tools"][1]["cache_control"], mark);
    assert_eq!(body["tools"][1]["input_schema"], json!({"type": "object"}));
    assert_eq!(body["max_tokens"], 100);
    assert_eq!(body["stream"], true);
}

#[tokio::test]
async fn only_the_end_of_the_conversation_is_marked_and_never_an_empty_block() {
    let marked = |body: &Value| -> Vec<(usize, usize)> {
        let messages = body["messages"].as_array().unwrap().iter().enumerate();
        let blocks = messages.flat_map(|(m, message)| {
            message["content"].as_array().unwrap().iter().enumerate().map(move |(b, block)| ((m, b), block))
        });
        blocks.filter(|(_, block)| block.get("cache_control").is_some()).map(|(at, _)| at).collect()
    };
    let read = || [message(Role::User, "Read both."), calling("", &["toolu_1", "toolu_2"])];

    let mut history = read().to_vec();
    history.extend([result("toolu_1", "one"), result("toolu_2", "")]);
    let body = sent(&history).await;
    assert_eq!(marked(&body), [(2, 0)]);
    // The API takes four marks at most.
    assert_eq!(body.to_string().matches("cache_control").count(), 3);

    let mut history = read().to_vec();
    history.extend([result("toolu_1", ""), result("toolu_2", " ")]);
    assert_eq!(marked(&sent(&history).await), []);
}

#[tokio::test]
async fn a_question_that_is_asked_once_is_not_marked() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let messages = [message(Role::User, "Summarise this.")];
    let request = Request { system: "", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let named = backend("claude", Provider::Anthropic, server.url());
    named.backend.complete(&request, &mut |_| {}).await.unwrap();
    assert!(!server.requests()[0].to_string().contains("cache_control"));
}

#[tokio::test]
async fn an_image_is_a_block_before_the_text() {
    let server = ModelServer::anthropic().await;
    server.reply(Reply::Text("ok".into()));
    let mut messages = [message(Role::User, "What is this?")];
    messages[0].images.push(picture("photo.png"));
    let request = Request { system: "Be brief.", messages: &messages, tools: &[], max_tokens: 100, schema: None };
    let named = seeing("claude", Provider::Anthropic, server.url());
    named.backend.complete(&request, &mut |_| {}).await.unwrap();
    assert_eq!(
        server.requests()[0]["messages"][0]["content"],
        json!([
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "YWJj"}},
            {"type": "text", "text": "What is this?\n\n[image photo.png, saved as inbox/photo.png]",
             "cache_control": {"type": "ephemeral"}},
        ])
    );
}
