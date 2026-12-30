#![allow(clippy::unwrap_used, clippy::expect_used)]

use kuang::tools::args::{check_args, coerce_args, parse_args};
use kuang::tools::defs::{ToolDef, defs};
use serde_json::{Map, Value, json};

fn object(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn shell() -> ToolDef {
    ToolDef {
        name: "execute_shell".into(),
        description: String::new(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "timeout": {"type": "integer"}},
            "required": ["path"]
        }),
        read_only: false,
        repeatable: false,
        outside: true,
    }
}

#[test]
fn raw_newlines_inside_a_string_are_accepted() {
    assert_eq!(parse_args("{\"content\":\"a\nb\"}").unwrap(), object(json!({"content": "a\nb"})));
}

#[test]
fn an_empty_string_means_no_arguments() {
    assert_eq!(parse_args("  ").unwrap(), Map::new());
}

#[test]
fn code_fences_and_surrounding_prose_are_removed() {
    let expected = object(json!({"path": "a"}));
    assert_eq!(parse_args("```json\n{\"path\": \"a\"}\n```").unwrap(), expected);
    assert_eq!(parse_args("Arguments: {\"path\": \"a\"} done.").unwrap(), expected);
    assert_eq!(parse_args("The 5\" one:\n{\n\"path\": \"a\"}").unwrap(), expected);
    assert_eq!(parse_args("so {\"path\": \"a\tb\"}").unwrap(), object(json!({"path": "a\tb"})));
}

#[test]
fn arguments_that_are_not_an_object_are_refused() {
    for raw in ["[1]", "5", "path=a"] {
        assert!(parse_args(raw).unwrap_err().contains("JSON object"), "{raw}");
    }
}

#[test]
fn arguments_cut_off_in_the_middle_are_named_as_such() {
    assert!(parse_args("{\"a\": {\"b\": 1}, \"c\": \"x").unwrap_err().contains("cut off"));
}

#[test]
fn a_wrong_field_is_named_in_the_error() {
    let error = check_args(&shell(), &object(json!({"path": 5}))).unwrap_err();
    assert!(error.contains("path"), "{error}");
}

#[test]
fn every_wrong_field_is_named_without_its_value() {
    let args = object(json!({"timeout": "soon-secret", "colour": 1}));
    let error = check_args(&shell(), &args).unwrap_err();
    for field in ["path", "timeout", "colour"] {
        assert!(error.contains(field), "{error}");
    }
    assert!(!error.contains("soon-secret"), "{error}");
}

#[test]
fn a_number_written_as_text_becomes_an_integer_only_where_one_is_wanted() {
    let args = object(json!({"path": "5", "timeout": "5"}));
    check_args(&shell(), &args).unwrap();
    assert_eq!(coerce_args(&shell(), &args), object(json!({"path": "5", "timeout": 5})));
    for timeout in [json!("5.0"), json!(" 5"), json!(5.5), json!(true)] {
        assert!(check_args(&shell(), &object(json!({"path": "a", "timeout": timeout}))).is_err(), "{timeout}");
    }
}

#[test]
fn a_schema_may_allow_unknown_fields() {
    let mut def = shell();
    def.parameters["additionalProperties"] = json!(true);
    check_args(&def, &object(json!({"path": "a", "colour": 1}))).unwrap();
}

