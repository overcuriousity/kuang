use serde_json::Value;

pub const TOOL_NAMES: [&str; 5] = ["execute_shell", "read_file", "write_file", "search_web", "fetch_url"];

#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
    pub read_only: bool,
    /// The result holds content that did not come from the user.
    pub outside: bool,
}

pub fn defs() -> Vec<ToolDef> {
    Vec::new()
}
