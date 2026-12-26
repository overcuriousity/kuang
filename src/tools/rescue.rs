//! Tool calls that a model wrote into its text instead of using the tool call field.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::store::ToolCall;

#[expect(clippy::expect_used, reason = "the patterns are constants, and every test of this module compiles them")]
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("the pattern is valid")
}

macro_rules! patterns {
    ($($name:ident = $source:expr;)*) => {
        $(static $name: LazyLock<Regex> = LazyLock::new(|| pattern($source));)*
    };
}

patterns! {
    WRAPPER = r"(?is)<\s*(?:\w+:)?\s*(?:tool_call|function_call)\s*>(.*?)(?:<\s*/\s*(?:\w+:)?\s*(?:tool_call|function_call)\s*>|\[/\w+\])";
    FENCE = r"(?is)```(?:tool_call|json|tool)\s*\n(.*?)```";
    MINIMAX_START = r"(?i)<\s*\w+:\s*tool_call\s*>\s*(\w+)\s+";
    BRACKET_END = r"\[/(\w+)\]";
    BRACKET = r"(?is)\[TOOL_CALL\](.*?)\[/TOOL_CALL\]";
    INVOKE = r#"(?is)<\s*invoke\s+name\s*=\s*['"]([^'"]+)['"]\s*>(.*?)</\s*invoke\s*>"#;
    PARAMETER = r#"(?is)<\s*parameter\s+name\s*=\s*['"]([^'"]+)['"]\s*>(.*?)</\s*parameter\s*>"#;
    KEY_VALUE = r#"(\w+)\s*=\s*(?:"((?:[^"\\]|\\.)*)"|(\S+))"#;
    CLI_ARGUMENT = r#"--(\w[\w-]*)\s+(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|(\S+))"#;
    COLON_LINE = r#"(?m)^\s*-?\s*(\w+)\s*:\s*(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'|(.*?))\s*$"#;
    ARROW_TOOL = r#"(?i)\btool\s*=>\s*["']?(\w+)["']?"#;
    ARROW_ARGS = r"(?i)\bargs\s*=>\s*\{";
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rescued {
    pub call: ToolCall,
    /// The part of the reply the call was read from, byte for byte.
    pub source: String,
}

/// Whether `source` stands in `outside`, however either one is wrapped or indented.
pub fn quoted_from(source: &str, outside: &str) -> bool {
    let collapsed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let source = collapsed(source);
    !source.is_empty() && collapsed(outside).contains(&source)
}

/// The calls written in `content` to tools named in `known`, each only once.
pub fn rescue(content: &str, known: &[&str]) -> Vec<ToolCall> {
    rescue_with_source(content, known).into_iter().map(|rescued| rescued.call).collect()
}

pub fn rescue_with_source(content: &str, known: &[&str]) -> Vec<Rescued> {
    if known.is_empty() || !["<", "```", "[/"].iter().any(|marker| content.contains(marker)) {
        return Vec::new();
    }
    let mut found = Found { known, seen: HashSet::new(), calls: Vec::new() };
    for m in WRAPPER.captures_iter(content) {
        let body = group(&m, 1);
        if !found.json_body(body, group(&m, 0)) {
            found.invoke_blocks(body);
        }
    }
    for m in FENCE.captures_iter(content) {
        found.json_body(group(&m, 1), group(&m, 0));
    }
    found.minimax_blocks(content);
    found.tool_name_tags(content);
    for m in BRACKET.captures_iter(content) {
        let body = group(&m, 1).trim();
        if !found.arrow_body(body, group(&m, 0)) {
            found.json_body(body, group(&m, 0));
        }
    }
    found.invoke_blocks(content);
    if !found.calls.is_empty() {
        let names: Vec<&str> = found.calls.iter().map(|c| c.call.name.as_str()).collect();
        tracing::info!(?names, "tool calls were taken from the text of a reply");
    }
    found.calls
}

fn group<'a>(captures: &Captures<'a>, index: usize) -> &'a str {
    captures.get(index).map_or("", |m| m.as_str())
}

struct Found<'a> {
    known: &'a [&'a str],
    seen: HashSet<(String, String)>,
    calls: Vec<Rescued>,
}

