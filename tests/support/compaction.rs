//! Conversations that are too long for their model.

use kuang::store::{Conversation, RunStatus};
use serde_json::Value;

use super::engine::{Fixture, engine_with};
use super::model_server::Reply;

const MAX_TOKENS: u32 = 500;

/// An engine that keeps the last two messages and whose model has `room` tokens for the conversation.
pub async fn engine(room: u32) -> Fixture {
    let mut f = engine_with(|s| {
        s.context.keep_recent = 2;
        s.backends[0].max_tokens = MAX_TOKENS;
    })
    .await;
    let empty = Conversation { user: "alice".into(), summary: None, messages: Vec::new() };
    let empty = f.engine.context_used(f.thread, &empty).await.unwrap();
    f.restart(|s| s.backends[0].context_size = empty + MAX_TOKENS + room);
    f
}

pub async fn turn(f: &Fixture, question: &str, answer: &str) {
    f.server.reply(Reply::Text(answer.into()));
    assert_eq!(f.ask(question).await.status, RunStatus::Done);
}

/// The size of what the model is sent for one more question, by the estimate of three bytes for a token.
pub async fn sent_for(f: &Fixture, question: &str) -> usize {
    turn(f, question, "Yes.").await;
    let request = f.server.requests().pop().unwrap();
    let bytes = |text: &Value| text.as_str().map_or(0, str::len);
    let messages = request["messages"].as_array().unwrap().iter().map(|m| bytes(&m["content"]));
    let tools = request["tools"].as_array().unwrap().iter().map(|t| {
        let t = &t["function"];
        bytes(&t["name"]) + bytes(&t["description"]) + t["parameters"].to_string().len()
    });
    messages.chain(tools).sum::<usize>().div_ceil(3)
}

/// A text of about this many tokens that begins with `start`.
pub fn long(start: &str, tokens: usize) -> String {
    format!("{start} {}", "ab ".repeat(tokens))
}

pub fn is_summary(request: &Value) -> bool {
    request.get("tools").is_none()
}

pub fn prompt(request: &Value) -> &str {
    let prompt = request["messages"][0]["content"].as_str().unwrap();
    prompt.split("--- conversation history ---").nth(1).unwrap()
}

pub async fn conversation(f: &Fixture) -> Conversation {
    f.store.store.thread_context(f.thread).await.unwrap()
}

/// Every message of the thread with whether it is archived.
pub async fn all(f: &Fixture) -> Vec<(String, bool)> {
    let query = "SELECT content, archived_at IS NOT NULL FROM messages ORDER BY id";
    sqlx::query_as(query).fetch_all(&f.store.pool).await.unwrap()
}
