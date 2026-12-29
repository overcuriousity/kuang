//! What a thread can have of its own instead of what the configuration says.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::config::{Permission, Profile, Provider, Settings};
use kuang::engine::Advance;
use kuang::store::{NewTask, NewWorker, Origin, Parent, Role, Run, RunStatus, Spawned, TaskMode};
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine, engine_with, failed, reply, run_id};
use support::model_server::{ModelServer, Reply};
use time::OffsetDateTime;

const TASK: &str = "task";
const WORKER: &str = "worker_delegation";
const LIMIT: &str = "This answer has made 3 rounds of calls; give the rest to worker_delegation in one piece and end \
your answer.";
const OWNER_ONLY: &str = "This command is for the owner only.";

async fn say(f: &Fixture, text: &str) -> String {
    reply(f.service().send(&f.user().await, f.thread, text, None).await.unwrap())
}

async fn listed(f: &Fixture, name: &str) -> String {
    let list = say(f, "/set").await;
    let line = list.lines().find_map(|line| line.strip_prefix(&format!("{name}: ")));
    line.unwrap_or_else(|| panic!("{name} is not in: {list}")).to_owned()
}

/// A second backend, which no role uses.
fn add_spare(settings: &mut Settings, server: &ModelServer) {
    let mut spare = settings.backends[0].clone();
    (spare.name, spare.model, spare.base_url) = ("spare".into(), "spare-model".into(), Some(server.url()));
    spare.context_size = 16_000;
    settings.backends.push(spare);
}

fn names(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().map(Vec::as_slice).unwrap_or_default();
    tools.iter().map(|tool| tool["function"]["name"].as_str().unwrap()).collect()
}

fn system(request: &Value) -> &str {
    request["messages"][0]["content"].as_str().unwrap()
}

fn write(path: &str) -> (&'static str, Value) {
    ("write_file", json!({"path": path, "content": "x"}))
}

async fn results(f: &Fixture, run: &Run) -> Vec<String> {
    let messages = f.messages(run).await;
    messages.into_iter().filter(|m| m.role == Role::Tool).map(|m| m.content).collect()
}

/// Has the run make these calls, each in an answer of its own, and gives what each was told.
async fn rounds(f: &Fixture, run: &Run, wanted: &[(&str, Value)]) -> Vec<String> {
    let before = results(f, run).await.len();
    for call in wanted {
        f.server.reply(calls(std::slice::from_ref(call)));
        for _ in 0..2 {
            assert_eq!(f.advance(run).await, Advance::Again);
        }
    }
    results(f, run).await.split_off(before)
}

fn files(count: usize) -> Vec<(&'static str, Value)> {
    (0..count).map(|number| write(&format!("{number}.txt"))).collect()
}

fn worker(run: i64, call: &str, profile: &str) -> NewWorker {
    NewWorker {
        parent: Parent::Call { run, message: 1, call: call.into() },
        objective: "Dig".into(),
        context: None,
        profile: profile.into(),
        seconds: 300,
        needs: Vec::new(),
        not_before: None,
        run_if_failed: false,
        outside: false,
    }
}

/// A run of the chat that is about a report.
async fn with_hops(f: &Fixture, hops: u32) -> Run {
    let run = f.send("go").await;
    sqlx::query("UPDATE runs SET hops = ? WHERE id = ?").bind(hops).bind(run.id).execute(&f.store.pool).await.unwrap();
    f.run(&run).await
}

#[tokio::test]
async fn set_lists_each_setting_with_its_value_and_where_it_comes_from() {
    let f = engine().await;

    let list = say(&f, "/set").await;

    let expected = [
        "backend: local (app.roles.base)",
        "language: en (app.language)",
        "lite: off (default)",
        "inline_rounds: 3 (app.workers.inline_rounds)",
        "plain_calls: off (app.plain_calls.enabled)",
    ];
    assert_eq!(list.lines().collect::<Vec<_>>(), expected);

    say(&f, "/set inline_rounds 0").await;
    assert_eq!(listed(&f, "inline_rounds").await, "0 (set for this thread)");
}

