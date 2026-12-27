//! Reading and checking the arguments of a tool call.

use jsonschema::ValidationError;
use serde_json::{Map, Value};

use crate::tools::defs::ToolDef;

/// Accepts what small models commonly send: fences, raw line breaks inside strings, prose around the object.
pub fn parse_args(raw: &str) -> Result<Map<String, Value>, String> {
    let text = raw.trim();
    if text.is_empty() {
        return Ok(Map::new());
    }
    let unfenced = without_fences(text);
    let escaped = with_controls_escaped(unfenced);
    // Cut out before escaping, so that a stray quote in the prose around the object does not count.
    let braces = unfenced.find('{').zip(unfenced.rfind('}')).and_then(|(from, to)| unfenced.get(from..=to));
    let braces = braces.map(with_controls_escaped);
    let mut cut_off = false;
    for candidate in [Some(text), Some(unfenced), Some(&escaped), braces.as_deref()].into_iter().flatten() {
        match serde_json::from_str(candidate) {
            Ok(Value::Object(args)) => return Ok(args),
            Ok(_) => {}
            // Only the whole text says whether it ended too soon.
            Err(e) => cut_off |= e.is_eof() && candidate == escaped,
        }
    }
    Err(if cut_off {
        "The arguments were cut off before their end; call the tool again with less content.".into()
    } else {
        "Send the arguments as one JSON object, such as {\"path\": \"notes.txt\"}.".into()
    })
}

/// Any JSON value, also with raw line breaks inside its strings.
pub(super) fn read_json(text: &str) -> Option<Value> {
    serde_json::from_str(text).or_else(|_| serde_json::from_str(&with_controls_escaped(text))).ok()
}

fn without_fences(text: &str) -> &str {
    let Some(inner) = text.strip_prefix("```") else { return text };
    let inner = inner.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
    inner.strip_suffix("```").unwrap_or(inner).trim()
}

fn with_controls_escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut in_string, mut after_backslash) = (false, false);
    for c in text.chars() {
        match c {
            '"' if !after_backslash => in_string = !in_string,
            '\n' if in_string => out.push_str("\\n"),
            '\r' if in_string => out.push_str("\\r"),
            '\t' if in_string => out.push_str("\\t"),
            c if in_string && c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            _ => {}
        }
        if !(in_string && c < ' ') {
            out.push(c);
        }
        after_backslash = in_string && c == '\\' && !after_backslash;
    }
    out
}

/// The arguments with `"5"` turned into `5` wherever the schema wants an integer, `"true"` into `true`, and a single
/// value into a list of one. In a list of numbers, a worker can be named as in `"worker 5"`.
pub fn coerce_args(def: &ToolDef, args: &Map<String, Value>) -> Map<String, Value> {
    let mut args = args.clone();
    for (name, value) in &mut args {
        let schema = &def.parameters["properties"][name];
        let given = value.as_str();
        match schema["type"].as_str() {
            Some("integer") => {
                if let Some(number) = given.and_then(|text| text.parse::<i64>().ok()) {
                    *value = number.into();
                }
            }
            Some("boolean") => {
                if let Some(flag) = given.and_then(|text| text.to_lowercase().parse::<bool>().ok()) {
                    *value = flag.into();
                }
            }
            Some("array") => {
                let mut items = listed(value.take());
                if schema["items"]["type"] == "integer" {
                    for item in &mut items {
                        if let Some(number) = reference(item) {
                            *item = number.into();
                        }
                    }
                }
                *value = items.into();
            }
            _ => {}
        }
    }
    args
}

/// Some models send a list as a text.
fn listed(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        Value::String(text) => serde_json::from_str(&text).unwrap_or_else(|_| vec![text.into()]),
        other => vec![other],
    }
}

/// The number in `12`, `"12"` or `"worker 12"`.
pub(crate) fn reference(value: &Value) -> Option<i64> {
    let Some(text) = value.as_str() else { return value.as_i64() };
    let text = text.trim().to_lowercase();
    text.strip_prefix("worker").unwrap_or(&text).trim().parse().ok()
}

pub fn check_args(def: &ToolDef, args: &Map<String, Value>) -> Result<(), String> {
    let mut schema = def.parameters.clone();
    if let Some(schema) = schema.as_object_mut() {
        schema.entry("additionalProperties").or_insert(Value::Bool(false));
    }
    let validator = jsonschema::validator_for(&schema)
        .map_err(|_| format!("The tool {} cannot be used; choose another one.", def.name))?;
    let args = Value::Object(coerce_args(def, args));
    let wrong: Vec<String> = match validator.validate(&args) {
        Ok(()) => Vec::new(),
        Err(errors) => errors.map(|error| described(&error)).collect(),
    };
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(format!("Correct these arguments and call the tool again: {}.", wrong.join("; ")))
    }
}

fn described(error: &ValidationError<'_>) -> String {
    let message = error.to_string();
    // The value is left out, so that a long or secret one is not repeated back.
    let message = match message.strip_prefix(&error.instance.to_string()) {
        Some(rest) => format!("value{rest}"),
        None => message,
    };
    match error.instance_path.to_string().trim_start_matches('/') {
        "" => message,
        field => format!("'{field}': {message}"),
    }
}
