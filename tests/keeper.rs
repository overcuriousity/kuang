//! The loop that starts workers, wakes those who wait for them and gives their reports.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kuang::background::keeper::{Keeper, KeeperParts};
use kuang::background::schedule::Schedule;
use kuang::config::Permission;
use kuang::engine::Runner;
use kuang::engine::prompt::WorkerTexts;
use kuang::service::Service;
use kuang::store::{NewMessage, NewTask, NewWorker, Parent, Role, Run, RunStatus, Spawned, Store, TaskMode, Which};
use kuang::tools::path::Event;
use serde_json::{Value, json};
use support::api::{Stream, api_app, thread};
use support::engine::{Fixture, calls, engine, engine_with, failed, run_id, until};
use support::model_server::Reply;
use support::sandbox::{parent, pids, unique_sleep, until_running};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

fn asked(parent: i64, objective: &str) -> NewWorker {
    NewWorker {
        parent: Parent::Call { run: parent, message: 1, call: objective.into() },
        objective: objective.into(),
        context: None,
        profile: "full_worker".into(),
        seconds: 300,
        needs: Vec::new(),
        not_before: None,
        run_if_failed: false,
        outside: false,
    }
}

fn message(text: &str) -> NewMessage {
    NewMessage {
        role: Role::User,
        content: text.into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
    }
}

async fn add(store: &Store, worker: NewWorker) -> i64 {
    let Spawned::New(run) = store.spawn(worker).await.unwrap() else { panic!("spawned before") };
    run
}

/// The user's message and the workers it asks for. Nothing of it has been answered yet.
async fn chat_with<const N: usize>(f: &Fixture, objectives: [&str; N]) -> (Run, [i64; N]) {
    let chat = f.send("go").await;
    let mut workers = [0; N];
    for (worker, objective) in workers.iter_mut().zip(objectives) {
        *worker = add(&f.store.store, asked(chat.id, objective)).await;
    }
    (chat, workers)
}

/// One more worker that needs all of these, whatever becomes of them, so that there is one report in the end.
async fn joined(f: &Fixture, chat: &Run, workers: &[i64]) -> i64 {
    let last = NewWorker { needs: workers.to_vec(), run_if_failed: true, ..asked(chat.id, "Sum it up") };
    add(&f.store.store, last).await
}

/// Answers the message that asked for the workers. No keeper may be there yet, so that no worker takes the answer.
async fn answer(f: &Fixture, chat: &Run) {
    f.server.reply(Reply::Text("I have asked them.".into()));
    assert_eq!(f.drive(chat).await.status, RunStatus::Done);
}

async fn resumed(f: &Fixture) -> Service {
    let service = f.service();
    service.resume().await.unwrap();
    service
}

async fn status(f: &Fixture, run: i64) -> RunStatus {
    f.store.store.run(run).await.unwrap().status
}

/// What the model was told, without the system prompt.
fn said(request: &Value) -> Vec<&str> {
    request["messages"].as_array().unwrap()[1..].iter().map(|m| m["content"].as_str().unwrap()).collect()
}

fn write(path: &str) -> Reply {
    calls(&[("write_file", json!({"path": path, "content": "x"}))])
}

#[tokio::test]
async fn two_workers_and_one_that_needs_both_end_in_one_report() {
    let f = engine().await;
    let (chat, [one, two]) = chat_with(&f, ["Find moss", "Find fern"]).await;
    let sum = add(&f.store.store, NewWorker { needs: vec![one, two], ..asked(chat.id, "Compare them") }).await;
    answer(&f, &chat).await;
    for text in ["Moss is soft.", "Fern is tall.", "Fern is taller.", "Take the fern."] {
        f.server.reply(Reply::Text(text.into()));
    }

    let _service = resumed(&f).await;

    let report = f.reported().await;
    assert_eq!(report.status, RunStatus::Done, "{report:?}");
    assert_eq!(f.last(&report).await.content, "Take the fern.");
    for run in [one, two, sum] {
        assert_eq!(status(&f, run).await, RunStatus::Done);
    }
    let requests = f.server.requests();
    assert_eq!(requests.len(), 5);
    let of_sum = said(&requests[3])[0];
    assert!(of_sum.starts_with("Compare them"), "{of_sum}");
    assert!(of_sum.contains("Moss is soft.") && of_sum.contains("Fern is tall."), "{of_sum}");
    let reports = f.reports().await;
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("Fern is taller."), "{reports:?}");
}

