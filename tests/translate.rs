//! Calls that the model describes in plain words, and what becomes of them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::config::{BackendConfig, Permission, Provider, Settings};
use kuang::engine::Advance;
use kuang::store::changes::Source;
use kuang::store::skills::NewVersion;
use kuang::store::{Role, Run, RunStatus, Step, StepKind, StepStatus, Task, TaskFilter, TaskMode, TaskStatus, Worker};
use kuang::tools::args::{check_args, coerce_args};
use kuang::tools::defs::defs;
use kuang::tools::invented::invented;
use kuang::tools::translate::{Translated, read};
use kuang::tools::{skills, tasks, workers};
use serde_json::{Map, Value, json};
use support::engine::{Fixture, calls, engine_with, failed, until};
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

const TASK: &str = "task";
const WORKER: &str = "worker_delegation";
const SKILL: &str = "skill";
const NOT_TRANSLATED: &str = "This call could not be understood; make it again in simpler words, with one thing in \
each call.";
const ALONE: &str = "Give description and nothing else, as a text that says what is to be done.";

async fn plain() -> Fixture {
    plain_with(|_| {}).await
}

async fn plain_with(change: impl FnOnce(&mut Settings)) -> Fixture {
    engine_with(|settings| {
        settings.plain_calls.enabled = true;
        change(settings);
    })
    .await
}

fn described(tool: &str, text: &str) -> Reply {
    calls(&[(tool, json!({"description": text}))])
}

fn answer(value: &Value) -> Reply {
    Reply::Text(value.to_string())
}

fn add(content: &str) -> Value {
    json!({"action": "add", "content": content})
}

/// Has the model make a call in plain words, the translator answer it, and the model end the run.
async fn asked(f: &Fixture, tool: &str, text: &str, translation: &Value) -> Run {
    f.server.reply(described(tool, text));
    f.server.reply(answer(translation));
    f.server.reply(Reply::Text("Done.".into()));
    f.ask("go").await
}

async fn results(f: &Fixture, run: &Run) -> Vec<String> {
    let messages = f.messages(run).await;
    messages.into_iter().filter(|m| m.role == Role::Tool).map(|m| m.content).collect()
}

/// The ids and arguments of the calls that the run has saved.
async fn saved_calls(f: &Fixture, run: &Run) -> Vec<(String, Value)> {
    let calls = f.messages(run).await.into_iter().flat_map(|message| message.tool_calls);
    calls.map(|call| (call.id, serde_json::from_str(&call.arguments).unwrap())).collect()
}

async fn tasks(f: &Fixture) -> Vec<Task> {
    let mut tasks = f.store.store.tasks_in(f.thread, TaskFilter::All).await.unwrap();
    tasks.sort_by_key(|task| task.id);
    tasks
}

async fn contents(f: &Fixture) -> Vec<String> {
    tasks(f).await.into_iter().map(|task| task.content).collect()
}

async fn workers(f: &Fixture) -> Vec<Worker> {
    f.store.store.workers_in(f.thread, false).await.unwrap()
}

async fn translations(f: &Fixture, run: &Run) -> Vec<Step> {
    let steps = f.store.store.steps(run.id).await.unwrap();
    steps.into_iter().filter(|step| step.kind == StepKind::Translation).collect()
}

/// What the translator was given in the request of this number.
fn prompt(f: &Fixture, number: usize) -> String {
    let request = &f.server.requests()[number];
    assert_eq!((&request["messages"][0]["role"], &request["tools"]), (&json!("user"), &Value::Null));
    request["messages"][0]["content"].as_str().unwrap().to_owned()
}

fn from_text(text: &str) -> Vec<Value> {
    let Some(Translated::Calls(calls)) = read(text) else { panic!("no calls in {text}") };
    calls.into_iter().map(Value::Object).collect()
}

#[tokio::test]
async fn one_description_becomes_several_calls_and_each_is_checked() {
    let three =
        json!([add("Water the moss"), {"action": "add", "content": "x", "schedule_type": "hourly"}, add("Rest")]);
    let f = plain().await;
    let run = asked(&f, TASK, "Three things", &three).await;

    assert_eq!(run.status, RunStatus::Done);
    let steps = ["model done", "translation done", "tool done", "tool failed", "tool done", "model done"];
    assert_eq!(f.steps(&run).await, steps);
    assert_eq!(contents(&f).await, ["Water the moss", "Rest"]);
    let said = results(&f, &run).await;
    assert!(said[0].starts_with("Added task ") && said[2].starts_with("Added task "), "{said:?}");
    assert!(said[1].starts_with("Correct these arguments and call the tool again: 'schedule_type'"), "{said:?}");
    let ids: Vec<String> = saved_calls(&f, &run).await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["call_0-1", "call_0-2", "call_0-3"]);
    let [step] = &translations(&f, &run).await[..] else { panic!("not one translation") };
    assert_eq!(step.input, json!({"tool": "task", "description": "Three things"}));

    let f = plain_with(|s| s.tools = [(TASK.into(), Permission::Ask)].into()).await;
    let run = asked(&f, TASK, "Three things", &three).await;
    assert_eq!((run.status, f.steps(&run).await.last().unwrap().as_str()), (RunStatus::Waiting, "tool waiting"));
    let step = f.store.store.open_steps(run.id).await.unwrap().remove(0);
    assert_eq!(step.call_id.as_deref(), Some("call_0-1"));
    assert!(f.engine.decide(step.id, true).await.unwrap());
    assert_eq!(f.drive(&run).await.status, RunStatus::Waiting);
    let step = f.store.store.open_steps(run.id).await.unwrap().remove(0);
    assert_eq!(step.call_id.as_deref(), Some("call_0-3"));
    assert!(f.engine.decide(step.id, false).await.unwrap());
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    assert_eq!(contents(&f).await, ["Water the moss"]);
    assert_eq!(results(&f, &run).await[2], "The owner declined this call.");
}