impl Found<'_> {
    fn knows(&self, name: &str) -> bool {
        self.known.contains(&name)
    }

    fn add(&mut self, name: &str, arguments: String, source: &str) {
        if self.knows(name) && self.seen.insert((name.to_owned(), arguments.clone())) {
            let mut id = Uuid::new_v4().simple().to_string();
            // The first twelve digits of a version 4 UUID are all random.
            id.truncate(12);
            let call = ToolCall { id: format!("rescue_{id}"), name: name.to_owned(), arguments };
            self.calls.push(Rescued { call, source: source.to_owned() });
        }
    }

    fn add_map(&mut self, name: &str, args: Map<String, Value>, source: &str) {
        self.add(name, Value::Object(args).to_string(), source);
    }

    /// `{"name": …, "arguments": …}`, `{"function": {…}}` or a list of either; `true` if it held a call.
    fn json_body(&mut self, body: &str, source: &str) -> bool {
        let Ok(data) = serde_json::from_str::<Value>(body.trim()) else { return false };
        let items = match data {
            Value::Array(items) => items,
            item => vec![item],
        };
        let mut held_a_call = false;
        for item in &items {
            let function = &item["function"];
            let name = item["name"].as_str().filter(|n| !n.is_empty());
            let name = name.or_else(|| function["name"].as_str()).or_else(|| function.as_str());
            let Some(name) = name.map(str::trim).filter(|n| self.knows(n)) else { continue };
            // Without an arguments field this is more likely an example or a description than a call.
            let args = item
                .get("arguments")
                .or_else(|| item.get("parameters"))
                .or_else(|| function.get("arguments").filter(|a| !a.is_null()))
                .or_else(|| function.get("parameters").filter(|a| !a.is_null()));
            let arguments = match args {
                None => continue,
                Some(Value::String(text)) => text.clone(),
                Some(args @ Value::Object(_)) => args.to_string(),
                Some(other) => json!({ "value": other }).to_string(),
            };
            held_a_call = true;
            self.add(name, arguments, source);
        }
        held_a_call
    }

    fn invoke_blocks(&mut self, body: &str) -> bool {
        let mut held_a_call = false;
        for m in INVOKE.captures_iter(body) {
            let name = group(&m, 1).trim();
            if !self.knows(name) {
                continue;
            }
            let args = PARAMETER
                .captures_iter(group(&m, 2))
                .map(|p| (group(&p, 1).trim().to_owned(), group(&p, 2).trim().into()))
                .collect();
            held_a_call = true;
            self.add_map(name, args, group(&m, 0));
        }
        held_a_call
    }

    /// `<x:tool_call> name … [/name]`
    fn minimax_blocks(&mut self, content: &str) {
        // Looked up once, so that many unclosed blocks do not each search the rest of the text.
        let mut ends: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
        for m in BRACKET_END.captures_iter(content) {
            let whole = m.get_match();
            ends.entry(group(&m, 1).to_lowercase()).or_default().push((whole.start(), whole.end()));
        }
        let mut done = 0;
        for m in MINIMAX_START.captures_iter(content) {
            let header = m.get_match();
            if header.start() < done {
                continue;
            }
            let name = group(&m, 1);
            let Some(closers) = ends.get(&name.to_lowercase()) else { continue };
            let Some(&(body_end, block_end)) = closers.get(closers.partition_point(|c| c.0 < header.end())) else {
                continue;
            };
            done = block_end;
            if !self.knows(name) {
                continue;
            }
            let body = content[header.end()..body_end].trim();
            let source = &content[header.start()..block_end];
            match serde_json::from_str::<Value>(body) {
                Ok(value) => self.add(name, as_object(value), source),
                Err(_) if self.invoke_blocks(body) => {}
                Err(_) => {
                    let args = key_values(body);
                    if !args.is_empty() {
                        self.add_map(name, args, source);
                    }
                }
            }
        }
    }

    /// `<name>…</name>` or `[name]…[/name]` for the known tools.
    fn tool_name_tags(&mut self, content: &str) {
        let Some(tags) = tag_pattern(self.known) else { return };
        for m in tags.captures_iter(content) {
            let written = m.get(1).or_else(|| m.get(2)).map_or("", |n| n.as_str()).to_lowercase();
            let Some(&name) = self.known.iter().find(|n| n.to_lowercase() == written) else { continue };
            let body = group(&m, 3).trim();
            if let Ok(value) = serde_json::from_str::<Value>(body) {
                self.add(name, as_object(value), group(&m, 0));
                continue;
            }
            let mut args = key_values(body);
            if args.is_empty() {
                args = colon_lines(body);
            }
            if args.is_empty() && !body.is_empty() {
                args.insert("input".into(), body.into());
            }
            if !args.is_empty() {
                self.add_map(name, args, group(&m, 0));
            }
        }
    }

    /// `{tool => "name", args => {…}}`; `true` if it named a known tool.
    fn arrow_body(&mut self, body: &str, source: &str) -> bool {
        let Some(name) = ARROW_TOOL.captures(body).map(|m| group(&m, 1)).filter(|n| self.knows(n)) else {
            return false;
        };
        let args = ARROW_ARGS.find(body).and_then(|m| braced(&body[m.end() - 1..]));
        let Some(inner) = args else {
            self.add_map(name, Map::new(), source);
            return true;
        };
        let mut args = serde_json::from_str::<Map<String, Value>>(&format!("{{{inner}}}")).unwrap_or_default();
        for parse in [cli_arguments, key_values, colon_lines] {
            if args.is_empty() {
                args = parse(inner.trim());
            }
        }
        self.add_map(name, args, source);
        true
    }
}