#[tokio::test]
async fn no_more_workers_run_than_allowed() {
    let f = engine_with(|s| s.workers.parallel = 2).await;
    let (chat, workers) = chat_with(&f, ["a", "b", "c", "d", "e"]).await;
    joined(&f, &chat, &workers).await;
    answer(&f, &chat).await;
    let go = CancellationToken::new();
    for _ in &workers {
        f.server.reply(Reply::Once(go.clone(), "Done.".into()));
    }
    f.server.reply(Reply::Text("Five times done.".into()));
    f.server.reply(Reply::Text("All five are done.".into()));

    let _service = resumed(&f).await;

    until(|| f.server.requests().len() == 3).await;
    for run in workers {
        f.once(run, |status| status != RunStatus::Held).await;
    }
    // Long enough for a third one to ask, if it could.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(f.server.requests().len(), 3, "the chat and two workers");
    go.cancel();
    for run in workers {
        assert_eq!(f.ended(run).await.status, RunStatus::Done);
    }
    assert_eq!(f.last(&f.reported().await).await.content, "All five are done.");
    assert_eq!(f.server.most_at_once(), 2);
    assert_eq!(f.server.requests().len(), 8);
}

#[tokio::test]
async fn a_parent_that_waits_does_not_take_a_place() {
    let f = engine_with(|s| s.workers.parallel = 1).await;
    let (chat, [lead]) = chat_with(&f, ["Lead"]).await;
    let child = add(&f.store.store, asked(lead, "Look")).await;
    answer(&f, &chat).await;
    for text in ["I wait for it.", "Moss.", "It is moss.", "Moss, then."] {
        f.server.reply(Reply::Text(text.into()));
    }

    let _service = resumed(&f).await;

    assert_eq!(f.last(&f.reported().await).await.content, "Moss, then.");
    assert_eq!((status(&f, lead).await, status(&f, child).await), (RunStatus::Done, RunStatus::Done));
    let requests = f.server.requests();
    assert_eq!(said(&requests[2])[0].lines().next(), Some("Look"));
    assert!(said(&requests[3]).last().unwrap().contains("Moss."), "the lead is given the report");
    assert_eq!(f.server.most_at_once(), 1);
}

#[tokio::test]
async fn a_worker_waiting_for_approval_does_not_take_a_place() {
    let f = engine_with(|s| {
        s.workers.parallel = 1;
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (chat, [asking, other]) = chat_with(&f, ["Write", "Look"]).await;
    joined(&f, &chat, &[asking, other]).await;
    answer(&f, &chat).await;
    f.server.reply(write("a.txt"));
    f.server.reply(Reply::Text("Moss.".into()));

    let service = resumed(&f).await;

    // Either of them can be the first to ask the model.
    until(|| f.server.requests().len() == 3).await;
    let is_waiting = f.store.store.run(asking).await.unwrap().status == RunStatus::Waiting;
    let (asking, other) = if is_waiting { (asking, other) } else { (other, asking) };
    let step = f.waiting_step(asking).await;
    assert_eq!(f.ended(other).await.status, RunStatus::Done);
    f.server.reply(Reply::Text("Written.".into()));
    f.server.reply(Reply::Text("Written, and moss.".into()));
    f.server.reply(Reply::Text("Both are done.".into()));
    service.decide(&f.user().await, step, true).await.unwrap();
    assert_eq!(f.ended(asking).await.status, RunStatus::Done);
    assert_eq!(f.last(&f.reported().await).await.content, "Both are done.");
}

#[tokio::test]
async fn a_message_and_a_report_are_answered_one_after_the_other() {
    let f = engine().await;
    let (service, alice) = (resumed(&f).await, f.user().await);
    let first_may_end = CancellationToken::new();
    f.server.reply(Reply::Once(first_may_end.clone(), "A worker looks.".into()));
    let first = run_id(service.send(&alice, f.thread, "Find moss.", None).await.unwrap());
    until(|| f.server.requests().len() == 1).await;

    // The report becomes due while the first answer is being written, and then there is another message.
    f.server.reply(Reply::Text("Moss.".into()));
    let worker = add(&f.store.store, asked(first, "Dig")).await;
    assert!(f.store.store.hand_over(first).await.unwrap());
    assert_eq!(f.ended(worker).await.status, RunStatus::Done);
    let start = Instant::now();
    while f.reports().await.is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10), "there is no report");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let second = run_id(service.send(&alice, f.thread, "And fern?", None).await.unwrap());
    f.server.reply(Reply::Text("It is moss.".into()));
    f.server.reply(Reply::Text("Fern too.".into()));
    assert_eq!(status(&f, first).await, RunStatus::Running);
    assert_eq!(f.server.requests().len(), 2, "both wait for the first answer");
    first_may_end.cancel();

    let report = f.reported().await;
    assert!(first < report.id && report.id < second);
    assert_eq!(f.last(&report).await.content, "It is moss.");
    let second = f.ended(second).await;
    assert_eq!(f.last(&second).await.content, "Fern too.");
    let requests = f.server.requests();
    assert_eq!(requests.len(), 4);
    let of_report = said(&requests[2]);
    assert_eq!(of_report[..2], ["Find moss.", "A worker looks."]);
    assert!(of_report.len() == 3 && of_report[2].contains("Moss."), "{of_report:?}");
    let of_second = said(&requests[3]);
    assert_eq!(of_second[..3], of_report);
    assert_eq!(of_second[3..], ["It is moss.", "And fern?"]);
}