#[tokio::test]
async fn an_unclear_description_is_answered_with_the_question() {
    let f = plain().await;
    let unclear = json!({"error": "ambiguous", "clarification_needed": "Which day?"});
    let run = asked(&f, TASK, "Remind me", &unclear).await;
    assert_eq!(results(&f, &run).await, ["Which day?"]);
    assert_eq!(f.steps(&run).await, ["model done", "translation failed", "model done"]);
    assert_eq!(saved_calls(&f, &run).await, [("call_0".into(), json!({"description": "Remind me"}))]);

    // Nothing is done by halves.
    let run = asked(&f, TASK, "Water the moss and remind me", &json!([add("Water the moss"), unclear])).await;
    assert_eq!(results(&f, &run).await, ["Which day?"]);
    assert!(tasks(&f).await.is_empty());

    let run = asked(&f, TASK, "Hm", &json!({"error": "ambiguous"})).await;
    assert_eq!(results(&f, &run).await, ["The description is not clear; say exactly what is to be done."]);
}

#[tokio::test]
async fn text_that_is_no_json_is_asked_for_once_more_and_then_refused() {
    let f = plain().await;
    f.server.reply(described(TASK, "Water the moss"));
    f.server.reply(Reply::Text("I would add a task.".into()));
    f.server.reply(answer(&add("Water the moss")));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(contents(&f).await, ["Water the moss"]);
    let request = &f.server.requests()[2];
    let roles: Vec<&str> =
        request["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(request["messages"][1]["content"], "I would add a task.");
    let [step] = &translations(&f, &run).await[..] else { panic!("not one translation") };
    assert_eq!((step.usage.input, step.usage.output), (22, 14), "both answers count");

    // A list without any call, one with something else in it, and arguments that would be translated again.
    for useless in ["Sorry.", "[]", "[1]", "\"add\"", r#"{"description": "Water the moss"}"#] {
        f.server.reply(described(TASK, "Water the moss again"));
        f.server.reply(Reply::Text(useless.into()));
        f.server.reply(Reply::Text(useless.into()));
        f.server.reply(Reply::Text("Then not.".into()));
        let run = f.ask("go").await;
        assert_eq!(run.status, RunStatus::Done);
        assert_eq!(results(&f, &run).await, [NOT_TRANSLATED], "{useless}");
        assert_eq!(f.steps(&run).await, ["model done", "translation failed", "model done"]);
    }
    assert_eq!(tasks(&f).await.len(), 1);
}

#[tokio::test]
async fn an_answer_that_was_cut_off_is_not_used() {
    let f = plain().await;
    f.server.reply(described(TASK, "Two things"));
    f.server.reply(Reply::Truncated(add("a").to_string()));
    f.server.reply(answer(&json!([add("a"), add("b")])));
    f.server.reply(Reply::Text("Done.".into()));
    f.ask("go").await;
    assert_eq!(contents(&f).await, ["a", "b"]);
}

#[test]
fn line_breaks_inside_strings_are_repaired() {
    let expected = [json!({"action": "add", "content": "one\ntwo\tthree"})];
    assert_eq!(from_text("{\"action\": \"add\",\n \"content\": \"one\ntwo\tthree\"}"), expected);
    assert_eq!(from_text("[{\"action\": \"add\", \"content\": \"one\ntwo\\tthree\"}]"), expected);
}

#[test]
fn a_code_fence_around_the_json_is_removed() {
    let expected = [json!({"action": "list"})];
    for text in [
        "```json\n{\"action\": \"list\"}\n```",
        "```\n[{\"action\": \"list\"}]\n```\n",
        "Here it is:\n```json\n[{\"action\": \"list\"}]\n```\nThat is all.",
        "Here: {\"action\": \"list\"}.",
        "<think>Maybe {\"action\": \"add\"}?</think>\n{\"action\": \"list\"}",
    ] {
        assert_eq!(from_text(text), expected, "{text}");
    }
}

#[tokio::test]
async fn a_request_for_the_list_needs_no_model() {
    let f = plain().await;
    for (text, arguments) in [
        ("list all tasks", json!({"action": "list", "status": "all"})),
        ("  Show Me All Active Tasks! ", json!({"action": "list"})),
        ("list", json!({"action": "list"})),
        ("show completed tasks.", json!({"action": "list", "status": "completed"})),
        ("list paused", json!({"action": "list", "status": "paused"})),
    ] {
        let before = f.server.requests().len();
        f.server.reply(described(TASK, text));
        f.server.reply(Reply::Text("Here.".into()));
        let run = f.ask("go").await;
        assert_eq!(f.server.requests().len() - before, 2, "{text}");
        assert_eq!(saved_calls(&f, &run).await[0].1, arguments);
        assert_eq!(f.steps(&run).await, ["model done", "translation done", "tool done", "model done"]);
    }
    // The same words mean something else for workers.
    asked(&f, WORKER, "list", &json!({"action": "status"})).await;
}

#[tokio::test]
async fn a_stop_during_the_translation_does_not_lose_or_double_a_call() {
    let mut f = plain().await;
    let run = f.send("go").await;
    f.server.reply(described(WORKER, "Find moss, then compare it"));
    assert_eq!(f.advance(&run).await, Advance::Again);
    f.server.reply(Reply::Hold(Duration::from_secs(60)));
    f.stop_during(&run, until(|| f.server.requests().len() == 2)).await;

    assert_eq!(f.reboot().await, [f.thread]);
    assert_eq!(f.steps(&run).await, ["model done", "translation failed"]);
    let two = json!([{"objective": "Find moss"}, {"objective": "Compare", "depends_on_previous": true}]);
    f.server.reply(answer(&two));
    assert_eq!(f.advance(&run).await, Advance::Again);
    assert_eq!(f.steps(&run).await.last().unwrap(), "translation done");

    // From here on the calls are there, before each of them and in the middle.
    for done in [0, 1] {
        f.reboot().await;
        assert_eq!(workers(&f).await.len(), done);
        assert_eq!(f.advance(&run).await, Advance::Again);
    }
    assert_eq!(f.server.requests().len(), 3, "it is not translated again");
    let [first, second] = &workers(&f).await[..] else { panic!("not two workers") };
    assert_eq!((first.objective.as_str(), second.objective.as_str()), ("Find moss", "Compare"));
    assert_eq!(second.needs, [first.run.id]);
    f.server.reply(Reply::Text("They are on their way.".into()));
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_translation_that_stops_the_server_three_times_is_given_up() {
    let mut f = plain().await;
    let run = f.send("go").await;
    f.server.reply(described(TASK, "Water the moss"));
    f.advance(&run).await;
    for attempt in 1..=3 {
        assert!(results(&f, &run).await.is_empty());
        f.server.reply(Reply::Hold(Duration::from_secs(60)));
        f.stop_during(&run, until(|| f.server.requests().len() == 1 + attempt)).await;
        f.reboot().await;
    }
    let given_up = "The server stopped three times during this call, so do not repeat it and try another way.";
    assert_eq!(results(&f, &run).await, [given_up]);
    f.server.reply(Reply::Text("I could not.".into()));
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_cancelled_translation_has_done_nothing() {
    let f = plain().await;
    let run = f.send("go").await;
    f.server.reply(described(TASK, "Water the moss"));
    f.advance(&run).await;
    f.server.reply(Reply::Hold(Duration::from_secs(60)));
    let token = CancellationToken::new();
    let cancelling = async {
        until(|| f.server.requests().len() == 2).await;
        assert!(f.store.store.end_run(run.id, RunStatus::Cancelled, None).await.unwrap());
        token.cancel();
    };
    let (advanced, ()) = tokio::join!(f.engine.advance(run.id, &token), cancelling);
    assert_eq!(advanced.unwrap(), Advance::Ended(RunStatus::Cancelled));
    assert_eq!(results(&f, &run).await, ["Not done: the run was stopped."]);
    f.server.reply(Reply::Text("Hello.".into()));
    assert_eq!(f.ask("Still there?").await.status, RunStatus::Done);
}

#[tokio::test]
async fn more_than_twenty_calls_are_refused() {
    let many = |count: usize| Value::from((0..count).map(|n| add(&format!("Task {n}"))).collect::<Vec<_>>());
    let f = plain().await;
    let run = asked(&f, TASK, "Many", &many(21)).await;
    assert_eq!(
        results(&f, &run).await,
        ["This description asks for 21 calls; describe at most 20 in one call and the others in another."]
    );
    assert!(tasks(&f).await.is_empty());
    asked(&f, TASK, "Not quite as many", &many(20)).await;
    assert_eq!(tasks(&f).await.len(), 20);
}

#[tokio::test]
async fn the_current_time_is_in_the_translation_prompt() {
    let f = plain_with(|s| s.timezone = "Asia/Tokyo".into()).await;
    let today = || jiff::Timestamp::now().in_tz("Asia/Tokyo").unwrap().strftime("%A, %Y-%m-%d %H:%M").to_string();
    let (before, after) = (today(), {
        asked(&f, TASK, "Remind me tomorrow to water the moss", &add("Water the moss")).await;
        today()
    });
    let text = prompt(&f, 1);
    let line = |time: &str| format!("Current date and time: {time} (Asia/Tokyo, UTC+09:00)");
    assert!(text.contains(&line(&before)) || text.contains(&line(&after)), "{text}");
}

#[tokio::test]
async fn the_translator_is_given_what_it_needs_and_nothing_of_the_conversation() {
    let f = plain().await;
    asked(&f, TASK, "Water the moss", &add("Water the moss")).await;
    let text = prompt(&f, 1);
    assert!(text.contains("There are no active tasks.") && !text.contains("go\n"), "{text}");
    for part in ["- action (add | update | complete", "required", "- day_of_month (whole number from 1 to 31)"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert!(text.ends_with("Water the moss"), "{text}");

    let id = tasks(&f).await[0].id;
    asked(&f, WORKER, "Find secret {now} moss", &json!({"objective": "Find moss"})).await;
    let text = prompt(&f, 4);
    assert!(text.contains("There are no open workers.") && text.ends_with("Find secret {now} moss"), "{text}");
    assert!(
        text.contains("orchestrator: worker_delegation, task, append_memory, skill;")
            && !text.contains("Water the moss"),
        "{text}"
    );
    for left in ["{arguments}", "{numbers}", "{description}"] {
        assert!(!text.contains(left), "{left}: {text}");
    }

    let worker = workers(&f).await[0].run.id;
    asked(&f, WORKER, "What is running?", &json!({"action": "status"})).await;
    assert!(prompt(&f, 7).contains(&format!("Numbers of the open workers: {worker}.")), "{}", prompt(&f, 7));
    asked(&f, TASK, "The moss is wet", &json!({"action": "complete", "task_id": id, "reason": "It is wet."})).await;
    assert!(prompt(&f, 10).contains(&format!("Numbers of the active tasks: {id} (reminder).")), "{}", prompt(&f, 10));
    assert_eq!(tasks(&f).await[0].status, TaskStatus::Completed);
}

/// The prompt says that a time is worked out, so its list of arguments must not offer others.
#[tokio::test]
async fn the_translator_is_told_of_one_form_of_a_time_only() {
    let f = plain().await;
    asked(&f, TASK, "Water the moss", &add("Water the moss")).await;
    asked(&f, WORKER, "Find moss", &json!({"objective": "Find moss"})).await;
    for (request, argument) in [(1, "- at (text): "), (4, "- not_before (text): ")] {
        let text = prompt(&f, request);
        let line = text.lines().find(|line| line.starts_with(argument)).unwrap();
        assert!(line.contains("`2026-12-28T09:00`") && line.contains("`in 10 minutes`"), "{line}");
        assert!(!line.contains("tomorrow") && !line.contains("16:20"), "{line}");
    }
}

#[tokio::test]
async fn a_new_time_for_an_autonomous_task_leaves_its_work_as_it_is() {
    let f = plain().await;
    let work = json!({"action": "add", "content": "News", "schedule_type": "daily", "at": "08:00",
                      "execution_mode": "autonomous_notify", "ai_prompt": "Sum up the news."});
    asked(&f, TASK, "Sum up the news every day", &work).await;
    let id = tasks(&f).await[0].id;
    let weekly = json!({"action": "update", "task_id": id, "schedule_type": "weekly", "day_of_week": "mon",
                        "at": "09:00"});
    asked(&f, TASK, "Change it to every Monday at 9", &weekly).await;
    let text = prompt(&f, 4);
    assert!(text.contains(&format!("Numbers of the active tasks: {id} (autonomous).")), "{text}");
    assert!(!text.contains("Sum up the news."), "{text}");
    let task = tasks(&f).await.remove(0);
    assert_eq!((task.mode, task.prompt.as_deref()), (TaskMode::AutonomousNotify, Some("Sum up the news.")));
}

/// The descriptions in the examples of a prompt, each with the answers to it.
fn examples(prompt: &'static str) -> Vec<(&'static str, Vec<Translated>)> {
    let (_, text) = prompt.split_once("# Examples\n").unwrap();
    let (text, _) = text.split_once("# Now\n").unwrap();
    let blocks = text.split("\n\n").map(str::trim).filter(|block| block.starts_with('"'));
    let of_block = |block: &'static str| {
        let (description, answers) = block.split_once('\n').unwrap();
        (description, answers.lines().map(|line| read(line).unwrap_or_else(|| panic!("{line}"))).collect())
    };
    blocks.map(of_block).collect()
}

/// The arguments of every call in the examples, once the tool has taken them.
fn taken(tool: &str, prompt: &'static str, reads: impl Fn(&Map<String, Value>) -> Result<(), String>) -> Vec<Value> {
    let def = defs().into_iter().find(|def| def.name == tool).unwrap();
    let mut taken = Vec::new();
    for (description, answers) in examples(prompt) {
        for answer in answers {
            let Translated::Calls(calls) = answer else { continue };
            for args in calls {
                let said = check_args(&def, &args).and_then(|()| reads(&coerce_args(&def, &args)));
                assert_eq!(said, Ok(()), "{description}: {args:?}");
                taken.push(Value::Object(args));
            }
        }
    }
    taken
}

#[test]
fn the_tools_take_every_example_of_the_prompts() {
    let (task, worker) =
        (include_str!("../prompts/translate_task.txt"), include_str!("../prompts/translate_worker_delegation.txt"));
    // The time that the examples name.
    for prompt in [task, worker] {
        assert!(prompt.contains("In these it is Monday, 2026-03-02 10:00."));
    }
    let now = time::macros::datetime!(2026-03-02 10:00 UTC);

    let calls = taken(TASK, task, |args| tasks::Asked::read(args, now, "UTC").map(drop));
    let updates: Vec<&Value> = calls.iter().filter(|args| args["action"] == "update").collect();
    let weekly = json!({"action": "update", "task_id": 7, "schedule_type": "weekly", "day_of_week": "mon",
                        "at": "09:00"});
    assert!(calls.len() > 12 && updates.contains(&&weekly), "{calls:?}");
    assert!(updates.iter().all(|args| args["execution_mode"].is_null()), "{updates:?}");

    let skill = include_str!("../prompts/translate_skill.txt");
    let calls = taken(SKILL, skill, |args| skills::Asked::read(args).map(drop));
    for (description, answers) in examples(skill) {
        for answer in answers {
            let Translated::Calls(calls) = answer else { continue };
            assert_eq!(calls.iter().find_map(|args| invented(args, description)), None, "{description}");
        }
    }
    let action = |wanted: &str| calls.iter().filter(|args| args["action"] == wanted).count();
    assert!(action("add") > 2 && action("read") > 0 && action("search") > 0, "{calls:?}");
    assert!(examples(skill).iter().any(|(_, answers)| matches!(&answers[..], [Translated::Refused(_)])));

    let calls = taken(WORKER, worker, |args| workers::Asked::read(args, now, "UTC").map(drop));
    assert!(calls.len() > 9 && calls.iter().any(|args| args["context"].is_array()), "{calls:?}");
    let asks = |(_, answers): &(&str, Vec<Translated>)| {
        matches!(&answers[..], [Translated::Refused(question)]
            if question.contains("Give its number") && question.contains("both steps in one call"))
    };
    assert!(examples(worker).iter().any(asks), "a step whose results come from elsewhere");
}

#[tokio::test]
async fn worker_and_task_descriptions_with_outside_content_stay_marked() {
    let f = plain().await;
    let run = f.send("go").await;
    sqlx::query("UPDATE runs SET outside = 1 WHERE id = ?").bind(run.id).execute(&f.store.pool).await.unwrap();
    f.server.reply(calls(&[
        (WORKER, json!({"description": "Look into what the page says"})),
        (TASK, json!({"description": "Water the moss as the page says"})),
    ]));
    f.server.reply(answer(&json!({"objective": "Look", "context": ["The page says moss."]})));
    f.server.reply(answer(&add("Water the moss")));
    f.server.reply(Reply::Text("Done.".into()));
    f.drive(&run).await;

    let worker = &workers(&f).await[0];
    let query = "SELECT context FROM workers WHERE run_id = ?";
    let context: String = sqlx::query_scalar(query).bind(worker.run.id).fetch_one(&f.store.pool).await.unwrap();
    assert!(context.starts_with("<outside source=\"context\">The page says moss.</outside>"), "{context}");
    assert!(worker.run.outside && tasks(&f).await[0].outside);
    assert!(results(&f, &run).await[1].starts_with("<outside source=\"task\">"));
    assert!(f.messages(&run).await.iter().skip(1).all(|message| message.outside));
}

#[tokio::test]
async fn the_model_is_shown_one_argument_and_may_copy_the_form_it_sees_later() {
    let f = plain().await;
    asked(&f, TASK, "Water the moss", &add("Water the moss")).await;
    let request = &f.server.requests()[0];
    for tool in request["tools"].as_array().unwrap() {
        let (name, parameters) = (&tool["function"]["name"], &tool["function"]["parameters"]);
        let names: Vec<&String> = parameters["properties"].as_object().unwrap().keys().collect();
        if name == SKILL {
            // Reading and searching need no more words than the arguments.
            assert_eq!(names, ["action", "description", "skill_name", "query"]);
            assert_eq!(parameters["required"], json!(["action"]));
            continue;
        }
        let is_plain = [TASK, WORKER].contains(&name.as_str().unwrap());
        assert_eq!(names == ["description"], is_plain, "{name}: {names:?}");
        assert_eq!(parameters["required"] == json!(["description"]), is_plain);
    }
    let system = request["messages"][0]["content"].as_str().unwrap();
    for argument in ["schedule_type", "depends_on", "execution_mode", "ai_prompt", "objective"] {
        assert!(!system.contains(argument), "{argument}: {system}");
    }
    assert!(
        system.contains("# Tasks") && system.contains("# Delegation") && system.contains("plain words"),
        "{system}"
    );

    f.server.reply(calls(&[(TASK, add("Rest"))]));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "tool done", "model done"]);
    assert_eq!(contents(&f).await, ["Water the moss", "Rest"]);
}

#[tokio::test]
async fn a_skill_is_described_only_when_it_is_saved() {
    let f = plain().await;
    let saved = json!({"action": "add", "skill_name": "backup", "summary": "Saves a database",
                       "documentation": "1. Run it\n2. Look"});
    let refused = "For add give description, with skill_name and summary beside it at most. For read give only \
                   skill_name, for search only query.";
    // With the action or without it.
    for asked in [json!({"action": "add", "description": "Run it, then look"}), json!({"description": "Run it"})] {
        f.server.reply(calls(&[(SKILL, asked)]));
        f.server.reply(answer(&saved));
        f.server.reply(Reply::Text("Done.".into()));
        let run = f.ask("go").await;
        assert_eq!(f.steps(&run).await, ["model done", "translation done", "tool done", "model done"]);
    }
    let documentation = f.store.store.skill("backup").await.unwrap().unwrap().current.unwrap().documentation;
    assert_eq!(documentation, "1. Run it\n2. Look");
    let text = prompt(&f, 1);
    assert!(text.contains("There are no skills yet.") && text.ends_with("Run it, then look"), "{text}");
    assert!(text.contains("- documentation (text): "), "{text}");
    // So that a change gets the name that is there.
    assert!(prompt(&f, 4).contains("Names of the skills there are: backup."), "{}", prompt(&f, 4));

    f.server.reply(calls(&[(SKILL, json!({"action": "read", "skill_name": "backup"}))]));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "tool done", "model done"]);
    f.server.reply(calls(&[(SKILL, json!({"action": "read", "description": "How to save it"}))]));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "tool failed", "model done"]);
    assert_eq!(results(&f, &run).await, [refused]);
}

