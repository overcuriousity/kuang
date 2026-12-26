//! Backends and histories for the tests that talk to the stand-in model server.

use std::sync::Arc;

use kuang::config::{BackendConfig, Provider};
use kuang::llm::NamedBackend;
use kuang::store::{Message, Role, ToolCall};
use kuang::tools::defs::ToolDef;
use serde_json::json;
use time::OffsetDateTime;
use url::Url;

pub fn config(name: &str, provider: Provider, url: Url) -> BackendConfig {
    BackendConfig {
        name: name.into(),
        provider,
        base_url: Some(url),
        api_key: None,
        model: "m".into(),
        context_size: 32768,
        max_tokens: 4096,
        reasoning: false,
    }
}

pub fn backend(name: &str, provider: Provider, url: Url) -> Arc<NamedBackend> {
    Arc::new(NamedBackend::new(&config(name, provider, url)).unwrap())
}

/// An address where nothing listens.
pub fn nowhere() -> Url {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}/v1", listener.local_addr().unwrap()).parse().unwrap()
}

pub fn message(role: Role, content: &str) -> Message {
    Message {
        id: 1,
        thread_id: 1,
        run_id: 1,
        role,
        content: content.into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

pub fn calling(content: &str, ids: &[&str]) -> Message {
    let call = |id: &&str| ToolCall { id: (*id).into(), name: "read_file".into(), arguments: r#"{"path":"a"}"#.into() };
    Message { tool_calls: ids.iter().map(call).collect(), ..message(Role::Assistant, content) }
}

pub fn result(id: &str, content: &str) -> Message {
    Message { call_id: Some(id.into()), ..message(Role::Tool, content) }
}

pub fn tool(name: &str) -> ToolDef {
    ToolDef {
        name: name.into(),
        description: "A tool.".into(),
        parameters: json!({"type": "object"}),
        read_only: true,
        outside: false,
    }
}
