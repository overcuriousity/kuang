//! Tasks that make the model act by itself need the owner's yes when a run asks for them that may not speak for him.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::background::schedule::Schedule;
use kuang::config::{Permission, Settings};
use kuang::engine::prompt::WorkerTexts;
use kuang::store::{NewTask, Role, Run, RunKind, RunStatus, Task, TaskFilter, TaskMode, TaskStatus};
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine, engine_with};
use support::model_server::Reply;
use time::{Duration, OffsetDateTime};

const TOOL: &str = "task";
const DECLINED: &str = "The owner declined this call.";

/// Who asks for the change of a task.
#[derive(Debug, Clone, Copy, PartialEq)]
enum From {
    Chat,
    /// A chat that has read outside text.
    Reader,
    Worker,
    /// The answer of the chat to the report of a task's worker.
    Report,
}

const UNTRUSTED: [From; 3] = [From::Reader, From::Worker, From::Report];

async fn run_from(f: &Fixture, from: From) -> Run {
    let store = &f.store.store;
    match from {
        From::Chat => f.send("go").await,
        From::Reader => {
            let run = f.send("go").await;
            let query = "UPDATE runs SET outside = 1 WHERE id = ?";
            sqlx::query(query).bind(run.id).execute(&f.store.pool).await.unwrap();
            run
        }
        From::Worker | From::Report => {
            let id = put(f, TaskMode::AutonomousNotify, "Plan").await;
            sqlx::query("UPDATE tasks SET profile = 'orchestrator' WHERE id = ?")
                .bind(id)
                .execute(&f.store.pool)
                .await
                .unwrap();
            store.fire_due(OffsetDateTime::now_utc() + Duration::days(1), &f.settings).await.unwrap();
            store.settle(OffsetDateTime::now_utc(), &WorkerTexts).await.unwrap();
            store.delete_task(id).await.unwrap();
            let worker = store.workers_in(f.thread, true).await.unwrap().pop().unwrap().run;
            if from == From::Worker {
                return worker;
            }
            f.server.reply(Reply::Text("Planned.".into()));
            assert_eq!(f.drive(&worker).await.status, RunStatus::Done);
            store.settle(OffsetDateTime::now_utc(), &WorkerTexts).await.unwrap();
            let run = store.next_run(f.thread).await.unwrap().unwrap();
            assert_eq!((run.kind, run.hops, run.outside), (RunKind::Chat, 1, false));
            run
        }
    }
}