#[tokio::test]
async fn the_name_and_the_summary_can_stand_beside_the_description_of_a_skill() {
    let f = plain().await;
    let asked = json!({"action": "add", "skill_name": "shop-backup", "summary": "Saves the shop", "query": "",
                       "description": "Run it"});
    f.server.reply(calls(&[(SKILL, asked)]));
    // The model that translates has no say in what was given.
    f.server.reply(answer(&json!({"action": "add", "skill_name": "backup", "documentation": "Run it"})));
    f.server.reply(Reply::Text("Done.".into()));
    f.ask("go").await;
    let text = prompt(&f, 1);
    assert!(text.ends_with("Name of the skill: shop-backup\nSummary: Saves the shop\nRun it"), "{text}");
    let saved = f.store.store.skill("shop-backup").await.unwrap().unwrap().current.unwrap();
    assert_eq!((saved.summary.as_str(), saved.documentation.as_str()), ("Saves the shop", "Run it"));
    assert_eq!(f.store.store.skill("backup").await.unwrap(), None);
}

#[test]
fn what_the_description_of_a_skill_does_not_name_is_found() {
    let said = "Run pg_dump -Fc shop > /backup/shop.dump at 03:30, keep 14 of them, then look with `docker ps`. \
                See https://example.org/a?b=1 and config.yaml, not --force.";
    let found = |documentation: &str| {
        let Value::Object(args) = json!({"action": "add", "documentation": documentation}) else { unreachable!() };
        invented(&args, said)
    };
    for fine in [
        "1. Run `pg_dump -Fc shop > /backup/shop.dump`\n2. Keep 14\n10) Look: `docker  ps`",
        "```sh\npg_dump -Fc shop > /backup/shop.dump\n\ndocker ps\n```",
        "At 03:30 (see https://example.org/a?b=1), with config.yaml, never --force.",
        "- Look into /backup/shop.dump.\n- That is all - really.",
        "Nothing of that kind; e.g. words.",
        "**Look** into **/backup/shop.dump**, *then* see *config.yaml*. ***Keep 14***",
        "* Look into **the file /backup/shop.dump**",
    ] {
        assert_eq!(found(fine), None, "{fine}");
    }
    for (wrong, piece) in [
        ("Run `pg_dump shop`.", "pg_dump shop"),
        ("```\ndocker ps\ndocker rm shop\n```", "docker rm shop"),
        ("Keep 15.", "15"),
        ("Keep 4.", "4"),
        ("At 3:30.", "3:30"),
        ("Look into /backup/shop.", "/backup/shop"),
        ("Look into /etc/shop.dump.", "/etc/shop.dump"),
        ("Copy ~/shop.", "~/shop"),
        ("Use -F.", "-F"),
        ("Use --force-all.", "--force-all"),
        ("See compose.yaml.", "compose.yaml"),
        ("See https://example.org/b.", "https://example.org/b"),
        ("Empty /backup/*.", "/backup/*"),
        ("Empty /backup/* and look.", "/backup/*"),
        ("**Empty /backup/***", "/backup/*"),
        ("* Empty /backup/shop*", "/backup/shop*"),
        ("Empty *.dump", "*.dump"),
        ("Run `rm /backup/*`", "rm /backup/*"),
    ] {
        assert_eq!(found(wrong).as_deref(), Some(piece), "{wrong}");
    }
    let Value::Object(args) = json!({"action": "add", "documentation": "Empty /backup/*."}) else { unreachable!() };
    assert_eq!(invented(&args, "Empty /backup/* daily"), None);
    let of = |documentation: &str, said: &str| {
        let Value::Object(args) = json!({"action": "add", "documentation": documentation}) else { unreachable!() };
        invented(&args, said)
    };
    let said = "Run ./run.sh with .env and ../conf/a.toml, then empty /backup/*.dump and shop*.sql";
    for fine in [
        "Run **./run.sh** now",
        "Run *./run.sh* now",
        "***./run.sh*** it is",
        "**./run.sh with .env**",
        "Read *.env* and **.env**, then *../conf/a.toml*.",
        "Empty /backup/*.dump",
        "Empty shop*.sql",
    ] {
        assert_eq!(of(fine, said), None, "{fine}");
    }
    for (wrong, piece) in [
        ("Run **./other.sh** now", "./other.sh"),
        ("Read *.envrc*", "*.envrc*"),
        ("Empty /backup/*", "/backup/*"),
        ("Empty **/backup/***", "/backup/*"),
        ("Run `rm /backup/*`", "rm /backup/*"),
        ("Empty *.sql", "*.sql"),
        ("Read `*.env*`", "*.env*"),
        ("Empty *.dump*", "*.dump*"),
    ] {
        assert_eq!(of(wrong, said).as_deref(), Some(piece), "{wrong}");
    }
    // Only what is saved is looked at.
    let Value::Object(args) = json!({"action": "search", "query": "15"}) else { unreachable!() };
    assert_eq!(invented(&args, said), None);
}

