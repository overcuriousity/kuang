//! Reading and checking the arguments of a tool call.

use jsonschema::ValidationError;
use jsonschema::error::ValidationErrorKind;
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

pub(super) fn without_fences(text: &str) -> &str {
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
/// value into a list of one. In a list of numbers, a worker can be named as in `"worker 5"`, and in `task_id` a task as
/// in `"task 5"`. A `null` for an argument that can be left out says that it is, and so does a blank text where the
/// schema wants something else than any text.
pub fn coerce_args(def: &ToolDef, args: &Map<String, Value>) -> Map<String, Value> {
    let mut args = args.clone();
    let names = def.parameters["required"].as_array();
    let required = |name: &str| names.is_some_and(|names| names.iter().any(|required| required == name));
    args.retain(|name, value| {
        let schema = &def.parameters["properties"][name];
        let any_text = schema["type"] == "string" && schema["enum"].is_null();
        let blank = value.as_str().is_some_and(|text| text.trim().is_empty());
        let says_nothing = value.is_null() || (blank && !any_text);
        !says_nothing || required(name) || schema.is_null()
    });
    for (name, value) in &mut args {
        let schema = &def.parameters["properties"][name];
        let given = value.as_str();
        match schema["type"].as_str() {
            Some("integer") => {
                let number = match name.strip_suffix("_id") {
                    Some(kind) => reference(value, kind),
                    None => given.map_or_else(|| whole(value), |text| text.parse().ok()),
                };
                if let Some(number) = number {
                    *value = number.into();
                }
            }
            Some("boolean") => {
                if let Some(flag) = given.and_then(|text| text.to_lowercase().parse::<bool>().ok()) {
                    *value = flag.into();
                }
            }
            Some("array") => {
                let numbers = schema["items"]["type"] == "integer";
                let mut items = listed(value.take(), numbers);
                if numbers {
                    for item in &mut items {
                        if let Some(number) = reference(item, WORKER) {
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

/// Some models send a list as a text. One that has something else than texts in it is taken for a text, unless numbers
/// are wanted.
fn listed(value: Value, numbers: bool) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        Value::String(text) => match serde_json::from_str::<Vec<Value>>(&text) {
            Ok(items) if numbers || items.iter().all(Value::is_string) => items,
            _ => vec![text.into()],
        },
        other => vec![other],
    }
}

/// Some models write `12.0`.
fn whole(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| {
        let number = value.as_f64().filter(|number| number.fract() == 0.0)?;
        // The text of a float has all of its digits.
        format!("{number:.0}").parse().ok()
    })
}

/// How [`reference`] knows a worker.
pub(super) const WORKER: &str = "worker";

/// The number in `12`, `12.0`, `"12"` or, for something of this `kind`, `"worker 12"`.
pub(super) fn reference(value: &Value, kind: &str) -> Option<i64> {
    let Some(text) = value.as_str() else { return whole(value) };
    let text = text.trim().to_lowercase();
    text.strip_prefix(kind).unwrap_or(&text).trim().parse().ok()
}

pub fn check_args(def: &ToolDef, args: &Map<String, Value>) -> Result<(), String> {
    let wrong = wrong_args(def, args)?;
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(format!("Correct these arguments and call the tool again: {}.", wrong.join("; ")))
    }
}

/// What is wrong with each argument that does not fit the schema.
pub(super) fn wrong_args(def: &ToolDef, args: &Map<String, Value>) -> Result<Vec<String>, String> {
    let mut schema = def.parameters.clone();
    if let Some(schema) = schema.as_object_mut() {
        schema.entry("additionalProperties").or_insert(Value::Bool(false));
    }
    let validator = jsonschema::validator_for(&schema)
        .map_err(|_| format!("The tool {} cannot be used; choose another one.", def.name))?;
    let args = Value::Object(coerce_args(def, args));
    let mut wrong: Vec<String> = validator.iter_errors(&args).map(|error| described(def, &error)).collect();
    wrong.extend(too_large(def, &args));
    Ok(wrong)
}

/// JSON Schema takes numbers of any size for integers, but no tool can use these.
fn too_large(def: &ToolDef, args: &Value) -> Vec<String> {
    let whole = |value: &Value| value.is_u64() || value.as_f64().is_some_and(|number| number.fract() == 0.0);
    let is_wrong = |value: &Value| value.as_i64().is_none() && whole(value);
    let mut wrong = Vec::new();
    for (name, value) in args.as_object().into_iter().flatten() {
        let schema = &def.parameters["properties"][name];
        if schema["type"] == "integer" && is_wrong(value) {
            wrong.push(format!("'{name}': value is too large"));
        }
        if schema["items"]["type"] == "integer" {
            let items = value.as_array().into_iter().flatten().enumerate().filter(|(_, item)| is_wrong(item));
            wrong.extend(items.map(|(at, _)| format!("'{name}/{at}': value is too large")));
        }
    }
    wrong
}

fn described(def: &ToolDef, error: &ValidationError<'_>) -> String {
    let message = error.to_string();
    // The value is left out, so that a long or secret one is not repeated back.
    let message = match (error.kind(), message.strip_prefix(&error.instance().to_string())) {
        // The library names only the first values, and the model needs all to choose one.
        (ValidationErrorKind::Enum { options }, _) => format!("value is not one of {options}"),
        (_, Some(rest)) => format!("value{rest}"),
        (_, None) => message,
    };
    match error.instance_path().to_string().trim_start_matches('/') {
        "" => message,
        field => {
            let name = field.split('/').next().unwrap_or_default();
            let numbers = def.parameters["properties"][name]["items"]["type"] == "integer";
            let form = if numbers { ", so give a list of numbers, such as [12, 13]" } else { "" };
            format!("'{field}': {message}{form}")
        }
    }
}