#[tokio::test]
async fn a_worker_waiting_for_a_place_can_be_cancelled() {
    let f = engine_with(|s| s.workers.parallel = 1).await;
    let (chat, workers) = chat_with(&f, ["a", "b", "c"]).await;
    joined(&f, &chat, &workers).await;
    answer(&f, &chat).await;
    let go = CancellationToken::new();
    f.server.reply(Reply::Once(go.clone(), "Done.".into()));
    f.server.reply(Reply::Text("One of three.".into()));
    f.server.reply(Reply::Text("One is done.".into()));
    let service = resumed(&f).await;
    until(|| f.server.requests().len() == 2).await;
    // Any of them can be the one that got the place.
    let mut waiting = Vec::new();
    for run in workers {
        if f.once(run, |status| status != RunStatus::Held).await.status == RunStatus::Queued {
            waiting.push(run);
        }
    }
    let [second, third] = waiting[..] else { panic!("{waiting:?}") };
    let busy = workers.into_iter().find(|run| !waiting.contains(run)).unwrap();

    // One through the runner, the other through the keeper.
    let alice = f.user().await;
    let cancelled = service.cancel(&alice, second);
    tokio::time::timeout(Duration::from_secs(5), cancelled).await.expect("it waits for a place").unwrap();
    assert_eq!(f.store.store.cancel_workers(f.thread, Which::One(third)).await.unwrap(), [third]);

    assert_eq!(status(&f, second).await, RunStatus::Cancelled);
    assert_eq!(f.ended(third).await.status, RunStatus::Cancelled);
    assert_eq!(status(&f, busy).await, RunStatus::Running);
    go.cancel();
    assert_eq!(f.last(&f.reported().await).await.content, "One is done.");
    assert_eq!(f.server.requests().len(), 4);
}

#[tokio::test]
async fn a_stop_of_the_server_does_not_wait_for_the_keeper() {
    let f = engine().await;
    let service = resumed(&f).await;
    // Until it sleeps.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let began = Instant::now();
    service.shutdown().await;

    assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
    let (chat, [worker]) = chat_with(&f, ["Dig"]).await;
    answer(&f, &chat).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(status(&f, worker).await, RunStatus::Held, "it has stopped");
}

#[tokio::test]
async fn a_stop_of_the_server_does_not_wait_for_a_place() {
    let f = engine_with(|s| s.workers.parallel = 1).await;
    let (chat, [one, two]) = chat_with(&f, ["a", "b"]).await;
    answer(&f, &chat).await;
    let go = CancellationToken::new();
    f.server.reply(Reply::Once(go.clone(), "Done.".into()));
    let service = resumed(&f).await;
    until(|| f.server.requests().len() == 2).await;
    f.once(two, |status| status != RunStatus::Held).await;

    let (began, stopping) = (Instant::now(), service.shutdown());
    let ((), ()) = tokio::join!(stopping, async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        go.cancel();
    });

    assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
    let mut statuses = [status(&f, one).await, status(&f, two).await];
    statuses.sort_by_key(|status| *status == RunStatus::Queued);
    assert_eq!(statuses, [RunStatus::Running, RunStatus::Queued]);
    assert_eq!(f.server.requests().len(), 2);
}

/// Goes on again at the latest when the test ends.
struct Frozen(u32);