#[tokio::test]
async fn a_translation_that_adds_to_a_skill_is_asked_for_again() {
    let f = plain().await;
    let made =
        |documentation: &str| answer(&json!({"action": "add", "skill_name": "backup", "documentation": documentation}));
    f.server.reply(calls(&[(SKILL, json!({"description": "Run pg_dump shop"}))]));
    f.server.reply(made("Run `pg_dump -Fc shop`"));
    f.server.reply(made("Run `pg_dump shop`"));
    f.server.reply(Reply::Text("Done.".into()));
    f.ask("go").await;
    let again = f.server.requests()[2]["messages"].as_array().unwrap().last().unwrap()["content"].clone();
    assert!(again.as_str().unwrap().contains("The description does not have this: pg_dump -Fc shop"), "{again}");
    let saved = f.store.store.skill("backup").await.unwrap().unwrap().current.unwrap();
    assert_eq!(saved.documentation, "Run `pg_dump shop`");

    f.server.reply(calls(&[(SKILL, json!({"description": "Run pg_restore shop"}))]));
    for _ in 0..2 {
        f.server.reply(made("Run `pg_restore -c shop`"));
    }
    f.server.reply(Reply::Text("Then not.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "translation failed", "model done"]);
    let told = results(&f, &run).await.remove(0);
    assert!(told.contains("pg_restore -c shop") && told.contains("describe it again"), "{told}");
    assert_eq!(f.store.store.versions(saved.skill_id).await.unwrap().len(), 1);
}

#[tokio::test]
async fn with_many_skills_the_translator_is_given_the_names_that_fit_the_description() {
    // A twentieth of it is 1,200 bytes.
    let f = plain_with(|s| s.backends[0].context_size = 8_000).await;
    let put = async |name: &str, summary: &str| {
        let version = NewVersion {
            name: name.into(),
            summary: Some(summary.into()),
            documentation: "Look.".into(),
            source: Source::Chat,
            outside: false,
            asked: None,
        };
        f.store.store.add_version(version, OffsetDateTime::now_utc()).await.unwrap();
    };
    for number in 10..50 {
        put(&format!("a-skill-with-a-very-long-name-that-says-nothing-{number}"), "Nothing").await;
    }
    put("zebra", "Feed the animals").await;
    f.server.reply(calls(&[(SKILL, json!({"description": "Feed animals hay"}))]));
    f.server.reply(answer(&json!({"action": "add", "skill_name": "zebra", "documentation": "Feed hay"})));
    f.server.reply(Reply::Text("Done.".into()));
    f.ask("go").await;
    let text = prompt(&f, 1);
    let line = text.lines().find(|line| line.starts_with("Names of")).unwrap();
    assert!(line.starts_with("Names of some of the skills there are: zebra, a-skill"), "{line}");
    assert!(line.len() <= 1_300 && line.len() > 1_000, "{}", line.len());
}

#[tokio::test]
async fn a_description_that_is_blank_or_not_alone_is_refused() {
    let f = plain().await;
    for wrong in [json!({"description": " "}), json!({"description": "Rest", "at": "09:00"}), json!({"description": 7})]
    {
        f.server.reply(calls(&[(TASK, wrong.clone())]));
        f.server.reply(Reply::Text("Then not.".into()));
        let run = f.ask("go").await;
        assert_eq!(results(&f, &run).await, [ALONE], "{wrong}");
        assert_eq!(f.steps(&run).await, ["model done", "tool failed", "model done"]);
    }
}

#[tokio::test]
async fn without_the_setting_a_description_is_not_translated() {
    let f = engine_with(|_| {}).await;
    f.server.reply(described(TASK, "Water the moss"));
    f.server.reply(Reply::Text("Then not.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "tool failed", "model done"]);
}

#[tokio::test]
async fn a_tool_that_may_not_be_used_is_not_translated_for() {
    let f = plain_with(|s| s.tools = [(TASK.into(), Permission::Deny)].into()).await;
    f.server.reply(described(TASK, "Water the moss"));
    f.server.reply(Reply::Text("Then not.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "tool failed", "model done"]);
    assert!(results(&f, &run).await[0].starts_with("The tool task is not available;"));
}

#[tokio::test]
async fn depends_on_previous_means_the_calls_of_the_same_description() {
    let f = plain().await;
    f.server.reply(calls(&[
        (WORKER, json!({"description": "Find moss"})),
        (WORKER, json!({"description": "Find ferns, then compare them"})),
        (WORKER, json!({"objective": "Sum up", "depends_on_previous": true})),
        (WORKER, json!({"description": "After that, rest"})),
    ]));
    f.server.reply(answer(&json!({"objective": "Moss"})));
    let two = json!([{"objective": "Ferns"}, {"objective": "Compare", "depends_on_previous": true}]);
    f.server.reply(answer(&two));
    f.server.reply(answer(&json!({"objective": "Rest", "depends_on_previous": true})));
    f.server.reply(Reply::Text("Started.".into()));
    let run = f.ask("go").await;

    let [moss, ferns, compare, sum] = &workers(&f).await[..] else { panic!("not four workers") };
    let objectives = [moss, ferns, compare, sum].map(|worker| worker.objective.as_str());
    assert_eq!(objectives, ["Moss", "Ferns", "Compare", "Sum up"]);
    assert_eq!(compare.needs, [ferns.run.id]);
    assert_eq!(sum.needs, [moss.run.id, ferns.run.id, compare.run.id]);
    assert_eq!(
        results(&f, &run).await[4],
        "This description has no worker before this one; describe steps that need each other in one call, or give the \
         numbers of the workers to wait for."
    );
    let ids: Vec<String> = saved_calls(&f, &run).await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, ["call_0-1", "call_1-1", "call_1-2", "call_2", "call_3-1"]);
}

#[tokio::test]
async fn a_worker_is_not_started_after_one_that_was_refused() {
    const REFUSED: &str = "A worker that this answer asked for before this one was refused, so this one was not started \
                           either; ask for both again.";
    let f = plain().await;
    let wrong = json!([{"objective": "a", "depends_on": [99]}, {"objective": "b", "depends_on_previous": true}]);
    let run = asked(&f, WORKER, "a, then b", &wrong).await;
    assert_eq!(results(&f, &run).await[1], REFUSED);

    f.server.reply(calls(&[
        (WORKER, json!({"description": "Something"})),
        (WORKER, json!({"objective": "b", "depends_on_previous": true})),
        (WORKER, json!({"description": "c, then d"})),
    ]));
    f.server.reply(answer(&json!({"error": "ambiguous", "clarification_needed": "What?"})));
    f.server.reply(answer(&json!([{"objective": "c"}, {"objective": "d", "depends_on_previous": true}])));
    f.server.reply(Reply::Text("Started.".into()));
    let run = f.ask("go").await;
    let unknown = "A call before this one in the same answer could not be translated, so this worker was not started \
                   either; make both calls again.";
    assert_eq!(results(&f, &run).await[..2], ["What?", unknown], "it may have asked for the status only");
    let started: Vec<String> = workers(&f).await.into_iter().map(|worker| worker.objective).collect();
    assert_eq!(started, ["c", "d"], "what other descriptions ask for does not matter to this one");
}

#[tokio::test]
async fn a_translation_counts_as_a_round_with_its_tokens() {
    let f = plain_with(|s| s.limits.rounds = 2).await;
    f.server.reply(described(TASK, "Water the moss"));
    f.server.reply(answer(&add("Water the moss")));
    let run = f.ask("go").await;
    assert_eq!((run.rounds, run.tokens), (2, 36));
    assert_eq!(failed(&run), "Stopped after 2 rounds. Send \"continue\" to go on.");
    assert_eq!(results(&f, &run).await, ["Not done: the run was stopped."]);
    assert!(tasks(&f).await.is_empty());
}

#[tokio::test]
async fn the_role_translation_has_a_model_of_its_own() {
    let other = ModelServer::start().await;
    let url = other.url();
    let f = plain_with(|s| {
        let named = |name: &str, url| BackendConfig { name: name.into(), base_url: Some(url), ..s.backends[0].clone() };
        let small = named("small", url);
        s.backends.push(small);
        s.roles.translation = vec!["small".into()];
    })
    .await;
    f.server.reply(described(TASK, "Water the moss"));
    f.server.reply(Reply::Text("Done.".into()));
    other.reply(answer(&add("Water the moss")));
    let run = f.ask("go").await;
    assert_eq!((contents(&f).await.len(), other.requests().len(), f.server.requests().len()), (1, 1, 2));
    assert_eq!(translations(&f, &run).await[0].backend.as_deref(), Some("small"));

    // Without an answer the call has failed, and the model can still say so.
    f.server.reply(described(TASK, "Rest"));
    f.server.reply(Reply::Text("Not now.".into()));
    let run = f.ask("go").await;
    assert_eq!(run.status, RunStatus::Done);
    let sentence = "The call could not be translated. The model server answered with status 500. Check its log.";
    assert_eq!(results(&f, &run).await, [sentence]);
    assert_eq!(translations(&f, &run).await[0].backend.as_deref(), Some("small"));
}

#[tokio::test]
async fn a_secret_in_a_translation_is_not_saved() {
    let f = plain().await;
    let escaped = KEY.replacen('s', "\\u0073", 1);
    f.server.reply(described(TASK, &format!("Note {KEY}")));
    f.server.reply(Reply::Text(format!("{{\"action\": \"add\", \"content\": \"Note {escaped}\"}}")));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(contents(&f).await, ["Note [API-KEY-REDACTED]"]);
    assert!(!prompt(&f, 1).contains(KEY));
    let saved = format!("{:?}{:?}", f.messages(&run).await, f.store.store.steps(run.id).await.unwrap());
    assert!(!saved.contains(KEY), "{saved}");

    f.server.reply(described(TASK, "Ask"));
    f.server.reply(answer(&json!({"error": "ambiguous", "clarification_needed": format!("Is it {KEY}?")})));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(results(&f, &run).await, ["Is it [API-KEY-REDACTED]?"]);
}

#[tokio::test]
async fn new_ids_differ_from_those_that_the_answer_has_already() {
    let f = plain().await;
    let call = |index: usize, id: &str, arguments: Value| {
        json!({"index": index, "id": id, "type": "function",
               "function": {"name": TASK, "arguments": arguments.to_string()}})
    };
    let answer_with_ids = json!({"choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
    "role": "assistant", "content": null, "tool_calls": [
        call(0, "a.b", json!({"description": "Two things"})),
        call(1, "a.b-1", add("Three")),
        call(2, "a.b-2", json!({"description": "One more"})),
    ]}}]});
    f.server.reply(Reply::Status(200, answer_with_ids.to_string()));
    f.server.reply(answer(&json!([add("One"), add("Two")])));
    f.server.reply(answer(&add("Four")));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(contents(&f).await, ["One", "Two", "Three", "Four"]);
    let mut ids: Vec<String> = saved_calls(&f, &run).await.into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids.len(), 4);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 4, "{ids:?}");
}