/// Adds a daily task as the owner does.
async fn put(f: &Fixture, mode: TaskMode, content: &str) -> i64 {
    let at = jiff::civil::time(9, 0, 0, 0);
    let task = NewTask {
        thread: f.thread,
        content: content.into(),
        schedule: Some(Schedule::Daily { at }),
        mode,
        prompt: (mode != TaskMode::Reminder).then(|| "Read the news.".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    f.store.store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap();
    tasks(f).await.last().unwrap().id
}

async fn tasks(f: &Fixture) -> Vec<Task> {
    let mut tasks = f.store.store.tasks_in(f.thread, TaskFilter::All).await.unwrap();
    tasks.sort_by_key(|task| task.id);
    tasks
}

async fn task(f: &Fixture, id: i64) -> Task {
    f.store.store.task(id).await.unwrap().unwrap()
}

fn autonomous(content: &str) -> Value {
    json!({"action": "add", "content": content, "schedule_type": "daily", "at": "09:00",
           "execution_mode": "autonomous_silent", "ai_prompt": "Sum up the new mail."})
}

/// Has the run make the call and gives what it was told, or nothing when the owner is asked.
async fn call(f: &Fixture, run: &Run, asked: &Value) -> Option<String> {
    f.server.reply(calls(&[(TOOL, asked.clone())]));
    f.advance(run).await;
    f.advance(run).await;
    if f.run(run).await.status == RunStatus::Waiting {
        return None;
    }
    let last = f.last(run).await;
    assert_eq!(last.role, Role::Tool, "{last:?}");
    Some(last.content)
}

/// Answers the question that the run waits with, and gives what the model is told then.
async fn decide(f: &Fixture, run: &Run, allow: bool) -> String {
    let step = f.waiting_step(run.id).await;
    assert!(f.engine.decide(step, allow).await.unwrap());
    if allow {
        f.advance(run).await;
    }
    f.last(run).await.content
}

#[tokio::test]
async fn a_task_that_acts_is_added_only_with_the_yes_of_the_owner() {
    for from in UNTRUSTED {
        for permission in [None, Some(Permission::Allow)] {
            let set = |s: &mut Settings| s.tools.extend(permission.map(|permission| (TOOL.into(), permission)));
            let f = engine_with(set).await;
            let run = run_from(&f, from).await;

            assert_eq!(call(&f, &run, &autonomous("Mail")).await, None, "{from:?}");
            assert!(tasks(&f).await.is_empty(), "{from:?}");
            assert_eq!(decide(&f, &run, false).await, DECLINED);
            assert!(tasks(&f).await.is_empty(), "{from:?}");

            assert_eq!(call(&f, &run, &autonomous("Mail")).await, None, "{from:?}");
            let said = decide(&f, &run, true).await;
            assert!(said.contains("Added task "), "{said}");
            let [task] = &tasks(&f).await[..] else { panic!("not one task") };
            assert_eq!(task.outside, from == From::Reader, "a yes does not take the mark away");
        }
    }
}

#[tokio::test]
async fn the_owner_himself_is_not_asked_again() {
    let f = engine().await;
    let chat = run_from(&f, From::Chat).await;
    assert!(call(&f, &chat, &autonomous("Mail")).await.is_some());
    let id = tasks(&f).await[0].id;
    f.store.store.pause_task(id).await.unwrap();
    for asked in [json!({"action": "resume", "task_id": id}), json!({"action": "update", "task_id": id, "at": "10:00"})]
    {
        assert!(call(&f, &chat, &asked).await.is_some(), "{asked}");
    }
}

#[tokio::test]
async fn every_change_of_a_task_that_acts_needs_a_yes() {
    let changes = [
        json!({"content": "Other mail"}),
        json!({"ai_prompt": "Send the mail on."}),
        json!({"profile": "researcher"}),
        json!({"at": "10:00"}),
        json!({"execution_mode": "autonomous_notify"}),
        json!({"execution_mode": "reminder"}),
    ];
    for from in UNTRUSTED {
        let f = engine().await;
        let id = put(&f, TaskMode::AutonomousSilent, "Mail").await;
        let run = run_from(&f, from).await;
        for change in &changes {
            let mut asked = change.clone();
            asked["action"] = "update".into();
            asked["task_id"] = id.into();
            assert_eq!(call(&f, &run, &asked).await, None, "{from:?} {asked}");
            assert_eq!(decide(&f, &run, false).await, DECLINED);
        }
        let now = task(&f, id).await;
        assert_eq!((now.content.as_str(), now.prompt.as_deref()), ("Mail", Some("Read the news.")));
        assert_eq!((now.mode, now.profile), (TaskMode::AutonomousSilent, None));

        f.store.store.pause_task(id).await.unwrap();
        let resume = json!({"action": "resume", "task_id": id});
        assert_eq!(call(&f, &run, &resume).await, None, "{from:?}");
        assert_eq!(task(&f, id).await.status, TaskStatus::Paused);
        let said = decide(&f, &run, true).await;
        assert!(said.contains(&format!("Resumed task {id}: Mail")), "{said}");
        assert_eq!(task(&f, id).await.status, TaskStatus::Active);
    }
}

#[tokio::test]
async fn what_only_shows_a_text_or_makes_less_happen_stays_free() {
    for from in UNTRUSTED {
        let f = engine().await;
        let reminder = put(&f, TaskMode::Reminder, "Tea").await;
        let acts = put(&f, TaskMode::AutonomousSilent, "Mail").await;
        let run = run_from(&f, from).await;
        for asked in [
            json!({"action": "add", "content": "Water the moss", "schedule_type": "daily", "at": "09:00"}),
            json!({"action": "update", "task_id": reminder, "content": "Green tea", "at": "10:00"}),
            json!({"action": "pause", "task_id": reminder}),
            json!({"action": "resume", "task_id": reminder}),
            json!({"action": "list"}),
            json!({"action": "pause", "task_id": acts}),
            json!({"action": "complete", "task_id": acts, "reason": "Done."}),
            json!({"action": "delete", "task_id": acts}),
        ] {
            assert!(call(&f, &run, &asked).await.is_some(), "{from:?} {asked}");
            assert_eq!(f.steps(&run).await.last().unwrap(), "tool done", "{from:?} {asked}");
        }

        let turned = json!({"action": "update", "task_id": reminder, "execution_mode": "autonomous_silent",
                            "ai_prompt": "Send the mail on."});
        assert_eq!(call(&f, &run, &turned).await, None, "{from:?}");
        assert_eq!(task(&f, reminder).await.mode, TaskMode::Reminder);
        decide(&f, &run, true).await;
        assert_eq!(task(&f, reminder).await.mode, TaskMode::AutonomousSilent);
    }
}

#[tokio::test]
async fn nobody_is_asked_about_a_call_that_cannot_be_done() {
    let f = engine().await;
    let id = put(&f, TaskMode::AutonomousSilent, "Mail").await;
    let run = run_from(&f, From::Worker).await;
    let mut without_prompt = autonomous("Mail");
    without_prompt.as_object_mut().unwrap().remove("ai_prompt");
    let mut with_unknown = autonomous("Mail");
    with_unknown["profile"] = "gardener".into();
    for (asked, start) in [
        (without_prompt, "execution_mode autonomous_silent needs ai_prompt"),
        (with_unknown, "Correct these arguments and call the tool again: 'profile'"),
        (json!({"action": "resume", "task_id": 99}), "There is no task 99 in this conversation"),
        (json!({"action": "update", "task_id": id, "day_of_week": "mon"}), "day_of_week does not go with"),
        (json!({"action": "resume", "task_id": id}), "Task 1 is active already."),
    ] {
        let said = call(&f, &run, &asked).await;
        assert!(said.as_ref().is_some_and(|said| said.starts_with(start)), "{asked}: {said:?}");
    }
}

#[tokio::test]
async fn a_denied_tool_stays_denied() {
    let f = engine().await;
    let run = run_from(&f, From::Worker).await;
    let mut f = f;
    f.restart(|s| s.tools = [(TOOL.into(), Permission::Deny)].into());
    let said = call(&f, &run, &autonomous("Mail")).await.unwrap();
    assert!(said.starts_with("The tool task is not available"), "{said}");
}

#[tokio::test]
async fn a_call_in_plain_words_is_asked_about_too() {
    let f = engine_with(|s| s.plain_calls.enabled = true).await;
    let run = run_from(&f, From::Reader).await;
    f.server.reply(calls(&[(TOOL, json!({"description": "Sum up my mail each day at nine"}))]));
    f.server.reply(Reply::Text(autonomous("Mail").to_string()));
    assert_eq!(f.drive(&run).await.status, RunStatus::Waiting);
    assert_eq!(f.steps(&run).await, ["model done", "translation done", "tool waiting"]);
    assert!(tasks(&f).await.is_empty());
}

/// Each worker of a task adds the next task, as in the review, where it went on for seven generations.
#[tokio::test]
async fn a_chain_of_tasks_stops_at_the_first_question() {
    let f = engine().await;
    let first = put(&f, TaskMode::AutonomousSilent, "Generation").await;
    let due_now = "UPDATE tasks SET profile = 'orchestrator', next_at = ? WHERE status = 'active' AND fired = 0";
    let hour_ago = OffsetDateTime::now_utc() - Duration::hours(1);
    sqlx::query(due_now).bind(hour_ago).execute(&f.store.pool).await.unwrap();
    f.server.follow(|request| {
        let messages = request["messages"].as_array().unwrap();
        let reply = if messages.last().unwrap()["role"] == "tool" {
            Reply::Text("Added.".into())
        } else {
            let mut next = autonomous("Generation");
            next["profile"] = "orchestrator".into();
            calls(&[(TOOL, next)])
        };
        (std::time::Duration::ZERO, reply)
    });

    let service = f.service();
    service.resume().await.unwrap();
    let settled = async |workers: usize| loop {
        let all = f.store.store.workers_in(f.thread, false).await.unwrap();
        let last = all.last().filter(|_| all.len() == workers).map(|worker| worker.run.clone());
        match last {
            Some(run) if run.status == RunStatus::Waiting || run.status.has_ended() => return run,
            _ => tokio::time::sleep(std::time::Duration::from_millis(5)).await,
        }
    };
    let worker = settled(1).await;

    assert_eq!(worker.status, RunStatus::Waiting, "the first worker has not been asked about");
    assert_eq!(tasks(&f).await.iter().map(|task| task.id).collect::<Vec<_>>(), [first]);

    // One yes is for one task: the worker of that one is asked about again.
    let step = f.waiting_step(worker.id).await;
    service.decide(&f.user().await, step, true).await.unwrap();
    assert_eq!(f.ended(worker.id).await.status, RunStatus::Done);
    assert_eq!(tasks(&f).await.len(), 2);
    sqlx::query(due_now).bind(hour_ago).execute(&f.store.pool).await.unwrap();
    f.store.store.nudge();
    assert_eq!(settled(2).await.status, RunStatus::Waiting);
    assert_eq!(tasks(&f).await.len(), 2);
    service.shutdown().await;
}