impl Frozen {
    fn new(pid: u32) -> Self {
        Self::signal(pid, "-STOP");
        Self(pid)
    }

    fn signal(pid: u32, signal: &str) {
        assert!(Command::new("kill").args([signal, &pid.to_string()]).status().unwrap().success());
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        Self::signal(self.0, "-CONT");
    }
}

#[tokio::test]
async fn the_others_go_on_while_a_worker_is_slow_to_stop() {
    let f = engine().await;
    let (chat, [slow]) = chat_with(&f, ["Sleep"]).await;
    answer(&f, &chat).await;
    let sleep = unique_sleep();
    f.server.reply(calls(&[("execute_shell", json!({"command": format!("{sleep}; true"), "timeout": 120}))]));
    let (service, alice) = (resumed(&f).await, f.user().await);
    until_running(&sleep, 1).await;
    // The one that would end the command, two above it.
    let frozen = Frozen::new(parent(parent(pids(&sleep)[0])));
    f.store.store.cancel_workers(f.thread, Which::One(slow)).await.unwrap();
    f.ended(slow).await;

    let go = CancellationToken::new();
    f.server.reply(Reply::Once(go.clone(), "A worker looks.".into()));
    let message = run_id(service.send(&alice, f.thread, "Find moss.", None).await.unwrap());
    f.once(message, |status| status == RunStatus::Running).await;
    until(|| f.server.requests().len() == 3).await;
    f.server.reply(Reply::Text("Moss.".into()));
    let other = add(&f.store.store, asked(message, "Dig")).await;
    f.store.store.hand_over(message).await.unwrap();

    assert_eq!(f.ended(other).await.status, RunStatus::Done);
    let let_go = tokio::time::timeout(Duration::from_millis(20), service.cancel(&alice, slow));
    assert!(let_go.await.is_err(), "the slow one is no longer worked on");
    drop(frozen);
    until_running(&sleep, 0).await;
    go.cancel();
}