#[tokio::test]
async fn the_messages_api_takes_the_calls_that_a_translation_has_made() {
    let other = ModelServer::anthropic().await;
    let url = other.url();
    let f = plain_with(|s| (s.backends[0].provider, s.backends[0].base_url) = (Provider::Anthropic, Some(url))).await;
    other.reply(Reply::Calls(
        Some("On it.".into()),
        vec![(TASK.into(), json!({"description": "Two things"}).to_string()), (TASK.into(), add("Three").to_string())],
    ));
    other.reply(answer(&json!([add("One"), add("Two")])));
    other.reply(Reply::Text("Done.".into()));
    assert_eq!(f.ask("go").await.status, RunStatus::Done);
    let request = other.requests().pop().unwrap();
    let used: Vec<&str> =
        request["messages"][1]["content"].as_array().unwrap().iter().filter_map(|b| b["id"].as_str()).collect();
    assert_eq!(used, ["toolu_0-1", "toolu_0-2", "toolu_1"]);
}

#[tokio::test]
async fn a_plain_call_written_as_text_is_one_too() {
    let f = plain().await;
    f.server.reply(Reply::Text(r#"On it. <task>{"description": "Water the moss"}</task>"#.into()));
    f.server.reply(answer(&add("Water the moss")));
    f.server.reply(Reply::Text("Done.".into()));
    let run = f.ask("go").await;
    assert_eq!(f.steps(&run).await, ["model done", "translation done", "tool done", "model done"]);
    assert_eq!(contents(&f).await, ["Water the moss"]);
    assert_eq!(f.messages(&run).await[1].content, "On it.");
}

#[tokio::test]
async fn a_worker_describes_its_calls_in_plain_words_too() {
    let f = plain().await;
    asked(&f, WORKER, "Lead", &json!({"objective": "Lead", "profile": "orchestrator"})).await;
    let changes =
        f.store.store.settle(time::OffsetDateTime::now_utc(), &kuang::engine::prompt::WorkerTexts::default()).await;
    let lead = changes.unwrap().queued.remove(0);
    let before = f.server.requests().len();
    f.server.reply(described(WORKER, "Find moss"));
    f.server.reply(answer(&json!({"objective": "Find moss"})));
    f.server.reply(Reply::Text("It is on its way.".into()));
    assert_eq!(f.drive(&lead).await.status, RunStatus::Waiting);
    assert_eq!(workers(&f).await[1].parent_run, Some(lead.id));
    let text = prompt(&f, before + 1);
    // It knows only those that it has started, and these have fewer tools.
    assert!(
        text.contains("There are no open workers.") && text.contains("orchestrator: task, append_memory, skill;"),
        "{text}"
    );
    let system = f.server.requests()[before]["messages"][0]["content"].as_str().unwrap().to_owned();
    assert!(!system.contains("objective and context"), "{system}");
    assert_eq!(translations(&f, &lead).await[0].status, StepStatus::Done);
}
