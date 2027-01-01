#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kuang::config::{DecisionFormat, DecisionSettings};
use kuang::llm::{Asked, DecisionClient, DecisionQuestion, LlmError};
use kuang::store::Usage;
use oc_kit::config::Secret;
use serde_json::{Value, json};
use support::llm::{Waits, nowhere};
use support::model_server::{ModelServer, Reply};
use url::Url;

const KEY: &str = "decision-key-1234567890";
const EVIDENCE: &str = "{\"answer\": \"I have set the reminder.\"}\nNo tool was called.";
const FORMATS: [DecisionFormat; 2] = [DecisionFormat::Systemone, DecisionFormat::Decisions];

type Probabilities = BTreeMap<String, BTreeMap<String, f64>>;
type Answered = Result<(Probabilities, Usage), LlmError>;

fn settings(format: DecisionFormat, base_url: Url) -> DecisionSettings {
    DecisionSettings {
        format,
        base_url,
        api_key: Some(Secret::new(KEY)),
        model: "kev-4b".into(),
        active: false,
        context_chars: 24000,
        thresholds: Default::default(),
    }
}

fn questions() -> Vec<DecisionQuestion> {
    let option = |value: &str, description: &str| (value.to_owned(), description.to_owned());
    vec![
        DecisionQuestion {
            name: "claimed_task".into(),
            instructions: "Does the answer say that a task was created?".into(),
            asked: Asked::YesNo,
        },
        DecisionQuestion {
            name: "objective".into(),
            instructions: "Was the objective reached?".into(),
            asked: Asked::Choice(vec![
                option("met", "It was reached."),
                option("not_met", "It was not."),
                option("blocked", "Something stood in the way."),
            ]),
        },
    ]
}

async fn ask(server: &ModelServer, format: DecisionFormat) -> Answered {
    DecisionClient::new(&settings(format, server.url())).unwrap().ask(EVIDENCE, &questions()).await
}

/// An answer to both questions, of which the parts under test are given.
fn body(format: DecisionFormat, yes: Value, choice: Value) -> Value {
    let answers = match format {
        DecisionFormat::Systemone => json!({
            "claimed_task": {"type": "noul", "noul": yes},
            "objective": {"type": "choice", "choice": "met", "confidence": 0.7, "probabilities": choice},
        }),
        DecisionFormat::Decisions => {
            let entries = choice.as_object().into_iter().flatten();
            let listed: Vec<Value> = entries.map(|(v, p)| json!({"value": v, "probability": p})).collect();
            json!([
                {"type": "choice", "name": "objective", "choice": "met", "confidence": 0.7, "probabilities": listed},
                {"type": "predicate", "name": "claimed_task", "probability": yes},
            ])
        }
    };
    json!({"model": "/models/kev.gguf", "answers": answers, "usage": {"input_tokens": 239, "output_tokens": 0}})
}

fn choice() -> Value {
    json!({"met": 0.7, "not_met": 0.2, "blocked": 0.1})
}

/// The names of the questions that a server's answer settles.
async fn settled(format: DecisionFormat, body: &Value) -> Vec<String> {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(200, body.to_string()));
    ask(&server, format).await.unwrap().0.into_keys().collect()
}

#[tokio::test]
async fn a_system_one_server_is_sent_the_evidence_as_a_string_and_the_questions_by_name() {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(200, body(DecisionFormat::Systemone, json!(0.8), choice()).to_string()));
    ask(&server, DecisionFormat::Systemone).await.unwrap();
    let expected = json!({
        "model": "kev-4b",
        "state": EVIDENCE,
        "questions": {
            "claimed_task": {"type": "noul", "instructions": "Does the answer say that a task was created?"},
            "objective": {
                "type": "choice",
                "instructions": "Was the objective reached?",
                "criteria": {
                    "met": "It was reached.",
                    "not_met": "It was not.",
                    "blocked": "Something stood in the way.",
                },
            },
        },
    });
    assert_eq!(server.requests(), [expected]);
    let options = r#"{"met":"It was reached.","not_met":"It was not.","blocked":"Something stood in the way."}"#;
    assert!(server.texts()[0].contains(options), "{}", server.texts()[0]);
    let (path, headers) = &server.seen()[0];
    assert_eq!(path, "/v1/systemone");
    assert_eq!(headers["authorization"], format!("Bearer {KEY}"));
}