#[tokio::test]
async fn an_error_is_tried_again_after_a_while_and_at_once_on_a_nudge() {
    let f = engine().await;
    let (chat, [broken, fine]) = chat_with(&f, ["broken", "fine"]).await;
    answer(&f, &chat).await;
    let trigger = "CREATE TRIGGER broken BEFORE INSERT ON messages WHEN new.content LIKE 'broken%'
                   BEGIN SELECT RAISE(ABORT, 'broken'); END";
    sqlx::query(trigger).execute(&f.store.pool).await.unwrap();
    f.server.reply(Reply::Text("Fine.".into()));
    let _service = resumed(&f).await;
    assert_eq!(f.ended(fine).await.status, RunStatus::Done);
    assert_eq!(status(&f, broken).await, RunStatus::Held);

    f.server.reply(Reply::Text("Whole again.".into()));
    f.server.reply(Reply::Text("Both are fine.".into()));
    sqlx::query("DROP TRIGGER broken").execute(&f.store.pool).await.unwrap();
    f.store.store.nudge();

    let start = Instant::now();
    assert_eq!(f.ended(broken).await.status, RunStatus::Done);
    assert!(start.elapsed() < Duration::from_secs(4), "it has not waited for the next try");
    f.reported().await;

    // Without a nudge.
    sqlx::query(trigger).execute(&f.store.pool).await.unwrap();
    let (chat, [broken]) = chat_with(&f, ["broken"]).await;
    f.server.reply(Reply::Text("Asked.".into()));
    f.drive(&chat).await;
    // Until it has failed and sleeps. If that takes longer, the test only takes longer too.
    tokio::time::sleep(Duration::from_millis(200)).await;
    f.server.reply(Reply::Text("Whole again.".into()));
    f.server.reply(Reply::Text("Fine.".into()));
    sqlx::query("DROP TRIGGER broken").execute(&f.store.pool).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(5)).await;
    tokio::time::resume();
    assert_eq!(f.ended(broken).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_worker_with_a_start_time_starts_then() {
    let f = engine().await;
    let chat = f.send("go").await;
    let at = OffsetDateTime::now_utc() + Duration::from_millis(1200);
    let worker = add(&f.store.store, NewWorker { not_before: Some(at), ..asked(chat.id, "Dig") }).await;
    answer(&f, &chat).await;
    f.server.reply(Reply::Text("Moss.".into()));
    f.server.reply(Reply::Text("It is moss.".into()));

    let _service = resumed(&f).await;

    f.once(worker, |status| status != RunStatus::Held).await;
    let released = OffsetDateTime::now_utc();
    assert!(released >= at, "{released} {at}");
    assert!(released - at < Duration::from_secs(10), "it does not wait for the next look at the clock");
    assert_eq!(f.last(&f.reported().await).await.content, "It is moss.");
}

/// How often the chat was told of its workers until nothing more came.
async fn told(f: &mut Fixture) -> usize {
    let (mut count, mut quiet, start) = (0, 0, Instant::now());
    while count == 0 || quiet < 10 {
        assert!(start.elapsed() < Duration::from_secs(10), "nobody was told");
        let envelopes = f.envelopes();
        let told: Vec<_> = envelopes.iter().filter(|e| matches!(e.event, Event::Background)).collect();
        assert!(told.iter().all(|e| e.thread == f.thread), "{told:?}");
        quiet = if envelopes.is_empty() { quiet + 1 } else { 0 };
        count += told.len();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    count
}

#[tokio::test]
async fn the_chat_is_told_whenever_its_workers_change() {
    let mut f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (service, alice) = (resumed(&f).await, f.user().await);
    let chat = f.send("go").await;
    let lead = add(&f.store.store, asked(chat.id, "Lead")).await;
    told(&mut f).await;

    let go = CancellationToken::new();
    f.server.reply(Reply::Once(go.clone(), "I wait.".into()));
    f.store.store.hand_over(chat.id).await.unwrap();
    f.once(lead, |status| status == RunStatus::Running).await;
    assert!(told(&mut f).await <= 3, "once for each change at most");

    let child = add(&f.store.store, asked(lead, "Write")).await;
    told(&mut f).await;

    f.server.reply(write("a.txt"));
    go.cancel();
    let step = f.waiting_step(child).await;
    told(&mut f).await;

    f.server.reply(Reply::Text("Not written.".into()));
    f.server.reply(Reply::Text("It was not to be.".into()));
    service.decide(&alice, step, false).await.unwrap();
    assert_eq!(f.ended(lead).await.status, RunStatus::Done);
    told(&mut f).await;
}

#[tokio::test]
async fn a_chat_without_open_workers_is_told_nothing_of_them() {
    let mut f = engine().await;
    let (service, alice) = (resumed(&f).await, f.user().await);
    f.server.reply(Reply::Text("Hello.".into()));

    let run = run_id(service.send(&alice, f.thread, "Hi", None).await.unwrap());
    f.ended(run).await;
    f.store.store.nudge();
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(!f.events().iter().any(|event| matches!(event, Event::Background)));
}

#[tokio::test]
async fn pages_and_clients_go_on_although_they_are_told_of_workers() {
    let (mut a, server, token) = api_app().await;
    a.sign_in("alice").await;
    let thread = thread(&a, &token, "a").await;
    let alice = oc_kit::identity::users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let store = Store::new(a.st.pool.clone());
    let chat = store.enqueue(thread, message("go")).await.unwrap().id;
    add(&store, asked(chat, "Dig")).await;
    // Whether the chat or the worker asks first.
    let go = CancellationToken::new();
    server.reply(Reply::Once(go.clone(), "I have asked.".into()));
    server.reply(Reply::Once(go.clone(), "I have asked.".into()));
    server.reply(Reply::Text("It is moss.".into()));
    let mut events = a.st.service.events(&alice, thread).await.unwrap();
    let mut client = Stream::open(&a, &token, thread).await;
    let mut page = Stream::read(a.get(&format!("/threads/{thread}/live")).await);

    a.st.service.resume().await.unwrap();

    let heard = async { while !matches!(events.recv().await.unwrap().event, Event::Background) {} };
    tokio::time::timeout(Duration::from_secs(10), heard).await.expect("nobody was told");
    go.cancel();
    let names: Vec<String> = client.until_ended().await.into_iter().map(|(name, _)| name).collect();
    assert!(names.contains(&"reply".to_owned()) && names.contains(&"background".to_owned()), "{names:?}");
    loop {
        let (name, data) = page.next().await.expect("the page was cut off");
        if name == "say" && data == "Kuang: I have asked." {
            break;
        }
    }
}

#[tokio::test]
async fn a_keeper_can_be_stopped_twice() {
    let f = engine().await;
    let runner = Runner::start(f.engine.clone(), Vec::new());
    let keeper = Keeper::start(KeeperParts {
        store: f.store.store.clone(),
        engine: f.engine.clone(),
        settings: Arc::new(f.settings.clone()),
        runner,
        open_threads: Vec::new(),
    });
    tokio::join!(keeper.shutdown(), keeper.shutdown());
    keeper.shutdown().await;
}

/// Fails whatever the trigger is for.
async fn refuse(f: &Fixture, name: &str, trigger: &str) {
    let sql = format!("CREATE TRIGGER {name} BEFORE {trigger} BEGIN SELECT RAISE(ABORT, 'full'); END");
    sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&f.store.pool).await.unwrap();
}

async fn allow(f: &Fixture, name: &str) {
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER {name}"))).execute(&f.store.pool).await.unwrap();
}

#[tokio::test]
async fn a_worker_left_behind_by_a_database_failure_is_taken_up_again() {
    let f = engine().await;
    let (chat, [worker]) = chat_with(&f, ["Dig"]).await;
    answer(&f, &chat).await;
    refuse(&f, "no_answers", "INSERT ON messages WHEN NEW.role = 'assistant'").await;
    refuse(&f, "no_ends", "UPDATE ON runs WHEN NEW.ended_at IS NOT NULL").await;
    f.server.reply(Reply::Text("Lost.".into()));
    let _service = resumed(&f).await;
    until(|| f.server.requests().len() == 2).await;
    // Until its thread rests. If that takes longer, the worker is taken up then.
    tokio::time::sleep(Duration::from_millis(200)).await;
    allow(&f, "no_answers").await;
    allow(&f, "no_ends").await;
    f.store.store.nudge();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(status(&f, worker).await, RunStatus::Running);
    f.server.reply(Reply::Text("It broke.".into()));

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();

    let sentence = "An error in Kuang stopped this worker; start another one if its result is still needed.";
    assert_eq!(failed(&f.ended(worker).await), sentence);
    f.reported().await;
    let reports = f.reports().await;
    assert!(reports[0].contains(sentence) && !reports[0].contains("send the message"), "{reports:?}");
}

#[tokio::test]
async fn a_report_left_behind_in_a_chat_by_a_database_failure_is_taken_up_again() {
    let f = engine().await;
    let (chat, [worker]) = chat_with(&f, ["Dig"]).await;
    answer(&f, &chat).await;
    f.server.reply(Reply::Text("It is dug.".into()));
    refuse(&f, "no_starts", "UPDATE ON runs WHEN NEW.kind = 'chat' AND NEW.status IN ('running', 'failed')").await;
    let _service = resumed(&f).await;
    f.ended(worker).await;
    let report = loop {
        if let Some(run) = f.store.store.next_run(f.thread).await.unwrap() {
            break run.id;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    // Until its thread rests.
    tokio::time::sleep(Duration::from_millis(200)).await;
    allow(&f, "no_starts").await;
    f.store.store.nudge();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(status(&f, report).await, RunStatus::Queued);
    f.server.reply(Reply::Text("Your bed is dug.".into()));

    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(60)).await;
    tokio::time::resume();

    let report = f.ended(report).await;
    assert_eq!(report.status, RunStatus::Done);
    assert_eq!(f.last(&report).await.content, "Your bed is dug.");
}

#[tokio::test]
async fn looking_for_workers_left_behind_does_not_disturb_the_others() {
    let mut f = engine_with(|s| s.workers.parallel = 1).await;
    let (chat, workers) = chat_with(&f, ["a", "b"]).await;
    joined(&f, &chat, &workers).await;
    answer(&f, &chat).await;
    let go = CancellationToken::new();
    f.server.reply(Reply::Once(go.clone(), "One.".into()));
    for text in ["Two.", "One and two.", "Both are done."] {
        f.server.reply(Reply::Text(text.into()));
    }
    let _service = resumed(&f).await;
    until(|| f.server.requests().len() == 2).await;

    for _ in 0..3 {
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::time::resume();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(f.server.requests().len(), 2);
    go.cancel();

    assert_eq!(f.last(&f.reported().await).await.content, "Both are done.");
    assert_eq!(f.server.requests().len(), 5);
    let ended: Vec<i64> =
        f.envelopes().iter().filter(|e| matches!(e.event, Event::Ended { .. })).map(|e| e.run).collect();
    assert!(workers.iter().all(|run| ended.iter().filter(|ended| *ended == run).count() == 1), "{ended:?}");
}

#[tokio::test]
async fn workers_cancelled_before_the_start_begin_no_other_step() {
    let mut f = engine_with(|s| s.workers.parallel = 32).await;
    let (chat, leads) = chat_with(&f, ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]).await;
    let mut workers = leads.to_vec();
    for lead in leads {
        workers.push(add(&f.store.store, asked(lead, "Look")).await);
    }
    answer(&f, &chat).await;
    let settle = || f.store.store.settle(OffsetDateTime::now_utc(), &WorkerTexts);
    settle().await.unwrap();
    for lead in leads {
        f.server.reply(Reply::Text("I wait for it.".into()));
        assert_eq!(f.drive(&f.store.store.run(lead).await.unwrap()).await.status, RunStatus::Waiting);
    }
    settle().await.unwrap();
    // Of those that they have started, nobody says so.
    for lead in leads {
        f.store.store.cancel_workers(f.thread, Which::One(lead)).await.unwrap();
    }
    f.envelopes();

    let _service = f.restarted().await;

    for run in workers {
        assert_eq!(f.ended(run).await.status, RunStatus::Cancelled);
    }
    let begun: Vec<i64> = f.envelopes().iter().filter(|e| matches!(e.event, Event::Started)).map(|e| e.run).collect();
    assert_eq!(begun, Vec::<i64>::new());
    assert_eq!(f.server.requests().len(), 11);
}

#[tokio::test]
async fn one_that_cannot_be_ended_before_the_start_does_not_let_the_other_cancelled_ones_begin() {
    let mut f = engine_with(|s| s.workers.parallel = 32).await;
    let names = ["1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13", "14", "15", "16"];
    let (chat, workers) = chat_with(&f, names).await;
    answer(&f, &chat).await;
    f.store.store.settle(OffsetDateTime::now_utc(), &WorkerTexts).await.unwrap();
    f.store.store.cancel_workers(f.thread, Which::All).await.unwrap();
    let broken = workers[0];
    let trigger = format!(
        "CREATE TRIGGER broken BEFORE UPDATE ON runs WHEN new.status = 'cancelled' AND old.id = {broken}
         BEGIN SELECT RAISE(ABORT, 'broken'); END"
    );
    sqlx::query(sqlx::AssertSqlSafe(trigger)).execute(&f.store.pool).await.unwrap();
    f.envelopes();

    let _service = f.restarted().await;

    for run in &workers[1..] {
        assert_eq!(f.ended(*run).await.status, RunStatus::Cancelled);
    }
    let begun = f.envelopes().iter().filter(|e| matches!(e.event, Event::Started) && e.run != broken).count();
    assert_eq!(begun, 0);
}

#[tokio::test]
async fn a_running_worker_is_stopped_with_the_one_that_started_it() {
    let f = engine().await;
    let (chat, [lead]) = chat_with(&f, ["Lead"]).await;
    let child = add(&f.store.store, asked(lead, "Look")).await;
    answer(&f, &chat).await;
    // Whichever of the two asks first.
    let go = CancellationToken::new();
    f.server.reply(Reply::Once(go.clone(), "Never read.".into()));
    f.server.reply(Reply::Once(go.clone(), "Never read.".into()));
    let _service = resumed(&f).await;
    until(|| f.server.requests().len() == 3).await;
    assert_eq!((status(&f, lead).await, status(&f, child).await), (RunStatus::Running, RunStatus::Running));

    f.store.store.cancel_workers(f.thread, Which::One(lead)).await.unwrap();

    for run in [lead, child] {
        assert_eq!(f.ended(run).await.status, RunStatus::Cancelled);
    }
    let start = Instant::now();
    while !f.store.store.standings().await.unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10), "a workflow is still open");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(f.server.requests().len(), 3);
    assert!(f.reports().await.is_empty(), "nothing is left to report");
}

