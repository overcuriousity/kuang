use serde_json::{Value, json};

pub const TOOL_NAMES: [&str; 7] =
    ["execute_shell", "read_file", "write_file", "search_web", "fetch_url", WORKER_DELEGATION, "task"];
pub(crate) const WORKER_DELEGATION: &str = "worker_delegation";

#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
    pub read_only: bool,
    /// The result can hold content that did not come from the user; `ToolOutput` says whether it does.
    pub outside: bool,
}

/// Every tool; [`super::Toolbox`] leaves out the ones that cannot be used.
pub fn defs() -> Vec<ToolDef> {
    let text = |description: &str| json!({"type": "string", "description": description});
    let number = |description: &str| json!({"type": "integer", "description": description});
    let path = text("Absolute path, or relative to the workspace.");
    vec![
        ToolDef {
            name: "execute_shell".into(),
            description: "Run a shell command in the workspace. Returns stdout, stderr and the exit code.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": text("Command to execute."),
                    "timeout": number("Timeout in seconds (default: 30, at most 300)."),
                },
                "required": ["command"],
            }),
            read_only: false,
            outside: true,
        },
        ToolDef {
            name: "read_file".into(),
            description: "Read a text file and return its contents.".into(),
            parameters: json!({"type": "object", "properties": {"path": path}, "required": ["path"]}),
            read_only: true,
            outside: true,
        },
        ToolDef {
            name: "write_file".into(),
            description:
                "Write content to a file, replacing it if it exists and creating parent directories as needed.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": path, "content": text("The whole content of the file.")},
                "required": ["path", "content"],
            }),
            read_only: false,
            outside: false,
        },
        ToolDef {
            name: "search_web".into(),
            description: "Search the web. Returns titles, URLs, and snippets.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": text("Search query."),
                    "max_results": number("Max results to return (default: 5, at most 20)."),
                },
                "required": ["query"],
            }),
            read_only: true,
            outside: true,
        },
        ToolDef {
            name: "fetch_url".into(),
            description: "Fetch a web page and return it as plain text (HTML stripped).".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": text("URL to fetch, starting with http:// or https://."),
                    "max_chars": number("Max characters of content to return (default and maximum: 30000)."),
                },
                "required": ["url"],
            }),
            read_only: true,
            outside: true,
        },
    ]
}
