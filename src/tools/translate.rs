//! Calls in plain words: what the model is shown instead of the arguments, and how what a second model makes of a
//! description is read.

use serde_json::{Map, Value, json};

use crate::store::ToolCall;
use crate::tools::args::{parse_args, read_json, without_fences};
use crate::tools::defs::{SKILL, TASK, ToolDef, WORKER_DELEGATION};

const DESCRIPTION: &str = "description";
/// None has an argument of the name [`DESCRIPTION`].
const DESCRIBED: [&str; 3] = [TASK, WORKER_DELEGATION, SKILL];
/// In one description.
const MOST_CALLS: usize = 20;

const NOT_ALONE: &str = "Give description and nothing else, as a text that says what is to be done.";
const NOT_ALONE_FOR_SKILLS: &str = "For add give description, with skill_name and summary beside it at most. For read \
give only skill_name, for search only query.";
/// What a model may give beside the description of a skill, and what the translator is told of it.
const GIVEN: [(&str, &str); 2] = [("skill_name", "Name of the skill"), ("summary", "Summary")];
const UNCLEAR: &str = "The description is not clear; say exactly what is to be done.";

#[derive(Debug, Clone, PartialEq)]
pub enum Translated {
    /// The arguments of each call, at least one.
    Calls(Vec<Map<String, Value>>),
    /// The answer to the call instead: what has to be asked first, or why it is too much.
    Refused(String),
}

/// Another definition for a tool that is described in plain words, nothing for any other.
pub(crate) fn plain(def: &ToolDef) -> Option<ToolDef> {
    let (what, how) = match def.name.as_str() {
        TASK => (
            "Manage the tasks of this conversation: goals, reminders and scheduled actions. Say in plain words what to \
             add, change, complete, pause, resume, delete or list. Example: {\"description\": \"Remind the user every \
             day at 09:00 to check email.\"}",
            "What to do, with every day, time and text that matters. Name existing tasks by their numbers. Say why a \
             task is finished. One description can ask for several things.",
        ),
        WORKER_DELEGATION => (
            "Start background workers, list them, or cancel them. A worker does not see this conversation, and its \
             result comes later as a message. Say in plain words what is to be done. Example: {\"description\": \
             \"Find out when the city library in Graz is open on Sundays and name the source.\"}",
            "What is to be done, with every path, address, name and number that is needed. Put steps that need each \
             other into one description and say so. Name existing workers by their numbers.",
        ),
        SKILL => return Some(plain_skill(def)),
        _ => return None,
    };
    let parameters = json!({
        "type": "object",
        "properties": {DESCRIPTION: {"type": "string", "description": how}},
        "required": [DESCRIPTION],
    });
    Some(ToolDef { description: what.into(), parameters, ..def.clone() })
}

/// Only the text of a skill is hard to write as an argument. To read or to find one, a name or some words are enough.
fn plain_skill(def: &ToolDef) -> ToolDef {
    let argument = |name: &str| def.parameters["properties"][name].clone();
    let parameters = json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["add", "read", "search"],
                "description": "add saves a skill, read gives the whole text of one, search finds some.",
            },
            DESCRIPTION: {
                "type": "string",
                "description": "For add: the name of the skill and, in plain words, how it is done, with every step, \
                                command, path and number, and what to watch out for.",
            },
            "skill_name": {"type": "string", "description": "Only for read: the name of the skill."},
            "query": argument("query"),
        },
        "required": ["action"],
    });
    ToolDef { parameters, ..def.clone() }
}

/// Whether this is what [`plain`] gives.
pub(crate) fn is_plain(def: &ToolDef) -> bool {
    DESCRIBED.contains(&def.name.as_str()) && !def.parameters["properties"][DESCRIPTION].is_null()
}

/// Whether the arguments are meant to describe the call.
pub(crate) fn describes(tool: &str, args: &Map<String, Value>) -> bool {
    DESCRIBED.contains(&tool) && args.contains_key(DESCRIPTION)
}

/// The answer to a call that has more than its description.
pub(crate) fn not_alone(tool: &str) -> &'static str {
    if tool == SKILL { NOT_ALONE_FOR_SKILLS } else { NOT_ALONE }
}