/// Due once at this time, and asked for two hours ago.
async fn add_task(f: &Fixture, due: OffsetDateTime, mode: TaskMode) {
    let task = NewTask {
        thread: f.thread,
        content: "Water the moss".into(),
        schedule: Some(Schedule::Once { at: due }),
        mode,
        prompt: (mode != TaskMode::Reminder).then(|| "Look at the moss".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    let asked = OffsetDateTime::now_utc() - Duration::from_secs(7200);
    f.store.store.add_task(task, asked, &f.settings.timezone).await.unwrap();
}

#[tokio::test]
async fn a_task_goes_off_while_the_server_is_running() {
    let mut f = engine().await;
    let service = resumed(&f).await;
    // Until it has looked and rests, so that only the new task can wake it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    f.envelopes();
    add_task(&f, OffsetDateTime::now_utc() + Duration::from_secs(1), TaskMode::Reminder).await;

    let mut told = Vec::new();
    let start = Instant::now();
    while !told.iter().any(|event| matches!(event, Event::Ended { .. })) {
        assert!(start.elapsed() < Duration::from_secs(10), "it did not go off: {told:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
        told.extend(f.events());
    }

    told.retain(|event| !matches!(event, Event::Background));
    let [Event::Reply { markdown, .. }, Event::Ended { status: RunStatus::Done, error: None }] = &told[..] else {
        panic!("{told:?}")
    };
    assert_eq!(markdown, "Reminder: Water the moss");
    assert!(f.server.requests().is_empty());

    f.server.reply(Reply::Text("Good.".into()));
    let run = run_id(service.send(&f.user().await, f.thread, "I have.", None).await.unwrap());
    assert_eq!(f.ended(run).await.status, RunStatus::Done);
    let requests = f.server.requests();
    let messages = requests[0]["messages"].as_array().unwrap();
    // Some chat templates take nothing else than turns that alternate and begin with the user.
    let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "user"]);
    assert_eq!(said(&requests[0])[1..], ["Reminder: Water the moss", "I have."]);
}

#[tokio::test]
async fn a_task_missed_while_the_server_was_off_fires_at_its_start() {
    let mut f = engine().await;
    add_task(&f, OffsetDateTime::now_utc() - Duration::from_secs(3600), TaskMode::Reminder).await;
    add_task(&f, OffsetDateTime::now_utc() - Duration::from_secs(3600), TaskMode::AutonomousNotify).await;
    f.server.reply(Reply::Text("The moss is dry.".into()));
    f.server.reply(Reply::Text("Water it, it is dry.".into()));

    let _service = f.restarted().await;

    let report = f.reported().await;
    assert_eq!(f.last(&report).await.content, "Water it, it is dry.");
    assert_eq!(said(&f.server.requests()[0]), ["Look at the moss"]);
    let seen = f.store.store.visible_messages(f.thread, 0, 100).await.unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].content.starts_with("Reminder, due at ") && seen[0].content.ends_with(": Water the moss"));
}