#[tokio::test]
async fn a_setting_is_changed_kept_and_taken_back_for_one_thread() {
    let mut f = engine().await;
    let other = f.store.store.thread(f.store.user, Some("b"), Origin::Web).await.unwrap().id;
    for (text, name, value, before) in [
        ("/set backend local", "backend", "local", "local (app.roles.base)"),
        ("/set language de", "language", "de", "en (app.language)"),
        ("/set Lite ON", "lite", "on", "off (default)"),
        ("/set inline_rounds 5", "inline_rounds", "5", "3 (app.workers.inline_rounds)"),
        ("/set plain_calls on", "plain_calls", "on", "off (app.plain_calls.enabled)"),
    ] {
        let said = say(&f, text).await;
        assert!(said.starts_with(&format!("{name} is now {value} (set for this thread).")), "{said}");
        f.reboot().await;
        assert_eq!(listed(&f, name).await, format!("{value} (set for this thread)"));
        let elsewhere = reply(f.service().send(&f.user().await, other, "/set", None).await.unwrap());
        assert!(elsewhere.contains(&format!("{name}: {before}")), "{elsewhere}");

        let said = say(&f, &format!("/set {name} default")).await;
        assert!(said.starts_with(&format!("{name} is now {before}.")), "{said}");
        assert_eq!(listed(&f, name).await, before);
    }
}

#[tokio::test]
async fn a_wrong_name_or_value_is_refused_with_the_possible_ones() {
    let spare = ModelServer::start().await;
    let f = engine_with(|s| add_spare(s, &spare)).await;
    let number = "use a number of rounds such as 5, 0 for no limit, or default.";
    let languages = "use one of de, en, es, fr, it, ja, zh or default.";
    for (text, sentence) in [
        (
            "/set color red",
            "There is no setting color; use one of backend, language, lite, inline_rounds or plain_calls.".to_owned(),
        ),
        ("/set backend gone", "backend cannot be gone; use one of local, spare or default.".into()),
        ("/set language klingon", format!("language cannot be klingon; {languages}")),
        ("/set lite maybe", "lite cannot be maybe; use one of on, off or default.".into()),
        ("/set lite on now", "lite cannot be on now; use one of on, off or default.".into()),
        ("/set plain_calls 1", "plain_calls cannot be 1; use one of on, off or default.".into()),
        ("/set inline_rounds -1", format!("inline_rounds cannot be -1; {number}")),
        ("/set inline_rounds many", format!("inline_rounds cannot be many; {number}")),
        ("/set lite", "Give a value for lite; use one of on, off or default.".into()),
    ] {
        assert_eq!(say(&f, text).await, sentence, "{text}");
    }
    assert!(!say(&f, "/set").await.contains("set for this thread"));
}

#[tokio::test]
async fn the_backend_of_a_thread_is_asked_first_and_the_others_take_over() {
    let spare = ModelServer::start().await;
    let f = engine_with(|s| add_spare(s, &spare)).await;
    say(&f, "/set backend spare").await;
    let service = f.service();
    let status = service.status(&f.user().await, Some(f.thread)).await.unwrap();
    assert_eq!(status.context_size, 16_000);
    let asked = |server: &ModelServer| server.requests().iter().filter(|request| request.is_object()).count();

    spare.reply(Reply::Text("From the spare one.".into()));
    let run = f.ask("one").await;
    assert_eq!(f.last(&run).await.content, "From the spare one.");
    assert_eq!((asked(&spare), asked(&f.server)), (1, 0));

    spare.reply(Reply::Status(500, "{}".into()));
    f.server.reply(Reply::Text("From the first one.".into()));
    let run = f.ask("two").await;
    assert_eq!(f.last(&run).await.content, "From the first one.");
    assert_eq!((asked(&spare), asked(&f.server)), (2, 1));

    // Another thread is as before.
    let other = f.store.store.thread(f.store.user, Some("b"), Origin::Web).await.unwrap().id;
    f.server.reply(Reply::Text("Here too.".into()));
    let run = f.store.store.enqueue(other, f.first("three")).await.unwrap();
    f.drive(&run).await;
    assert_eq!((asked(&spare), asked(&f.server)), (2, 2));
}