/// What a call says in plain words, if it says nothing else. A skill is only described when it is saved, so that action
/// can be there too, and small models give its name where the other actions have it.
pub(crate) fn description(call: &ToolCall) -> Option<String> {
    let mut args = parse_args(&call.arguments).ok()?;
    let mut before = String::new();
    if call.name == SKILL {
        args.retain(|name, value| name == DESCRIPTION || !value.is_null() && value != "");
        if args.get("action").is_some_and(|action| action == "add") {
            args.remove("action");
        }
        let given = given(call);
        for (name, told) in GIVEN {
            if let Some(text) = given.get(name).and_then(Value::as_str) {
                args.remove(name);
                before.push_str(&format!("{told}: {text}\n"));
            }
        }
    }
    let args = Some(args).filter(|args| args.len() == 1 && describes(&call.name, args))?;
    let text = args.get(DESCRIPTION)?.as_str()?.trim();
    (!text.is_empty()).then(|| before + text)
}

/// The arguments that the model has given itself beside the description of a skill.
fn given(call: &ToolCall) -> Map<String, Value> {
    let args = parse_args(&call.arguments).unwrap_or_default();
    let text = |name: &str| args.get(name)?.as_str().map(str::trim).filter(|text| !text.is_empty());
    let given = GIVEN.iter().filter_map(|(name, _)| Some(((*name).to_owned(), text(name)?.into())));
    if call.name == SKILL { given.collect() } else { Map::new() }
}

/// What a translation has made of `call`, with what the model has given itself. In several calls it is not clear to which
/// that belongs.
pub(crate) fn with_given(call: &ToolCall, mut made: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
    if let [args] = &mut made[..]
        && args.get("action").is_some_and(|action| action == "add")
    {
        args.extend(given(call));
    }
    made
}

/// The arguments for a description that only asks for a list of tasks, which needs no model.
pub(crate) fn list_of_tasks(tool: &str, description: &str) -> Option<Map<String, Value>> {
    if tool != TASK {
        return None;
    }
    let text = description.trim_end_matches(|c: char| ".!?".contains(c) || c.is_whitespace()).to_lowercase();
    let words: Vec<&str> = text.split_whitespace().collect();
    let what = match &words[..] {
        ["show", "me", what @ ..] | ["show" | "list", what @ ..] => what,
        _ => return None,
    };
    let status = match what {
        [] | ["items" | "tasks" | "active"] | ["active", "tasks"] | ["all", "active", "tasks"] => None,
        ["all" | "everything"] | ["all", "tasks"] => Some("all"),
        ["completed"] | ["completed", "tasks"] => Some("completed"),
        ["paused"] | ["paused", "tasks"] => Some("paused"),
        _ => return None,
    };
    let mut args = Map::from_iter([("action".to_owned(), "list".into())]);
    args.extend(status.map(|status| ("status".to_owned(), status.into())));
    Some(args)
}

/// The arguments of a tool, one on each line, for the prompt of the translation.
pub(crate) fn arguments(def: &ToolDef) -> String {
    let required = |name: &str| def.parameters["required"].as_array().is_some_and(|names| names.contains(&name.into()));
    let line = |(name, schema): (&String, &Value)| {
        let required = if required(name) { ", required" } else { "" };
        let description = time_of(name).or_else(|| schema["description"].as_str()).unwrap_or_default();
        format!("- {name} ({}{required}): {description}", kind(schema))
    };
    let lines: Vec<String> = def.parameters["properties"].as_object().into_iter().flatten().map(line).collect();
    lines.join("\n")
}

/// The definition also names forms of a time that the rules of the prompt forbid.
fn time_of(argument: &str) -> Option<&'static str> {
    match argument {
        "at" => Some(
            "Required for once, daily, weekly and monthly. For once a date and time such as `2026-12-28T09:00`, or \
             `in 10 minutes`; otherwise HH:MM.",
        ),
        "not_before" => Some("Earliest start: a date and time such as `2026-12-28T09:00`, or `in 10 minutes`."),
        _ => None,
    }
}