#[tokio::test]
async fn a_run_that_ended_just_before_the_server_stopped_does_not_keep_its_task_from_firing() {
    let mut f = engine().await;
    let now = OffsetDateTime::now_utc();
    let ago = |minutes: u64| now - Duration::from_secs(60 * minutes);
    let task = NewTask {
        thread: f.thread,
        content: "Water the moss".into(),
        schedule: Some(Schedule::Interval { seconds: 3600, window: None }),
        mode: TaskMode::AutonomousSilent,
        prompt: Some("Look at the moss".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    let store = f.store.store.clone();
    store.add_task(task, ago(150), "UTC").await.unwrap();
    store.fire_due(ago(90), &f.settings).await.unwrap();
    let first = store.settle(ago(90), &WorkerTexts).await.unwrap().queued.remove(0);
    f.server.reply(Reply::Text("The moss is dry.".into()));
    f.drive(&first).await;
    f.server.reply(Reply::Text("It is wet.".into()));

    let _service = f.restarted().await;

    until(|| f.server.requests().len() == 2).await;
    let requests = f.server.requests();
    assert!(said(&requests[1])[0].ends_with("Last result: The moss is dry."), "{:?}", said(&requests[1]));
}

#[tokio::test]
async fn a_start_with_another_time_zone_moves_the_tasks() {
    let mut f = engine().await;
    let schedule = Schedule::Daily { at: "12:00".parse().unwrap() };
    let task = NewTask {
        thread: f.thread,
        content: "Water the moss".into(),
        schedule: Some(schedule.clone()),
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    let now = OffsetDateTime::now_utc();
    f.store.store.add_task(task, now, "UTC").await.unwrap();
    f.settings.timezone = "Pacific/Honolulu".into();

    let _service = f.restarted().await;

    let start = Instant::now();
    while f.store.store.next_due().await.unwrap() != schedule.next(OffsetDateTime::now_utc(), now, "Pacific/Honolulu") {
        assert!(start.elapsed() < Duration::from_secs(10), "it was not moved");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(f.store.store.visible_messages(f.thread, 0, 100).await.unwrap().is_empty());
}