#[tokio::test]
async fn a_summary_is_written_by_the_backend_of_the_thread_unless_another_is_named_for_it() {
    for named in [false, true] {
        let spare = ModelServer::start().await;
        let f = engine_with(|s| {
            add_spare(s, &spare);
            s.context.keep_recent = 2;
            if named {
                s.roles.compaction = vec!["local".into()];
            }
        })
        .await;
        say(&f, "/set backend spare").await;
        for text in ["My cat is called Tom. ".repeat(100), "And my dog Rex.".into()] {
            spare.reply(Reply::Text("Noted.".into()));
            f.ask(&text).await;
        }
        let writer = if named { &f.server } else { &spare };
        writer.reply(Reply::Text("- Cat: Tom".into()));

        let said = say(&f, "/compact").await;

        assert!(said.starts_with("Shortened the context"), "{said}");
    }
}

#[tokio::test]
async fn the_workers_of_a_thread_use_its_backend() {
    let spare = ModelServer::start().await;
    let f = engine_with(|s| add_spare(s, &spare)).await;
    say(&f, "/set backend spare").await;
    spare.reply(calls(&[(WORKER, json!({"objective": "Find moss"}))]));
    for text in ["It is under way.", "Moss is soft.", "The moss is soft."] {
        spare.reply(Reply::Text(text.into()));
    }
    f.ask("How is the moss?").await;

    let service = f.service();
    service.resume().await.unwrap();

    let report = f.reported().await;
    assert_eq!(f.last(&report).await.content, "The moss is soft.");
    assert_eq!((spare.requests().len(), f.server.requests().len()), (4, 0));
}

#[tokio::test]
async fn a_backend_that_is_gone_is_left_out_and_set_says_so() {
    let spare = ModelServer::start().await;
    let mut f = engine_with(|s| add_spare(s, &spare)).await;
    say(&f, "/set backend spare").await;
    f.restart(|s| s.backends.truncate(1));

    f.server.reply(Reply::Text("Yes.".into()));
    assert_eq!(f.ask("hi").await.status, RunStatus::Done);
    assert_eq!(
        listed(&f, "backend").await,
        "local (app.roles.base; spare, which is set for this thread, is no longer in app.backends)"
    );
    assert_eq!(say(&f, "/set backend default").await, "backend is now local (app.roles.base).");
}

#[tokio::test]
async fn a_worker_whose_thread_names_a_backend_that_is_gone_uses_the_others() {
    let spare = ModelServer::start().await;
    let mut f = engine_with(|s| add_spare(s, &spare)).await;
    say(&f, "/set backend spare").await;
    spare.reply(calls(&[(WORKER, json!({"objective": "Find moss"}))]));
    spare.reply(Reply::Text("It is under way.".into()));
    f.ask("How is the moss?").await;
    f.restart(|s| s.backends.truncate(1));
    for text in ["Moss is soft.", "The moss is soft."] {
        f.server.reply(Reply::Text(text.into()));
    }

    let service = f.service();
    service.resume().await.unwrap();

    let report = f.reported().await;
    assert_eq!(f.last(&report).await.content, "The moss is soft.");
    assert_eq!((spare.requests().len(), f.server.requests().len()), (2, 2));
}

#[tokio::test]
async fn default_takes_a_setting_back_for_every_caller() {
    let f = engine().await;
    let (service, alice) = (f.service(), f.user().await);
    for back in [Some("default"), Some("DEFAULT"), None] {
        let set = service.set(&alice, f.thread, "lite", Some("on")).await.unwrap();
        assert_eq!(set.to_string(), "lite: on (set for this thread)");
        let set = service.set(&alice, f.thread, "lite", back).await.unwrap();
        assert_eq!(set.to_string(), "lite: off (default)", "{back:?}");
    }
}

#[tokio::test]
async fn a_lite_thread_has_no_workers_and_no_limit_of_rounds() {
    let f = engine().await;
    say(&f, "/set lite on").await;
    let run = f.send("go").await;

    let told = rounds(&f, &run, &files(5)).await;

    assert!(told.iter().all(|told| !told.contains("rounds of calls")), "{told:?}");
    assert_eq!(std::fs::read_dir(&f.place.workspace).unwrap().count(), 5);
    let refused = rounds(&f, &run, &[(WORKER, json!({"objective": "Dig"}))]).await;
    assert!(refused[0].starts_with("The tool worker_delegation is not available; use one of "), "{refused:?}");
    for request in f.server.requests() {
        assert!(!names(&request).contains(&WORKER) && names(&request).contains(&TASK));
        assert!(!system(&request).contains(WORKER));
    }
}