fn kind(schema: &Value) -> String {
    if let Some(values) = schema["enum"].as_array() {
        let values: Vec<&str> = values.iter().filter_map(Value::as_str).collect();
        return values.join(" | ");
    }
    if let Some(kinds) = schema["type"].as_array() {
        let kinds: Vec<String> = kinds.iter().map(|one| kind(&json!({"type": one}))).collect();
        return kinds.join(" or ");
    }
    match (schema["type"].as_str(), schema["minimum"].as_i64(), schema["maximum"].as_i64()) {
        (Some("integer"), Some(least), Some(most)) => format!("whole number from {least} to {most}"),
        (Some("integer"), ..) => "whole number".into(),
        (Some("boolean"), ..) => "true or false".into(),
        (Some("array"), ..) => format!("list, each a {}", kind(&schema["items"])),
        _ => "text".into(),
    }
}

/// What the model that translates has answered. Nothing when that is of no use.
pub fn read(answer: &str) -> Option<Translated> {
    // Some servers leave what a model thinks in its answer.
    let answer = answer.rsplit_once("</think>").map_or(answer, |(_, after)| after).trim();
    let items = match json_in(answer)? {
        Value::Array(items) => items,
        item => vec![item],
    };
    let items: Vec<Map<String, Value>> = items.into_iter().map(object).collect::<Option<_>>()?;
    if let Some(unclear) = items.iter().find(|item| item.contains_key("error")) {
        let question = unclear.get("clarification_needed").and_then(Value::as_str).unwrap_or_default().trim();
        return Some(Translated::Refused(if question.is_empty() { UNCLEAR } else { question }.to_owned()));
    }
    // One of these would be translated again, and so on.
    if items.is_empty() || items.iter().any(|item| item.contains_key(DESCRIPTION)) {
        return None;
    }
    if items.len() > MOST_CALLS {
        return Some(Translated::Refused(format!(
            "This description asks for {} calls; describe at most {MOST_CALLS} in one call and the others in another.",
            items.len()
        )));
    }
    Some(Translated::Calls(items))
}

fn object(item: Value) -> Option<Map<String, Value>> {
    match item {
        Value::Object(item) => Some(item),
        _ => None,
    }
}

/// The object or list that a text is or has in it.
fn json_in(text: &str) -> Option<Value> {
    let within = || {
        let (from, to) = (text.find(['{', '['])?, text.rfind(['}', ']'])?);
        read_json(text.get(from..=to)?)
    };
    read_json(without_fences(text)).or_else(within)
}

/// The calls that take the place of `call`, whose ids none of the `others` in the same answer has. `clean` is applied
/// to every id that is saved, so to these too, or they would not match their results.
pub(crate) fn calls(
    call: &ToolCall,
    arguments: Vec<String>,
    others: &[ToolCall],
    clean: impl Fn(&str) -> String,
) -> Vec<ToolCall> {
    let mut used: Vec<String> = others.iter().map(|other| other.id.clone()).collect();
    let mut made = Vec::new();
    for (index, arguments) in arguments.into_iter().enumerate() {
        let base = clean(&format!("{}-{}", call.id, index + 1));
        let mut id = base.clone();
        let mut number = 1;
        while used.contains(&id) {
            number += 1;
            id = clean(&format!("{base}-{number}"));
        }
        used.push(id.clone());
        made.push(ToolCall { id, name: call.name.clone(), arguments });
    }
    made
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::tools::defs::defs;

    /// The translator is told the same as the model, but for the forms that depend on when they are read.
    #[test]
    fn the_translator_is_told_of_times_what_the_definition_says_without_some_forms() {
        let forms =
            |text: &str| -> BTreeSet<String> { text.split('`').skip(1).step_by(2).map(str::to_owned).collect() };
        for (tool, argument, left_out) in
            [(TASK, "at", &["tomorrow 09:00"][..]), (WORKER_DELEGATION, "not_before", &["16:20", "tomorrow 09:00"])]
        {
            let def = defs().into_iter().find(|def| def.name == tool).unwrap();
            let whole = def.parameters["properties"][argument]["description"].as_str().unwrap().to_owned();
            let told = time_of(argument).unwrap();
            let start = whole.split_once(" such as").unwrap().0.trim_end_matches(',');
            assert!(told.starts_with(start), "{told}");
            let expected = forms(&whole).into_iter().filter(|form| !left_out.contains(&form.as_str())).collect();
            assert_eq!(forms(told), expected, "{argument}");
            assert_eq!(whole.contains("otherwise HH:MM"), told.contains("otherwise HH:MM"), "{argument}");
        }
    }
}