/// The tag pattern for these tools, built once for each set of them.
fn tag_pattern(known: &[&str]) -> Option<Regex> {
    static BUILT: LazyLock<Mutex<HashMap<String, Regex>>> = LazyLock::new(Mutex::default);
    let names: Vec<String> = known.iter().map(|n| regex::escape(n)).collect();
    let names = names.join("|");
    let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(tags) = built.get(&names) {
        return Some(tags.clone());
    }
    let source = format!(
        r"(?is)(?:<\s*(?:\w+:)?\s*({names})\s*>|\[({names})\])(.*?)(?:<\s*/\s*(?:\w+:)?\s*(?:{names})\s*>|\[/(?:{names})\])"
    );
    match Regex::new(&source) {
        Ok(tags) => {
            built.insert(names, tags.clone());
            Some(tags)
        }
        Err(error) => {
            tracing::error!(%error, "calls written as tags named after a tool cannot be read");
            None
        }
    }
}

/// What is between the brace `text` starts with and the one that closes it.
fn braced(text: &str) -> Option<&str> {
    let mut depth = 0usize;
    for (i, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return text.get(1..i);
                }
            }
            _ => {}
        }
    }
    None
}

/// A value that is not an object is wrapped, so that tools always receive one.
fn as_object(value: Value) -> String {
    match value {
        Value::Object(_) => value.to_string(),
        other => json!({ "input": other }).to_string(),
    }
}

/// `key="value"` or `key=value`
fn key_values(body: &str) -> Map<String, Value> {
    KEY_VALUE
        .captures_iter(body)
        .map(|m| {
            let value = match m.get(2) {
                Some(quoted) => quoted.as_str().replace("\\\"", "\""),
                None => group(&m, 3).to_owned(),
            };
            (group(&m, 1).to_owned(), value.into())
        })
        .collect()
}

/// `--some-key value`
fn cli_arguments(body: &str) -> Map<String, Value> {
    CLI_ARGUMENT.captures_iter(body).map(|m| (group(&m, 1).replace('-', "_"), quoted_or_bare(&m))).collect()
}

/// `key: value`, one per line, with or without a leading dash.
fn colon_lines(body: &str) -> Map<String, Value> {
    COLON_LINE.captures_iter(body).map(|m| (group(&m, 1).to_owned(), quoted_or_bare(&m))).collect()
}

/// Groups 2 and 3 are quoted text; group 4 is bare and may be a number.
fn quoted_or_bare(m: &Captures<'_>) -> Value {
    if let Some(quoted) = m.get(2).or_else(|| m.get(3)) {
        return quoted.as_str().into();
    }
    let bare = group(m, 4).trim();
    let digits = bare.strip_prefix(['+', '-']).unwrap_or(bare);
    let number = if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        // One too large to hold stays text; as a float it would lose digits.
        bare.parse::<i64>().map(Value::from).or_else(|_| bare.parse::<u64>().map(Value::from)).ok()
    } else {
        bare.parse::<f64>().ok().and_then(serde_json::Number::from_f64).map(Value::Number)
    };
    number.unwrap_or_else(|| bare.into())
}