#[tokio::test]
async fn tasks_still_fire_in_a_lite_thread() {
    let f = engine().await;
    say(&f, "/set lite on").await;
    let now = OffsetDateTime::now_utc();
    let store = &f.store.store;
    let schedule = kuang::background::schedule::Schedule::Once { at: now + time::Duration::hours(1) };
    let task = NewTask {
        thread: f.thread,
        content: "Look at the moss".into(),
        schedule: Some(schedule),
        mode: TaskMode::AutonomousNotify,
        prompt: Some("Look at the moss".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    store.add_task(task, now, "UTC").await.unwrap();
    sqlx::query("UPDATE tasks SET next_at = ?").bind(now).execute(&f.store.pool).await.unwrap();
    for text in ["It is green.", "The moss is green."] {
        f.server.reply(Reply::Text(text.into()));
    }

    let service = f.service();
    service.resume().await.unwrap();

    let report = f.reported().await;
    assert_eq!(f.last(&report).await.content, "The moss is green.");
}

#[tokio::test]
async fn after_three_rounds_only_workers_and_tasks_are_left() {
    let f = engine().await;
    let run = f.send("go").await;
    // One with two calls is one round, and a call that fails at its work has been made.
    f.server.reply(calls(&[write("a.txt"), write("b.txt")]));
    for _ in 0..3 {
        assert_eq!(f.advance(&run).await, Advance::Again);
    }
    let allowed = rounds(&f, &run, &[("read_file", json!({"path": "none.txt"})), write("c.txt")]).await;
    assert!(!allowed.contains(&LIMIT.to_owned()), "{allowed:?}");

    let told = rounds(
        &f,
        &run,
        &[
            write("d.txt"),
            (TASK, json!({"action": "add", "content": "Go on tomorrow"})),
            (WORKER, json!({"objective": "Write the rest"})),
            write("e.txt"),
            ("nonsense", json!({})),
        ],
    )
    .await;

    assert_eq!((told[0].as_str(), told[3].as_str()), (LIMIT, LIMIT));
    assert!(told[1].starts_with("Added task 1"), "{told:?}");
    assert!(told[2].starts_with("Worker ") && told[2].contains("will run in the background"), "{told:?}");
    assert!(told[4].starts_with("The tool nonsense is not available"), "{told:?}");
    for (name, there) in [("a.txt", true), ("b.txt", true), ("c.txt", true), ("d.txt", false), ("e.txt", false)] {
        assert_eq!(f.place.workspace.join(name).exists(), there, "{name}");
    }
    let failed = f.steps(&run).await.iter().filter(|step| *step == "tool failed").count();
    assert_eq!(failed, 4);
    // The next answer counts from the start.
    f.server.reply(Reply::Text("The rest is under way.".into()));
    f.drive(&run).await;
    let next = f.send("more").await;
    assert!(!rounds(&f, &next, &files(1)).await.contains(&LIMIT.to_owned()));
}

#[tokio::test]
async fn a_round_counts_only_if_a_call_of_another_tool_was_really_made() {
    let f = engine_with(|s| {
        s.workers.inline_rounds = 1;
        s.tools.insert("execute_shell".into(), Permission::Ask);
        s.tools.insert("fetch_url".into(), Permission::Deny);
    })
    .await;
    let run = f.send("go").await;
    let limited = |told: &str| told.contains("give the rest to worker_delegation");
    let wanted = [
        (TASK, json!({"action": "list"})),
        (WORKER, json!({"action": "status"})),
        ("write_file", json!({"path": "a.txt"})),
        ("fetch_url", json!({"url": "http://127.0.0.1:1/"})),
        ("nonsense", json!({})),
    ];
    let told = rounds(&f, &run, &wanted).await;
    assert!(!told.iter().any(|told| limited(told)), "{told:?}");
    // The owner says no to one, and to the other one does the configuration after the owner has said yes.
    let shell = ("execute_shell", json!({"command": "true"}));
    f.server.reply(calls(std::slice::from_ref(&shell)));
    assert_eq!(f.drive(&run).await.status, RunStatus::Waiting);
    assert!(f.engine.decide(f.waiting_step(run.id).await, false).await.unwrap());
    f.server.reply(calls(&[shell]));
    assert_eq!(f.drive(&run).await.status, RunStatus::Waiting);
    let step = f.waiting_step(run.id).await;
    assert!(f.engine.decide(step, true).await.unwrap());
    sqlx::query("UPDATE messages SET tool_calls = replace(tool_calls, 'command', 'order') WHERE run_id = ?")
        .bind(run.id)
        .execute(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(f.advance(&run).await, Advance::Again);
    assert!(results(&f, &run).await.pop().unwrap().starts_with("Correct these arguments"));

    // One that was made is enough, whatever else is in the same answer.
    f.server.reply(calls(&[(TASK, json!({"action": "list"})), ("nonsense", json!({})), write("a.txt")]));
    for _ in 0..4 {
        assert_eq!(f.advance(&run).await, Advance::Again);
    }
    assert!(f.place.workspace.join("a.txt").exists());
    assert!(limited(&rounds(&f, &run, &[write("b.txt")]).await[0]));
}

#[tokio::test]
async fn a_model_that_ignores_the_limit_is_told_so_until_its_run_ends() {
    let f = engine_with(|s| s.limits.rounds = 7).await;
    let run = f.send("go").await;
    for call in files(7) {
        f.server.reply(calls(&[call]));
    }

    let run = f.drive(&run).await;

    assert_eq!(run.status, RunStatus::Failed);
    assert_eq!(failed(&run), "Stopped after 7 rounds. Send \"continue\" to go on.");
    let told = results(&f, &run).await;
    // The run ends before the call of the seventh is looked at.
    assert_eq!(
        told.iter().map(|told| told == LIMIT).collect::<Vec<_>>(),
        [false, false, false, true, true, true, false]
    );
    assert_eq!(std::fs::read_dir(&f.place.workspace).unwrap().count(), 3);
}

#[tokio::test]
async fn there_is_no_limit_of_rounds_while_no_more_workers_fit_in() {
    let f = engine().await;
    let run = f.send("go").await;
    rounds(&f, &run, &files(3)).await;
    for number in 0..19 {
        f.store.store.spawn(worker(run.id, &number.to_string(), "full_worker")).await.unwrap();
    }
    assert_eq!(rounds(&f, &run, &[write("a.txt")]).await, [LIMIT]);

    f.store.store.spawn(worker(run.id, "last", "full_worker")).await.unwrap();

    assert_ne!(rounds(&f, &run, &[write("a.txt")]).await, [LIMIT]);
    assert!(f.place.workspace.join("a.txt").exists());
}

#[tokio::test]
async fn the_limit_of_rounds_is_that_of_the_thread_or_none() {
    let f = engine_with(|s| s.workers.inline_rounds = 1).await;
    let one = "This answer has made 1 round of calls; give the rest to worker_delegation in one piece and end your \
               answer.";
    let limited = async |count: usize| {
        let run = f.send("go").await;
        let told = rounds(&f, &run, &files(count)).await;
        f.server.reply(Reply::Text("Done.".into()));
        f.drive(&run).await;
        told.iter().map(|told| told.contains("give the rest to worker_delegation")).collect::<Vec<_>>()
    };
    assert_eq!(limited(2).await, [false, true]);
    let run = f.send("go").await;
    assert_eq!(rounds(&f, &run, &files(2)).await[1], one);
    f.server.reply(Reply::Text("Done.".into()));
    f.drive(&run).await;

    say(&f, "/set inline_rounds 2").await;
    assert_eq!(limited(3).await, [false, false, true]);
    say(&f, "/set inline_rounds 0").await;
    assert_eq!(limited(6).await, [false; 6]);
}

#[tokio::test]
async fn a_run_that_may_start_no_workers_has_no_limit_of_rounds() {
    let limited = |told: &[String]| told.iter().any(|told| told.contains("rounds of calls"));

    // Five reports in a row, after which no worker is started any more.
    let f = engine().await;
    let run = with_hops(&f, 5).await;
    assert!(!limited(&rounds(&f, &run, &files(5)).await));
    f.server.reply(Reply::Text("Done.".into()));
    f.drive(&run).await;
    let run = with_hops(&f, 4).await;
    assert!(limited(&rounds(&f, &run, &files(4)).await));

    let f = engine_with(|s| {
        s.tools.insert(WORKER.into(), Permission::Deny);
    })
    .await;
    let run = f.send("go").await;
    assert!(!limited(&rounds(&f, &run, &files(5)).await));

    // A guest, and a worker that can start others.
    let f = engine_with(|s| {
        s.profiles.insert("lead".into(), Profile { tools: vec!["write_file".into(), WORKER.into()] });
    })
    .await;
    let guest = f.user_named("guest").await;
    let theirs = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let run = f.store.store.enqueue(theirs, f.first("go")).await.unwrap();
    let fetch = ("fetch_url", json!({"url": "http://127.0.0.1:1/"}));
    assert!(!limited(&rounds(&f, &run, &vec![fetch; 5]).await));
    let chat = f.send("go").await;
    let Spawned::New(worker) = f.store.store.spawn(worker(chat.id, "c", "lead")).await.unwrap() else {
        panic!("spawned before")
    };
    f.store.store.hand_over(chat.id).await.unwrap();
    f.store.store.settle(OffsetDateTime::now_utc(), &kuang::engine::prompt::WorkerTexts::default()).await.unwrap();
    let worker = f.store.store.run(worker).await.unwrap();
    assert!(!limited(&rounds(&f, &worker, &files(5)).await));
    assert!(names(&f.server.requests().pop().unwrap()).contains(&WORKER));
}

#[tokio::test]
async fn a_call_that_the_owner_has_approved_is_made_whatever_the_limit_is_by_now() {
    let f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let run = f.send("go").await;
    rounds(&f, &run, &[("read_file", json!({"path": "none.txt"}))]).await;
    f.server.reply(calls(&[write("a.txt")]));
    assert_eq!(f.drive(&run).await.status, RunStatus::Waiting);
    say(&f, "/set inline_rounds 1").await;
    let step = f.waiting_step(run.id).await;

    assert!(f.engine.decide(step, true).await.unwrap());
    assert_eq!(f.advance(&run).await, Advance::Again);

    assert!(f.place.workspace.join("a.txt").exists());
    // And the next one is refused before the owner is asked.
    assert!(rounds(&f, &run, &[write("b.txt")]).await[0].contains("1 round of calls"));
}

#[tokio::test]
async fn a_new_conversation_greets_in_the_language_of_the_thread() {
    let f = engine().await;
    let service = f.service();
    let mut greetings = Vec::new();
    for text in ["/set language de", "/set language default"] {
        say(&f, text).await;
        f.server.reply(Reply::Text("Hello.".into()));
        let run = run_id(service.send(&f.user().await, f.thread, "/new", None).await.unwrap());
        let run = f.ended(run).await;
        greetings.push(f.messages(&run).await[0].content.trim().to_owned());
    }
    let seed = |text: &str| text.trim().to_owned();
    assert_eq!(greetings, [seed(include_str!("../prompts/seed/de.txt")), seed(include_str!("../prompts/seed/en.txt"))]);
}

#[tokio::test]
async fn a_change_counts_from_the_next_step_of_a_run_that_is_under_way() {
    let spare = ModelServer::anthropic().await;
    let f = engine_with(|s| {
        add_spare(s, &spare);
        s.backends[1].provider = Provider::Anthropic;
    })
    .await;
    let run = f.send("go").await;
    // The calls are saved, and none of them is made yet.
    let described = json!({"description": "Remind the user to check email."});
    f.server.reply(calls(&[(WORKER, json!({"objective": "Dig"})), (TASK, described.clone())]));
    assert_eq!(f.advance(&run).await, Advance::Again);
    assert_eq!(f.advance(&run).await, Advance::Again);
    say(&f, "/set lite on").await;
    f.server.reply(calls(&[(WORKER, json!({"objective": "Dig more"}))]));
    for _ in 0..3 {
        assert_eq!(f.advance(&run).await, Advance::Again);
    }

    let told = results(&f, &run).await;
    assert!(told[0].contains("will run in the background"), "{told:?}");
    assert!(told[1].starts_with("Correct these arguments") && told[1].contains("description"), "{told:?}");
    assert!(told[2].starts_with("The tool worker_delegation is not available"), "{told:?}");
    // The worker from before starts all the same.
    let ready: bool = sqlx::query_scalar("SELECT ready FROM workers").fetch_one(&f.store.pool).await.unwrap();
    assert!(ready);

    // A call with arguments is made also once the model is to use plain words.
    f.server.reply(calls(&[(TASK, json!({"action": "add", "content": "Email"}))]));
    assert_eq!(f.advance(&run).await, Advance::Again);
    say(&f, "/set plain_calls on").await;
    say(&f, "/set backend spare").await;
    assert_eq!(f.advance(&run).await, Advance::Again);
    assert!(results(&f, &run).await[3].starts_with("Added task 1"));
    spare.reply(Reply::Text("Done.".into()));
    assert_eq!(f.drive(&run).await.status, RunStatus::Done);
    let request = spare.requests().pop().unwrap();
    let tools = request["tools"].as_array().unwrap();
    let task = tools.iter().find(|tool| tool["name"] == TASK).unwrap();
    assert!(!task["input_schema"]["properties"]["description"].is_null(), "{task}");
}

#[tokio::test]
async fn plain_calls_can_be_switched_for_one_thread() {
    for (app, command, plain) in [(false, "/set plain_calls on", true), (true, "/set plain_calls off", false)] {
        let f = engine_with(|s| s.plain_calls.enabled = app).await;
        say(&f, command).await;
        f.server.reply(Reply::Text("Yes.".into()));
        f.ask("hi").await;
        let requests = f.server.requests();
        let task = requests[0]["tools"].as_array().unwrap().iter().find(|tool| tool["function"]["name"] == TASK);
        let described = !task.unwrap()["function"]["parameters"]["properties"]["description"].is_null();
        assert_eq!(described, plain);
    }
}

#[tokio::test]
async fn a_guest_sets_the_language_only() {
    let f = engine().await;
    let (service, guest) = (f.service(), f.user_named("guest").await);
    let thread = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let say = async |text| reply(service.send(&guest, thread, text, None).await.unwrap());

    assert_eq!(say("/set").await, "language: en (app.language)");
    assert!(say("/set language de").await.starts_with("language is now de (set for this thread)."));
    assert_eq!(say("/set").await, "language: de (set for this thread)");
    assert!(say("/set language default").await.starts_with("language is now en (app.language)."));
    for text in ["/set backend local", "/set lite on", "/set inline_rounds 0", "/set plain_calls on", "/set lite x"] {
        assert_eq!(say(text).await, OWNER_ONLY, "{text}");
    }
    assert_eq!(say("/set color red").await, "There is no setting color; use language.");
    let set: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM thread_settings WHERE COALESCE(backend, lite, inline_rounds, plain_calls) IS NOT NULL",
    )
    .fetch_one(&f.store.pool)
    .await
    .unwrap();
    assert_eq!(set, 0);
}

#[tokio::test]
async fn what_is_stored_for_a_guest_besides_the_language_is_ignored() {
    let spare = ModelServer::start().await;
    let f = engine_with(|s| add_spare(s, &spare)).await;
    let (service, guest) = (f.service(), f.user_named("guest").await);
    let thread = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    // As for one who was the owner before.
    sqlx::query(
        "INSERT INTO thread_settings (thread_id, backend, language, lite, inline_rounds, plain_calls)
         VALUES (?, 'spare', 'de', 1, 1, 1)",
    )
    .bind(thread)
    .execute(&f.store.pool)
    .await
    .unwrap();
    f.server.reply(Reply::Text("Hallo.".into()));

    let run = run_id(service.send(&guest, thread, "/new", None).await.unwrap());

    let run = f.ended(run).await;
    assert_eq!(f.last(&run).await.content, "Hallo.");
    assert_eq!(f.messages(&run).await[0].content.trim(), include_str!("../prompts/seed/de.txt").trim());
    assert_eq!((spare.requests().len(), f.server.requests().len()), (0, 1));
    let status = service.status(&guest, Some(thread)).await.unwrap();
    assert_eq!(status.context_size, f.settings.backends[0].context_size);
    assert_eq!(service.model(&guest, thread).await.unwrap(), f.settings.backends[0].model);
}