#[tokio::test]
async fn a_decisions_server_is_sent_the_evidence_as_a_string_and_a_list_of_questions() {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(200, body(DecisionFormat::Decisions, json!(0.8), choice()).to_string()));
    ask(&server, DecisionFormat::Decisions).await.unwrap();
    let expected = json!({
        "model": "kev-4b",
        "input": EVIDENCE,
        "questions": [
            {
                "type": "predicate",
                "name": "claimed_task",
                "instructions": "Does the answer say that a task was created?",
            },
            {
                "type": "choice",
                "name": "objective",
                "instructions": "Was the objective reached?",
                "choices": [
                    {"value": "met", "description": "It was reached."},
                    {"value": "not_met", "description": "It was not."},
                    {"value": "blocked", "description": "Something stood in the way."},
                ],
            },
        ],
    });
    assert_eq!(server.requests(), [expected]);
    assert_eq!(server.seen()[0].0, "/v1/decisions");
}

#[tokio::test]
async fn an_address_without_the_version_gets_it() {
    for given in ["", "/v1", "/v1/", "/proxy", "/proxy/v1"] {
        let server = ModelServer::start().await;
        let mut url = server.url();
        url.set_path(given);
        ask_at(url).await.unwrap_err();
        let prefix = if given.starts_with("/proxy") { "/proxy" } else { "" };
        assert_eq!(server.seen()[0].0, format!("{prefix}/v1/systemone"), "{given}");
    }
}

async fn ask_at(url: Url) -> Answered {
    DecisionClient::new(&settings(DecisionFormat::Systemone, url)).unwrap().ask(EVIDENCE, &questions()).await
}

#[tokio::test]
async fn both_formats_give_the_same_probabilities() {
    for format in FORMATS {
        let server = ModelServer::start().await;
        server.reply(Reply::Status(200, body(format, json!(0.8), choice()).to_string()));
        let (probabilities, usage) = ask(&server, format).await.unwrap();
        let of = |pairs: &[(&str, f64)]| pairs.iter().map(|(k, p)| ((*k).to_owned(), *p)).collect();
        let expected: Probabilities = [
            ("claimed_task".to_owned(), of(&[("yes", 0.8)])),
            ("objective".to_owned(), of(&[("met", 0.7), ("not_met", 0.2), ("blocked", 0.1)])),
        ]
        .into();
        assert_eq!(probabilities, expected, "{format:?}");
        assert_eq!(usage, Usage { input: 239, output: 0 });
    }
}

#[tokio::test]
async fn a_server_that_reports_no_usage_gets_an_estimate() {
    for format in FORMATS {
        let server = ModelServer::start().await;
        let mut body = body(format, json!(0.8), choice());
        body.as_object_mut().unwrap().remove("usage");
        server.reply(Reply::Status(200, body.to_string()));
        let (_, usage) = ask(&server, format).await.unwrap();
        assert!(usage.input as usize > EVIDENCE.len() / 3, "{usage:?}");
        assert_eq!(usage.output, 0);
    }
}

#[tokio::test]
async fn a_number_that_is_no_probability_is_no_answer() {
    for format in FORMATS {
        for bad in [json!("0.8"), json!(null), json!(true), json!([0.8]), json!(-0.01), json!(1.7)] {
            assert_eq!(settled(format, &body(format, bad.clone(), choice())).await, ["objective"], "{format:?} {bad}");
            let choice = json!({"met": bad, "not_met": 0.2, "blocked": 0.1});
            assert_eq!(settled(format, &body(format, json!(0.8), choice)).await, ["claimed_task"], "{format:?} {bad}");
        }
        for edge in [json!(0), json!(1), json!(0.0), json!(1.0)] {
            assert_eq!(settled(format, &body(format, edge, choice())).await.len(), 2);
        }
    }
}