#[test]
fn a_text_that_means_a_flag_or_a_list_is_taken_for_one() {
    let mut def = shell();
    def.parameters = json!({"type": "object", "properties": {
        "sure": {"type": "boolean"},
        "texts": {"type": "array", "items": {"type": "string"}},
        "numbers": {"type": "array", "items": {"type": "integer"}},
    }});
    let coerced = |args: Value| {
        let args = object(args);
        check_args(&def, &args).map(|()| Value::Object(coerce_args(&def, &args)))
    };
    let given = json!({"sure": "True", "texts": "[one]", "numbers": ["3", "worker 4", 5]});
    assert_eq!(coerced(given).unwrap(), json!({"sure": true, "texts": ["[one]"], "numbers": [3, 4, 5]}));
    let given = json!({"texts": "[\"one\", \"two\"]", "numbers": "[6, 7]"});
    assert_eq!(coerced(given).unwrap(), json!({"texts": ["one", "two"], "numbers": [6, 7]}));
    assert_eq!(coerced(json!({"texts": "5"})).unwrap(), json!({"texts": ["5"]}));
    let given = json!({"texts": "[1, 2]", "numbers": [3.0, "4", 5e0], "sure": null});
    assert_eq!(coerced(given).unwrap(), json!({"texts": ["[1, 2]"], "numbers": [3, 4, 5]}));
    let error = coerced(json!({"numbers": ["moss"]})).unwrap_err();
    assert!(error.contains("'numbers/0'") && error.contains("such as [12, 13]"), "{error}");
    for wrong in [
        json!({"numbers": [1e30]}),
        json!({"numbers": [18_446_744_073_709_551_615_u64]}),
        json!({"numbers": [1.5]}),
        json!({"numbers": [null]}),
        json!({"colour": null}),
    ] {
        assert!(coerced(wrong.clone()).is_err(), "{wrong}");
    }
    for wrong in [json!({"sure": "maybe"}), json!({"numbers": "4 and 5"}), json!({"texts": 5})] {
        assert!(coerced(wrong.clone()).is_err(), "{wrong}");
    }
}

#[test]
fn a_task_can_be_named_by_its_number_or_with_the_word_before_it() {
    let def = defs().into_iter().find(|def| def.name == "task").unwrap();
    let asked = |id: Value| json!({"action": "pause", "task_id": id}).as_object().unwrap().clone();
    for id in [json!(7), json!(7.0), json!("7"), json!("task 7"), json!(" Task 7 ")] {
        assert_eq!(check_args(&def, &asked(id.clone())), Ok(()), "{id}");
        assert_eq!(coerce_args(&def, &asked(id))["task_id"], 7);
    }
    for id in [json!("worker 7"), json!("the first"), json!(7.5)] {
        let sentence = check_args(&def, &asked(id)).unwrap_err();
        assert!(sentence.contains("'task_id': value is not of type \"integer\""), "{sentence}");
    }
    let def = defs().into_iter().find(|def| def.name == "worker_delegation").unwrap();
    let asked = json!({"objective": "a", "depends_on": ["task 7"]}).as_object().unwrap().clone();
    assert!(check_args(&def, &asked).is_err(), "a task is no worker");
}

#[test]
fn a_blank_text_for_an_argument_of_another_kind_counts_as_not_given() {
    for (tool, required) in [
        ("execute_shell", json!({"command": "ls"})),
        ("search_web", json!({"query": "moss"})),
        ("fetch_url", json!({"url": "http://a"})),
        ("worker_delegation", json!({})),
        ("task", json!({"action": "add"})),
    ] {
        let def = defs().into_iter().find(|def| def.name == tool).unwrap();
        let mut asked = required.as_object().unwrap().clone();
        for (name, schema) in def.parameters["properties"].as_object().unwrap() {
            if schema["type"] != "string" || !schema["enum"].is_null() {
                asked.entry(name.clone()).or_insert(" ".into());
            }
        }
        assert!(asked.len() > required.as_object().unwrap().len(), "{tool}");
        assert_eq!(check_args(&def, &asked), Ok(()), "{tool}");
        assert_eq!(Value::Object(coerce_args(&def, &asked)), required, "{tool}");
        // A text can be blank on purpose, and a required argument is still missing.
        let text = json!({"content": "", "path": "a"}).as_object().unwrap().clone();
        let write = defs().into_iter().find(|def| def.name == "write_file").unwrap();
        assert_eq!(coerce_args(&write, &text)["content"], "");
    }
    let def = defs().into_iter().find(|def| def.name == "task").unwrap();
    assert!(check_args(&def, json!({"action": ""}).as_object().unwrap()).is_err());
}

#[test]
fn a_value_that_is_not_allowed_is_answered_with_all_that_are() {
    let mut def = shell();
    def.parameters["properties"]["path"] = json!({"type": "string", "enum": ["a", "b", "c", "d", "e"]});
    let error = check_args(&def, &object(json!({"path": "f"}))).unwrap_err();
    assert!(error.contains(r#"'path': value is not one of ["a","b","c","d","e"]"#), "{error}");
}
