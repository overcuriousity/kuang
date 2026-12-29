use serde_json::{Value, json};

use crate::background::schedule::{LONGEST_INTERVAL, SHORTEST_INTERVAL};

pub const TOOL_NAMES: [&str; 11] = [
    "execute_shell",
    "read_file",
    "write_file",
    "search_web",
    "fetch_url",
    WORKER_DELEGATION,
    TASK,
    APPEND_MEMORY,
    RECALL,
    SKILL,
    SEND_FILE,
];
pub(crate) const WORKER_DELEGATION: &str = "worker_delegation";
pub(crate) const TASK: &str = "task";
pub(crate) const APPEND_MEMORY: &str = "append_memory";
pub(crate) const RECALL: &str = "recall";
pub(crate) const SKILL: &str = "skill";
pub(crate) const SEND_FILE: &str = "send_file";

#[derive(Debug, Clone, PartialEq)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub parameters: Value,
    pub read_only: bool,
    /// A call that was interrupted can be made again and does no harm, because it changes nothing or because it knows
    /// that it was made before.
    pub repeatable: bool,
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
            repeatable: false,
            outside: true,
        },
        ToolDef {
            name: "read_file".into(),
            description: "Read a text file and return its contents.".into(),
            parameters: json!({"type": "object", "properties": {"path": path}, "required": ["path"]}),
            read_only: true,
            repeatable: true,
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
            repeatable: false,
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
            repeatable: true,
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
            repeatable: true,
            outside: true,
        },
        ToolDef {
            name: WORKER_DELEGATION.into(),
            description: "Start a background worker, list the workers, or cancel them. A worker does not see this \
                          conversation, and its result comes later as a message. Example: {\"objective\": \"Find out \
                          when the city library in Graz is open on Sundays and name the source.\", \"profile\": \
                          \"researcher\"}"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["spawn", "status", "cancel"],
                        "description": "spawn starts a worker (default), status lists the workers, cancel stops them.",
                    },
                    "objective": text("What the worker is to do. Name every path, address, name and number it needs."),
                    "context": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Texts that the worker needs word for word, such as data or an error message.",
                    },
                    // `Toolbox` puts the configured ones in.
                    "profile": text("Which tools the worker has."),
                    "depends_on": {
                        "type": "array",
                        "items": {"type": "integer"},
                        "description": "Numbers of workers to wait for, such as [12]. It is given their results.",
                    },
                    "depends_on_previous": {
                        "type": "boolean",
                        "description": "Wait for all workers you have started before this one in the same answer. It is \
                                        given their results.",
                    },
                    "not_before": text(
                        "Earliest start, such as `in 10 minutes`, `16:20`, `tomorrow 09:00` or `2026-12-28T09:00`.",
                    ),
                    "timeout": {
                        "type": "integer",
                        "minimum": 10,
                        "maximum": 3600,
                        "description": "Seconds it may take, 10 to 3600. Leave it out for the usual time.",
                    },
                    "run_if_failed": {
                        "type": "boolean",
                        "description": "Start even if a worker it waits for has failed (default: false).",
                    },
                    "target": {
                        "type": ["integer", "string"],
                        "description": "Only for cancel: the number of a worker, or all.",
                    },
                },
            }),
            read_only: false,
            repeatable: true,
            outside: true,
        },
        ToolDef {
            name: TASK.into(),
            description: "Manage the tasks of this conversation: goals, reminders and scheduled actions. Actions: \
                          add, update, complete, pause, resume, delete, list. Example: {\"action\": \"add\", \
                          \"content\": \"Check email\", \"schedule_type\": \"daily\", \"at\": \"09:00\"}"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "update", "complete", "pause", "resume", "delete", "list"],
                        "description": "What to do.",
                    },
                    "content": text("What the task is, for add and update. A reminder gives it to the user word for word."),
                    "task_id": number("Number of the task, for update, complete, pause, resume and delete."),
                    "reason": text("Required for complete: how you know that the task is truly finished, in at least 10 characters."),
                    "status": {
                        "type": "string",
                        "enum": ["active", "paused", "completed", "all"],
                        "description": "For list: which tasks (default: active).",
                    },
                    "schedule_type": {
                        "type": "string",
                        "enum": ["once", "daily", "weekly", "monthly", "interval"],
                        "description": "Leave it out for a goal without a time. An update that has it replaces the \
                                        whole schedule.",
                    },
                    "at": text(
                        "Required for once, daily, weekly and monthly. For once such as `2026-12-28T09:00`, `tomorrow \
                         09:00` or `in 10 minutes`, otherwise HH:MM.",
                    ),
                    "day_of_week": {
                        "type": "string",
                        "enum": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"],
                        "description": "Required for weekly.",
                    },
                    "day_of_month": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 31,
                        "description": "Required for monthly. A shorter month has it on its last day.",
                    },
                    "interval_seconds": {
                        "type": "integer",
                        "minimum": SHORTEST_INTERVAL,
                        "maximum": LONGEST_INTERVAL,
                        "description": "Required for interval.",
                    },
                    "window_start": text("For interval: earliest time of day, HH:MM. Only with window_end."),
                    "window_end": text("For interval: latest time of day, HH:MM. Only with window_start."),
                    "execution_mode": {
                        "type": "string",
                        "enum": ["reminder", "autonomous_notify", "autonomous_silent"],
                        "description": "reminder gives the user the content (default). autonomous_notify has a worker \
                                        do ai_prompt and tells the user the result. autonomous_silent does the same \
                                        and tells the user only of a failure.",
                    },
                    "ai_prompt": text(
                        "Required for the autonomous modes and only for them: what the worker is to do each time. It \
                         does not see this conversation, so name everything it needs.",
                    ),
                    // `Toolbox` puts the configured ones in.
                    "profile": text("Which tools the worker has."),
                },
                "required": ["action"],
            }),
            read_only: false,
            repeatable: true,
            outside: true,
        },
        ToolDef {
            name: APPEND_MEMORY.into(),
            description: "Save one lasting fact about the user, which later conversations are given. Example: \
                          {\"entry\": \"The user is allergic to nuts.\", \"quote\": \"I'm allergic to nuts\"}"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "entry": text("One fact as a whole sentence that is understood without this conversation."),
                    "quote": text(
                        "The words of the user that say so, copied exactly from a message of theirs. Leave it out if \
                         they did not say it.",
                    ),
                },
                "required": ["entry"],
            }),
            read_only: false,
            repeatable: true,
            outside: false,
        },
        ToolDef {
            name: RECALL.into(),
            description: "Search what you know about the user and what was said earlier, in this conversation and in \
                          all others. Example: {\"query\": \"tulips garden\", \"days\": 30}"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": text("Words that were probably used, not a question."),
                    "days": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Only messages of the last so many days. Leave it out to search all.",
                    },
                },
                "required": ["query"],
            }),
            read_only: true,
            repeatable: true,
            outside: true,
        },
        ToolDef {
            name: SKILL.into(),
            description: "Save, read or find a skill, which says how something is done. Example: {\"action\": \
                          \"read\", \"skill_name\": \"backup-postgres\"}"
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["add", "read", "search"],
                        "description": "add saves a skill, or a new version of the one with this name. read gives the \
                                        whole text of one. search finds some by what they are for.",
                    },
                    "skill_name": text(
                        "For add and read: letters, digits, - and _, such as backup-postgres. At most 64.",
                    ),
                    "summary": text("For add: what it is for, in at most 80 characters."),
                    "documentation": text(
                        "Required for add: the steps, each with its command or path, and what to watch out for. At most \
                         2000 characters. It replaces the whole text of the version before.",
                    ),
                    "query": text("Required for search: what the skill is to be for."),
                },
                "required": ["action"],
            }),
            read_only: false,
            repeatable: true,
            outside: false,
        },
        ToolDef {
            name: SEND_FILE.into(),
            description:
                "Give the user a file, as it is now. They see it in the conversation and can save it. At most \
                          25 MB."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": path, "caption": text("One line about it that the user sees with it.")},
                "required": ["path"],
            }),
            // The file is given only with the end of the step, in one change of the database. So a call that was
            // cancelled or cut off has given none, and can be made again.
            read_only: true,
            repeatable: true,
            outside: false,
        },
    ]
}