#[tokio::test]
async fn a_choice_needs_every_option_and_a_sum_of_one() {
    for format in FORMATS {
        for (choice, usable) in [
            (json!({"met": 0.8, "not_met": 0.2}), false),
            (json!({}), false),
            (json!(null), false),
            (json!({"met": 0.7, "not_met": 0.2, "blocked": 0.16}), false),
            (json!({"met": 0.7, "not_met": 0.2, "blocked": 0.04}), false),
            (json!({"met": 0.7, "not_met": 0.2, "blocked": 0.15}), true),
            (json!({"met": 0.7, "not_met": 0.2, "blocked": 0.05}), true),
            (json!({"met": 0.7, "not_met": 0.2, "blocked": 0.1, "other": 0.0}), true),
            (json!({"met": 0.4, "not_met": 0.1, "blocked": 0.1, "other": 0.4}), false),
        ] {
            let names = settled(format, &body(format, json!(0.8), choice.clone())).await;
            assert_eq!(names.contains(&"objective".to_owned()), usable, "{format:?} {choice}");
            assert!(names.contains(&"claimed_task".to_owned()));
        }
    }
}

#[tokio::test]
async fn a_refusal_and_a_missing_question_are_no_answer() {
    let refused = json!({"type": "refusal", "noul": 0.9, "probability": 0.9});
    let mut body_of = body(DecisionFormat::Systemone, json!(0.8), choice());
    body_of["answers"]["claimed_task"] = refused.clone();
    assert_eq!(settled(DecisionFormat::Systemone, &body_of).await, ["objective"]);
    body_of["answers"].as_object_mut().unwrap().remove("claimed_task");
    assert_eq!(settled(DecisionFormat::Systemone, &body_of).await, ["objective"]);

    let mut body_of = body(DecisionFormat::Decisions, json!(0.8), choice());
    body_of["answers"][1] = refused;
    body_of["answers"][1]["name"] = json!("claimed_task");
    assert_eq!(settled(DecisionFormat::Decisions, &body_of).await, ["objective"]);
    body_of["answers"].as_array_mut().unwrap().pop();
    assert_eq!(settled(DecisionFormat::Decisions, &body_of).await, ["objective"]);
}

#[tokio::test]
async fn an_answer_of_another_type_is_no_answer() {
    let mut given = body(DecisionFormat::Systemone, json!(0.8), choice());
    given["answers"]["claimed_task"]["type"] = json!("score");
    assert_eq!(settled(DecisionFormat::Systemone, &given).await, ["objective"]);
    let mut given = body(DecisionFormat::Decisions, json!(0.8), choice());
    given["answers"][0]["type"] = json!("score");
    assert_eq!(settled(DecisionFormat::Decisions, &given).await, ["claimed_task"]);
}

#[tokio::test]
async fn two_different_answers_to_one_question_are_no_answer() {
    let mut given = body(DecisionFormat::Decisions, json!(0.8), choice());
    let second = json!({"type": "predicate", "name": "claimed_task", "probability": 0.1});
    given["answers"].as_array_mut().unwrap().push(second);
    assert_eq!(settled(DecisionFormat::Decisions, &given).await, ["objective"]);
    let mut given = body(DecisionFormat::Decisions, json!(0.8), choice());
    given["answers"][0]["probabilities"].as_array_mut().unwrap().push(json!({"value": "met", "probability": 0.1}));
    assert_eq!(settled(DecisionFormat::Decisions, &given).await, ["claimed_task"]);
}

#[tokio::test]
async fn extra_fields_and_extra_questions_are_ignored() {
    let mut given = body(DecisionFormat::Systemone, json!(0.8), choice());
    given["answers"]["claimed_task"]["legend"] = json!({"0": "no"});
    given["answers"]["weather"] = json!({"type": "noul", "noul": 0.5});
    given["timing"] = json!(3);
    assert_eq!(settled(DecisionFormat::Systemone, &given).await, ["claimed_task", "objective"]);
    let mut given = body(DecisionFormat::Decisions, json!(0.8), choice());
    given["answers"][1]["note"] = json!("sure");
    given["answers"].as_array_mut().unwrap().push(json!({"type": "predicate", "name": "weather", "probability": 0.5}));
    given["answers"].as_array_mut().unwrap().push(json!("noise"));
    assert_eq!(settled(DecisionFormat::Decisions, &given).await, ["claimed_task", "objective"]);
}

#[tokio::test]
async fn a_body_that_is_no_list_of_answers_is_an_error() {
    for format in FORMATS {
        for body in ["", "not json", "[]", "{}", r#"{"answers": "none"}"#, r#"{"answers": {"claimed_task": NaN}}"#] {
            let server = ModelServer::start().await;
            server.reply(Reply::Status(200, body.into()));
            let error = ask(&server, format).await.unwrap_err();
            assert!(matches!(error, LlmError::BadResponse(_)), "{format:?} {body}: {error}");
        }
    }
}

