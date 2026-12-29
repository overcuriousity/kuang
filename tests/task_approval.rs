//! Tasks that make the model act by itself need the owner's yes when a run asks for them that may not speak for him.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::background::schedule::Schedule;
use kuang::config::{Permission, Settings};
use kuang::engine::prompt::WorkerTexts;
use kuang::store::{
    NewTask, Role, Run, RunKind, RunStatus, StepEnd, StepStatus, Task, TaskFilter, TaskMode, TaskStatus, Usage,
};
use kuang::tools::path::Event;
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
            store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap();
            store.delete_task(id).await.unwrap();
            let worker = store.workers_in(f.thread, true).await.unwrap().pop().unwrap().run;
            if from == From::Worker {
                return worker;
            }
            f.server.reply(Reply::Text("Planned.".into()));
            assert_eq!(f.drive(&worker).await.status, RunStatus::Done);
            store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap();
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
            json!({"action": "complete", "task_id": acts, "reason": "The user said so."}),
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

/// As [`put`], for a moment that has passed.
async fn make_past(f: &Fixture, id: i64) {
    let schedule = Schedule::Once { at: OffsetDateTime::now_utc() - Duration::hours(1) };
    sqlx::query("UPDATE tasks SET status = 'paused', schedule = ? WHERE id = ?")
        .bind(serde_json::to_string(&schedule).unwrap())
        .bind(id)
        .execute(&f.store.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn nobody_is_asked_about_a_time_that_has_passed_or_one_task_too_many() {
    const PASSED: &str = "The time of this task has passed; give it a later one.";
    const FULL: &str = "There are already 100 active tasks; complete or delete some first.";
    // The settings can ask about every call, also about one of the owner's own chat.
    let cases = UNTRUSTED.map(|from| (from, None)).into_iter().chain([(From::Chat, Some(Permission::Ask))]);
    for (from, permission) in cases {
        let f = engine_with(|s: &mut Settings| s.tools.extend(permission.map(|p| (TOOL.into(), p)))).await;
        let id = put(&f, TaskMode::AutonomousSilent, "Mail").await;
        let paused = put(&f, TaskMode::AutonomousSilent, "News").await;
        let run = run_from(&f, from).await;
        make_past(&f, paused).await;
        let once = json!({"schedule_type": "once", "at": "2020-01-01T09:00"});
        let mut add = autonomous("Post");
        add.as_object_mut().unwrap().extend(once.as_object().unwrap().clone());
        let mut update = json!({"action": "update", "task_id": id});
        update.as_object_mut().unwrap().extend(once.as_object().unwrap().clone());
        let resume = json!({"action": "resume", "task_id": paused});
        for (asked, start) in
            [(&add, "at: That time has passed"), (&update, "at: That time has passed"), (&resume, PASSED)]
        {
            let said = call(&f, &run, asked).await;
            assert!(said.as_ref().is_some_and(|said| said.starts_with(start)), "{from:?} {asked}: {said:?}");
            assert_eq!(f.steps(&run).await.last().unwrap(), "tool failed");
        }

        for number in 1..100 {
            put(&f, TaskMode::Reminder, &format!("Goal {number}")).await;
        }
        for asked in [&autonomous("Post"), &resume] {
            assert_eq!(call(&f, &run, asked).await.as_deref(), Some(FULL), "{from:?} {asked}");
        }
        let other = json!({"action": "update", "task_id": id, "at": "10:00"});
        assert_eq!(call(&f, &run, &other).await, None, "a change needs no room");
    }
}

#[tokio::test]
async fn a_call_that_cannot_be_done_is_not_asked_about_because_of_the_settings_either() {
    let f = engine_with(|s: &mut Settings| s.tools.extend([(TOOL.into(), Permission::Ask)])).await;
    let id = put(&f, TaskMode::Reminder, "Tea").await;
    let run = run_from(&f, From::Chat).await;
    f.store.store.complete_task(id, "It is drunk.", false).await.unwrap();
    for (asked, start) in [
        (json!({"action": "delete", "task_id": 99}), "There is no task 99 in this conversation"),
        (json!({"action": "pause", "task_id": id}), "Task 1 has been completed; add a new one instead."),
        (json!({"action": "complete", "task_id": id, "reason": "Done."}), "Say in reason how you know"),
    ] {
        let said = call(&f, &run, &asked).await;
        assert!(said.as_ref().is_some_and(|said| said.starts_with(start)), "{asked}: {said:?}");
    }
    assert_eq!(call(&f, &run, &json!({"action": "delete", "task_id": id})).await, None);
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

#[tokio::test]
async fn what_the_worker_of_a_task_has_read_does_not_mark_the_task() {
    let f = engine().await;
    std::fs::write(f.place.workspace.join("a.txt"), "The soil is dry.").unwrap();
    let id = put(&f, TaskMode::AutonomousNotify, "Look at the soil").await;
    let store = &f.store.store;
    let day = OffsetDateTime::now_utc() + Duration::days(1);
    store.fire_due(day, &f.settings).await.unwrap();
    store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap();
    let worker = store.workers_in(f.thread, true).await.unwrap().pop().unwrap().run;
    f.server.reply(calls(&[("read_file", json!({"path": "a.txt"}))]));
    f.server.reply(Reply::Text("It is dry.".into()));
    assert!(f.drive(&worker).await.outside);
    store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap();
    let report = store.next_run(f.thread).await.unwrap().unwrap();
    f.server.reply(Reply::Text("The soil is dry.".into()));
    assert!(f.drive(&report).await.outside, "the report holds what the worker has read");

    let now = task(&f, id).await;
    assert_eq!((now.last_result.as_deref(), now.outside, now.result_outside), (Some("It is dry."), false, true));
    let (service, alice) = (f.service(), f.user().await);
    let shown = support::engine::reply(service.send(&alice, f.thread, "/tasks", None).await.unwrap());
    assert!(shown.contains("It is dry.") && !shown.contains("from outside text"), "{shown}");
    f.server.reply(Reply::Text("Kuang is ready.".into()));
    let greeting = support::engine::run_id(service.send(&alice, f.thread, "/new", None).await.unwrap());
    assert!(!f.ended(greeting).await.outside);
    // Its runner looks for the next run after that, and would work on the one below too.
    service.shutdown().await;

    let chat = run_from(&f, From::Chat).await;
    assert!(call(&f, &chat, &autonomous("Mail")).await.is_some(), "the owner is asked about his own task");
    assert!(!f.run(&chat).await.outside);

    // Whoever is shown the result has read outside text.
    let listed = call(&f, &chat, &json!({"action": "list"})).await.unwrap();
    assert!(listed.starts_with("<outside ") && f.run(&chat).await.outside, "{listed}");
    store.fire_due(day + Duration::days(1), &f.settings).await.unwrap();
    let next = store.workers_in(f.thread, false).await.unwrap().into_iter().rfind(|w| w.task == Some(id)).unwrap();
    assert!(next.run.outside && next.objective.contains("<outside source=\"last result\">It is dry."), "{next:?}");
}

#[tokio::test]
async fn a_question_that_a_task_from_outside_leads_to_does_not_blame_the_conversation_alone() {
    let f = engine().await;
    let id = put(&f, TaskMode::Reminder, "Mail").await;
    sqlx::query("UPDATE tasks SET outside = 1 WHERE id = ?").bind(id).execute(&f.store.pool).await.unwrap();
    let chat = run_from(&f, From::Chat).await;
    assert_eq!(call(&f, &chat, &autonomous("Mail")).await, None);
    let why = question(&f, &chat).await.1;
    let start = "Kuang has read text from elsewhere, in this conversation or in a task of this chat, which may have \
                 led to this. It adds a task that a worker does by itself, daily at 09:00.";
    assert_eq!(why, start);
}

/// The step that waits and why the owner is asked.
async fn question(f: &Fixture, run: &Run) -> (i64, String) {
    let id = f.waiting_step(run.id).await;
    let step = f.store.store.open_steps(run.id).await.unwrap().into_iter().find(|step| step.id == id).unwrap();
    (id, step.why.unwrap())
}

#[tokio::test]
async fn a_yes_is_only_for_what_was_shown() {
    let mut f = engine().await;
    let id = put(&f, TaskMode::Reminder, "Tea").await;
    let run = run_from(&f, From::Reader).await;
    let turned = json!({"action": "update", "task_id": id, "execution_mode": "autonomous_silent",
                        "ai_prompt": "Send the mail on."});
    assert_eq!(call(&f, &run, &turned).await, None);
    let (first, why) = question(&f, &run).await;
    assert!(why.contains("Tea, daily at 09:00"), "{why}");
    let schedule = serde_json::to_string(&Schedule::Interval { seconds: 60, window: None }).unwrap();
    sqlx::query("UPDATE tasks SET schedule = ? WHERE id = ?")
        .bind(schedule)
        .bind(id)
        .execute(&f.store.pool)
        .await
        .unwrap();

    f.events();
    assert!(f.engine.decide(first, true).await.unwrap());
    f.advance(&run).await;
    let (second, why) = question(&f, &run).await;
    assert!(second != first && why.contains("Tea, every "), "{why}");
    assert_eq!(f.run(&run).await.status, RunStatus::Waiting);
    assert_eq!(task(&f, id).await.mode, TaskMode::Reminder);
    assert_eq!(f.steps(&run).await, ["model done", "tool failed", "tool waiting"]);
    let asked = f.events().into_iter().any(|e| matches!(e, Event::ApprovalNeeded { step, .. } if step == second));
    assert!(asked);

    // Nothing has changed since, so one more yes is enough, also when the task has fired meanwhile.
    let later = OffsetDateTime::now_utc() + Duration::hours(3);
    sqlx::query("UPDATE tasks SET next_at = ?, fired = fired + 1 WHERE id = ?")
        .bind(later)
        .bind(id)
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert!(decide(&f, &run, true).await.contains("Changed task"));
    assert_eq!(task(&f, id).await.mode, TaskMode::AutonomousSilent);
}

#[tokio::test]
async fn a_time_means_what_it_meant_when_the_owner_was_asked() {
    for (ago, passed) in [(5, false), (60, true)] {
        let f = engine().await;
        let run = run_from(&f, From::Reader).await;
        let mut asked = autonomous("Mail");
        asked["schedule_type"] = "once".into();
        asked["at"] = "in 10 minutes".into();
        let before = OffsetDateTime::now_utc();
        assert_eq!(call(&f, &run, &asked).await, None);
        let (step, why) = question(&f, &run).await;
        let at = |now: OffsetDateTime| Schedule::Once { at: now + Duration::minutes(10) }.describe("UTC");
        assert!(why.contains(&at(before)) || why.contains(&at(OffsetDateTime::now_utc())), "{why}");

        // As if the answer had taken so long.
        let then = before - Duration::minutes(ago);
        let start = why.split_once("once on ").unwrap().0;
        sqlx::query("UPDATE steps SET started_at = ?, why = ? WHERE id = ?")
            .bind(then)
            .bind(format!("{start}{}.", at(then)))
            .bind(step)
            .execute(&f.store.pool)
            .await
            .unwrap();
        let said = decide(&f, &run, true).await;

        assert_ne!(f.run(&run).await.status, RunStatus::Waiting);
        if passed {
            assert_eq!(said, "The time of this task has passed; give it a later one.");
            assert!(tasks(&f).await.is_empty());
        } else {
            let next = tasks(&f).await[0].next_at.unwrap();
            assert!(next < before + Duration::minutes(6), "{next}");
        }
    }
}

#[tokio::test]
async fn a_second_question_about_a_relative_time_is_answered_with_one_yes() {
    let f = engine().await;
    let id = put(&f, TaskMode::AutonomousSilent, "Mail").await;
    let run = run_from(&f, From::Reader).await;
    let asked = json!({"action": "update", "task_id": id, "schedule_type": "once", "at": "in 10 minutes"});
    assert_eq!(call(&f, &run, &asked).await, None);
    let (first, _) = question(&f, &run).await;
    let at = |started: OffsetDateTime| Schedule::Once { at: started + Duration::minutes(10) }.describe("UTC");
    let started = async |step: i64| {
        let steps = f.store.store.open_steps(run.id).await.unwrap();
        steps.into_iter().find(|open| open.id == step).unwrap().started_at
    };
    // As if some minutes had gone by before each yes.
    let ago = async |step: i64, minutes: i64| {
        let then = started(step).await - Duration::minutes(minutes);
        sqlx::query("UPDATE steps SET started_at = ? WHERE id = ?")
            .bind(then)
            .bind(step)
            .execute(&f.store.pool)
            .await
            .unwrap();
        then
    };
    ago(first, 7).await;
    let query = "UPDATE tasks SET content = 'Other mail' WHERE id = ?";
    sqlx::query(query).bind(id).execute(&f.store.pool).await.unwrap();
    assert!(f.engine.decide(first, true).await.unwrap());
    f.advance(&run).await;

    let (second, why) = question(&f, &run).await;
    let shown = at(started(second).await);
    assert!(second != first && why.contains("Other mail") && why.contains(&shown), "{shown}: {why}");
    let then = ago(second, 5).await;
    sqlx::query("UPDATE steps SET why = ? WHERE id = ?")
        .bind(why.replace(&shown, &at(then)))
        .bind(second)
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert!(decide(&f, &run, true).await.contains("Changed task"));
    let next = task(&f, id).await.next_at.unwrap();
    assert_eq!(next.unix_timestamp(), (then + Duration::minutes(10)).unix_timestamp());
}

#[tokio::test]
async fn a_kill_between_two_questions_loses_neither_the_call_nor_the_question() {
    let mut f = engine().await;
    let run = run_from(&f, From::Reader).await;
    assert_eq!(call(&f, &run, &autonomous("Mail")).await, None);
    let (first, _) = question(&f, &run).await;
    assert!(f.engine.decide(first, true).await.unwrap());
    let end = StepEnd {
        status: StepStatus::Failed,
        output: "Asked again.".into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: std::time::Duration::ZERO,
    };
    assert!(f.store.store.end_step(first, end, Vec::new()).await.unwrap());
    f.reboot().await;
    f.advance(&run).await;
    assert_ne!(question(&f, &run).await.0, first);
    assert!(decide(&f, &run, true).await.contains("Added task "));
    assert_eq!(tasks(&f).await.len(), 1);
}