#[tokio::test]
async fn a_body_without_end_is_not_read_to_its_end() {
    let server = ModelServer::start().await;
    server.reply(Reply::Status(200, format!("{{\"answers\": \"{}\"}}", "x".repeat(2 << 20))));
    let error = ask(&server, DecisionFormat::Systemone).await.unwrap_err();
    assert!(error.to_string().contains("too long"), "{error}");
}

#[tokio::test]
async fn a_failing_server_is_asked_once() {
    for (status, expected) in [
        (302, LlmError::Status(302)),
        (400, LlmError::Status(400)),
        (401, LlmError::Unauthorized),
        (429, LlmError::RateLimited { retry_after: None }),
        (500, LlmError::Status(500)),
        (501, LlmError::Status(501)),
    ] {
        for format in FORMATS {
            let server = ModelServer::start().await;
            server.reply(Reply::Status(status, "{}".into()));
            assert_eq!(ask(&server, format).await.unwrap_err(), expected);
            assert_eq!(server.requests().len(), 1, "{status}");
        }
    }
}

#[tokio::test]
async fn a_server_that_is_not_there_is_an_error() {
    assert_eq!(ask_at(nowhere()).await.unwrap_err(), LlmError::Unreachable);
}

#[tokio::test]
async fn a_server_that_hangs_is_given_up_on_whether_or_not_it_has_begun_to_answer() {
    const LIMIT: Duration = Duration::from_millis(300);
    for begun in [false, true] {
        let server = ModelServer::start().await;
        if begun {
            server.reply(Reply::Slow(Duration::from_secs(60)));
        } else {
            server.follow(|_| (Duration::from_secs(60), Reply::Empty));
        }
        let settings = settings(DecisionFormat::Systemone, server.url());
        let client = DecisionClient::with_timeout(&settings, LIMIT).unwrap();
        let started = Instant::now();
        assert_eq!(client.ask(EVIDENCE, &questions()).await.unwrap_err(), LlmError::TimedOut);
        assert!(started.elapsed() >= LIMIT && started.elapsed() < Duration::from_secs(10));
    }
}

#[tokio::test]
async fn a_body_that_keeps_dripping_does_not_outlast_the_limit() {
    const LIMIT: Duration = Duration::from_millis(400);
    let server = ModelServer::start().await;
    server.reply(Reply::Drip(Duration::from_millis(20)));
    let client = DecisionClient::with_timeout(&settings(DecisionFormat::Decisions, server.url()), LIMIT).unwrap();
    let started = Instant::now();
    assert_eq!(client.ask(EVIDENCE, &questions()).await.unwrap_err(), LlmError::TimedOut);
    assert!(started.elapsed() >= LIMIT && started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn the_key_and_the_evidence_stay_out_of_the_log() {
    let waits = Waits::record();
    let server = ModelServer::start().await;
    server.reply(Reply::Status(
        400,
        json!({"error": {"type": "invalid_state", "message": format!("bad state {EVIDENCE} for {KEY}")}}).to_string(),
    ));
    let settings = settings(DecisionFormat::Systemone, server.url());
    tracing::info!(?settings, "as given");
    DecisionClient::new(&settings).unwrap().ask(EVIDENCE, &questions()).await.unwrap_err();
    let log = waits.text();
    let host = format!("127.0.0.2:{}", server.url().port().unwrap());
    let line = log.lines().find(|line| line.contains("refused a request")).unwrap();
    assert!(line.contains("400") && line.contains("invalid_state") && line.contains(&host), "{line}");
    assert!(log.contains("as given") && !log.contains(KEY) && !log.contains("reminder"), "{log}");
}

#[test]
fn a_key_that_cannot_be_sent_is_refused_without_repeating_it() {
    let mut settings = settings(DecisionFormat::Systemone, nowhere());
    settings.api_key = Some(Secret::new("two\nlines"));
    let error = DecisionClient::new(&settings).err().unwrap().to_string();
    assert!(error.contains("The api_key of app.decision has characters that cannot be sent."), "{error}");
}
