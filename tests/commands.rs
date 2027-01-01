#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeSet;
use std::time::Duration;

use kuang::Error;
use kuang::background::schedule::Schedule;
use kuang::config::Permission;
use kuang::engine::prompt::WorkerTexts;
use kuang::store::{
    Asker, NewMessage, NewTask, NewWorker, Origin, Parent, RunStatus, Spawned, StepKind, StepStatus, TaskMode,
    TaskStatus, Verdict,
};
use oc_kit::OcError;
use serde_json::json;
use support::engine::{Fixture, calls, engine, engine_with, reply, run_id, until};
use support::model_server::Reply;
use time::OffsetDateTime;

const OWNER_ONLY: &str = "This command is for the owner only.";

async fn say(f: &Fixture, text: &str) -> String {
    reply(f.service().send(&f.user().await, f.thread, text, None).await.unwrap())
}

fn worker(parent: Parent, objective: &str) -> NewWorker {
    NewWorker {
        parent,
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

async fn spawn(f: &Fixture, worker: NewWorker) -> i64 {
    let Spawned::New(run) = f.store.store.spawn(worker).await.unwrap() else { panic!("spawned before") };
    run
}

fn asked_by(run: i64, objective: &str) -> Parent {
    Parent::Call { run, message: 1, call: objective.into() }
}

async fn settle(f: &Fixture) {
    f.store.store.settle(OffsetDateTime::now_utc(), &WorkerTexts::default()).await.unwrap();
}

/// Workers that an answer has started and that nothing works on yet.
async fn workers<const N: usize>(f: &Fixture, objectives: [&str; N]) -> [i64; N] {
    let chat = f.send("go").await;
    let mut workers = [0; N];
    for (number, objective) in workers.iter_mut().zip(objectives) {
        *number = spawn(f, worker(asked_by(chat.id, objective), objective)).await;
    }
    f.server.reply(Reply::Text("They are at it.".into()));
    f.drive(&chat).await;
    settle(f).await;
    workers
}

async fn task_in(f: &Fixture, thread: i64, content: &str, mode: TaskMode) -> i64 {
    let task = NewTask {
        thread,
        content: content.into(),
        schedule: Some(Schedule::Daily { at: "09:00".parse().unwrap() }),
        mode,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    let kuang::store::Added::New(id) = f.store.store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap()
    else {
        panic!("added before")
    };
    id
}

/// Until the keeper has settled every workflow.
async fn closed_workflows(f: &Fixture) {
    let start = std::time::Instant::now();
    let open = "SELECT COUNT(*) FROM workflows WHERE status = 'open'";
    while sqlx::query_scalar::<_, i64>(open).fetch_one(&f.store.pool).await.unwrap() > 0 {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn status(f: &Fixture, run: i64) -> RunStatus {
    f.store.store.run(run).await.unwrap().status
}

#[tokio::test]
async fn new_starts_empty_and_greets() {
    let f = engine().await;
    let (service, alice) = (f.service(), f.user().await);
    f.server.reply(Reply::Text("Noted.".into()));
    let old = run_id(service.send(&alice, f.thread, "My cat is called Tom.", None).await.unwrap());
    f.ended(old).await;
    sqlx::query("INSERT INTO summaries (thread_id, content, outside, created_at) VALUES (?, 'A dog, Rex.', 1, '')")
        .bind(f.thread)
        .execute(&f.store.pool)
        .await
        .unwrap();
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let slow = run_id(service.send(&alice, f.thread, "What else?", None).await.unwrap());
    let queued = run_id(service.send(&alice, f.thread, "And then?", None).await.unwrap());
    until(|| f.server.requests().len() == 2).await;

    f.server.reply(Reply::Text("Kuang is ready.".into()));
    let greeting = run_id(service.send(&alice, f.thread, "/new", None).await.unwrap());

    let run = f.ended(greeting).await;
    assert_eq!(run.status, RunStatus::Done);
    assert!(!run.outside);
    for cancelled in [slow, queued] {
        assert_eq!(f.store.store.run(cancelled).await.unwrap().status, RunStatus::Cancelled);
    }
    let requests = f.server.requests();
    assert_eq!(requests.len(), 3);
    let sent = requests[2]["messages"].as_array().unwrap();
    assert_eq!(sent.len(), 2);
    assert!(!sent[0].to_string().contains("Rex"));
    assert!(sent[1]["content"].as_str().unwrap().starts_with("[SYSTEM EVENT] New conversation started."));
    let now = f.store.store.thread_context(f.thread).await.unwrap();
    let shown: Vec<_> = now.messages.iter().filter(|m| !m.hidden).map(|m| m.content.as_str()).collect();
    assert_eq!(shown, ["Kuang is ready."]);
    assert!(now.summary.is_none());
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE archived_at IS NOT NULL")
        .fetch_one(&f.store.pool)
        .await
        .unwrap();
    assert_eq!(kept, 4);
}

#[tokio::test]
async fn good_and_bad_set_the_verdict_of_the_last_run() {
    let f = engine().await;
    let (service, alice) = (f.service(), f.user().await);
    let say = async |text| reply(service.send(&alice, f.thread, text, None).await.unwrap());
    assert_eq!(say("/good").await, "There is no finished answer to rate yet.");
    let mut runs = Vec::new();
    for text in ["one", "two"] {
        f.server.reply(Reply::Text("Yes.".into()));
        runs.push(run_id(service.send(&alice, f.thread, text, None).await.unwrap()));
        f.ended(runs[runs.len() - 1]).await;
    }
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    runs.push(run_id(service.send(&alice, f.thread, "three", None).await.unwrap()));
    // Stopped before it began, so there is nothing in it to rate.
    let queued = run_id(service.send(&alice, f.thread, "four", None).await.unwrap());
    service.cancel(&alice, queued).await.unwrap();
    runs.push(queued);
    let verdicts = async || {
        let mut verdicts = Vec::new();
        for run in &runs {
            verdicts.push(f.store.store.run(*run).await.unwrap().verdict);
        }
        verdicts
    };

    assert_eq!(say("/good").await, "Noted: the last answer was right.");
    assert_eq!(verdicts().await, [Verdict::Unknown, Verdict::Met, Verdict::Unknown, Verdict::Unknown]);

    assert_eq!(say("/bad").await, "Noted: the last answer was wrong.");
    assert_eq!(verdicts().await, [Verdict::Unknown, Verdict::NotMet, Verdict::Unknown, Verdict::Unknown]);
}

/// The chat answer before it can be a day old and fine.
#[tokio::test]
async fn good_and_bad_after_a_report_are_about_it_and_after_a_reminder_about_nothing() {
    const NO_ANSWER: &str = "The last message was no answer but a notice from the system, so there is nothing to rate.";
    let f = engine().await;
    let (service, alice, store) = (f.service(), f.user().await, &f.store.store);
    let say = async |text| reply(service.send(&alice, f.thread, text, None).await.unwrap());
    f.server.reply(Reply::Text("Yes.".into()));
    let chat = run_id(service.send(&alice, f.thread, "one", None).await.unwrap());
    f.ended(chat).await;
    let verdict = async |run: i64| store.run(run).await.unwrap().verdict;

    // The work of a task, of which an answer of its own tells.
    let report = NewMessage { hidden: true, ..f.first("Worker 7 has counted 3 files.") };
    let report = store.enqueue(f.thread, report).await.unwrap();
    sqlx::query("UPDATE runs SET hops = 1 WHERE id = ?").bind(report.id).execute(&f.store.pool).await.unwrap();
    f.server.reply(Reply::Text("There are 3 files.".into()));
    f.drive(&report).await;
    assert_eq!(say("/bad").await, "Noted: the last answer was wrong.");
    assert_eq!((verdict(chat).await, verdict(report.id).await), (Verdict::Unknown, Verdict::NotMet));

    let notice = async || {
        let task = task_in(&f, f.thread, "Water the moss", TaskMode::Reminder).await;
        sqlx::query("UPDATE tasks SET next_at = ? WHERE id = ?")
            .bind(OffsetDateTime::now_utc())
            .bind(task)
            .execute(&f.store.pool)
            .await
            .unwrap();
        let changes = store.fire_due(OffsetDateTime::now_utc(), &f.settings).await.unwrap();
        changes.notices[0].run.id
    };
    let reminder = notice().await;
    for command in ["/good", "/bad"] {
        assert_eq!(say(command).await, NO_ANSWER);
    }
    assert_eq!((verdict(reminder).await, verdict(report.id).await), (Verdict::Unknown, Verdict::NotMet));

    // One that came while an answer was written is not the last word.
    let run = f.send("two").await;
    let reminder = notice().await;
    f.server.reply(Reply::Text("Two.".into()));
    f.drive(&run).await;
    assert_eq!(say("/good").await, "Noted: the last answer was right.");
    assert_eq!((verdict(run.id).await, verdict(reminder).await), (Verdict::Met, Verdict::Unknown));
    // Nor is it while the next answer has not come, or if that has failed.
    notice().await;
    let run = f.send("three").await;
    f.server.reply(Reply::Status(400, "broken".into()));
    f.drive(&run).await;
    assert_eq!(say("/bad").await, "Noted: the last answer was wrong.");
    assert_eq!(verdict(run.id).await, Verdict::NotMet);
}

#[tokio::test]
async fn a_path_at_the_start_is_not_a_command() {
    let f = engine().await;
    let (service, alice) = (f.service(), f.user().await);
    f.server.reply(Reply::Text("Then fill it.".into()));

    let run = run_id(service.send(&alice, f.thread, "/etc/hosts is empty", None).await.unwrap());

    let run = f.ended(run).await;
    assert_eq!(run.status, RunStatus::Done);
    assert_eq!(f.messages(&run).await[0].content, "/etc/hosts is empty");
    let answer = reply(service.send(&alice, f.thread, "/etc is empty", None).await.unwrap());
    assert_eq!(answer, "Unknown command. /commands lists them.");
    assert_eq!(f.server.requests().len(), 1);
}

#[tokio::test]
async fn only_the_owner_can_approve_a_call() {
    let f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (service, alice, guest) = (f.service(), f.user().await, f.user_named("guest").await);
    let write = json!({"path": "a.txt", "content": "hello"});
    f.server.reply(calls(&[("write_file", write.clone())]));
    f.server.reply(Reply::Text("Written.".into()));
    let run = run_id(service.send(&alice, f.thread, "write it", None).await.unwrap());
    let step = f.waiting_step(run).await;

    let refused = service.decide(&guest, step, true).await;
    assert!(matches!(refused, Err(Error::Kit(OcError::NotFound))), "{refused:?}");
    assert_eq!(f.store.store.open_steps(run).await.unwrap()[0].status, StepStatus::Waiting);

    // Also not a call in a thread of their own.
    let theirs = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let own = f.store.store.enqueue(theirs, f.first("go")).await.unwrap().id;
    let begun = f.store.store.begin_step(own, StepKind::Tool, StepStatus::Waiting, "write_file", None, &write).await;
    let refused = service.decide(&guest, begun.unwrap().id, true).await;
    assert!(matches!(refused, Err(Error::Kit(OcError::Forbidden))), "{refused:?}");
    assert!(!f.place.workspace.join("a.txt").exists());

    service.decide(&alice, step, true).await.unwrap();

    assert_eq!(f.ended(run).await.status, RunStatus::Done);
    assert_eq!(std::fs::read_to_string(f.place.workspace.join("a.txt")).unwrap(), "hello");
}

#[tokio::test]
async fn tasks_are_listed_and_changed_by_their_number() {
    let f = engine().await;
    assert_eq!(say(&f, "/tasks").await, "There are no active or paused tasks in this thread.");
    let water = task_in(&f, f.thread, "Water the moss", TaskMode::Reminder).await;
    let feed = task_in(&f, f.thread, "Feed Tom", TaskMode::Reminder).await;
    let other = f.store.store.thread(f.store.user, Some("b"), Origin::Web).await.unwrap().id;
    task_in(&f, other, "Of another thread", TaskMode::Reminder).await;
    let status = async |id| f.store.store.task(id).await.unwrap().unwrap().status;

    let list = say(&f, "/tasks").await;
    let lines: Vec<_> = list.lines().collect();
    assert_eq!(lines.len(), 2, "{list}");
    assert!(lines[0].starts_with(&format!("Task {water}, active, daily at 09:00, next on ")), "{list}");
    assert!(lines[0].ends_with(": Water the moss") && lines[1].ends_with(": Feed Tom"), "{list}");

    assert_eq!(say(&f, &format!("/tasks pause {water}")).await, format!("Paused task {water}: Water the moss."));
    assert_eq!(status(water).await, TaskStatus::Paused);
    assert_eq!(say(&f, &format!("/tasks pause {water}")).await, format!("Task {water} is paused already."));
    assert!(say(&f, "/tasks").await.contains(&format!("Task {water}, paused, daily at 09:00: Water the moss")));

    sqlx::query("UPDATE tasks SET outside = 1 WHERE id = ?").bind(feed).execute(&f.store.pool).await.unwrap();
    let list = say(&f, "/tasks").await;
    assert!(list.contains(&format!("Task {feed}, active, from outside text, daily at 09:00, next on ")), "{list}");
    assert_eq!(list.matches("outside").count(), 1, "{list}");

    let said = say(&f, &format!("/tasks resume {water}")).await;
    assert!(said.starts_with(&format!("Resumed task {water}: Water the moss, daily at 09:00, next on ")), "{said}");
    assert_eq!(status(water).await, TaskStatus::Active);

    assert_eq!(say(&f, &format!("/Tasks Complete {water}")).await, format!("Completed task {water}: Water the moss."));
    assert_eq!(status(water).await, TaskStatus::Completed);
    assert_eq!(
        say(&f, &format!("/tasks resume {water}")).await,
        format!("Task {water} has been completed; add a new one instead.")
    );

    assert_eq!(say(&f, &format!("/tasks delete {feed}")).await, format!("Deleted task {feed}: Feed Tom."));
    assert_eq!(status(feed).await, TaskStatus::Deleted);
    assert_eq!(say(&f, "/tasks").await, "There are no active or paused tasks in this thread.");
    for gone in [feed, 99] {
        assert_eq!(
            say(&f, &format!("/tasks pause {gone}")).await,
            format!("You have no task {gone}; /tasks lists those of this thread.")
        );
    }
}

#[tokio::test]
async fn a_task_of_someone_else_is_not_found() {
    let f = engine().await;
    let guest = f.user_named("guest").await;
    let theirs = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let task = task_in(&f, theirs, "Theirs", TaskMode::Reminder).await;

    let said = say(&f, &format!("/tasks delete {task}")).await;

    assert_eq!(said, format!("You have no task {task}; /tasks lists those of this thread."));
    assert_eq!(f.store.store.task(task).await.unwrap().unwrap().status, TaskStatus::Active);
}

#[tokio::test]
async fn workers_are_listed_and_cancelled_by_number_or_all_at_once() {
    let f = engine().await;
    assert_eq!(say(&f, "/workers").await, "There are no workers in this conversation.");
    let [one, two, three] = workers(&f, ["Find moss", "Find fern", "Find oak"]).await;

    let list = say(&f, "/workers").await;
    let lines: Vec<_> = list.lines().collect();
    assert_eq!(lines.len(), 3, "{list}");
    assert!(lines[0].starts_with(&format!("Worker {one}, queued, asked for ")), "{list}");
    assert!(lines[0].ends_with(" ago: Find moss"), "{list}");

    assert_eq!(
        say(&f, "/workers cancel 99").await,
        format!("There is no running worker 99; the running ones are {one}, {two}, {three}.")
    );
    assert_eq!(say(&f, &format!("/workers cancel {two}")).await, format!("Cancelled worker {two}."));
    let service = f.service();
    // The runs are ended by the keeper.
    for run in [one, three] {
        assert_eq!(status(&f, run).await, RunStatus::Queued);
    }
    assert_eq!(say(&f, "/Workers cancel ALL").await, format!("Cancelled workers {one}, {two} and {three}."));
    service.resume().await.unwrap();
    for run in [one, two, three] {
        assert_eq!(f.ended(run).await.status, RunStatus::Cancelled);
    }
    assert_eq!(say(&f, "/workers cancel all").await, "There is no running worker.");
    assert_eq!(
        say(&f, &format!("/workers cancel {two}")).await,
        format!("Worker {two} has already ended (cancelled).")
    );
}

#[tokio::test]
async fn a_command_with_a_wrong_part_says_what_it_takes() {
    let f = engine().await;
    let task = task_in(&f, f.thread, "Water the moss", TaskMode::Reminder).await;
    let tasks = "Send /tasks on its own, or with pause, resume, complete or delete and the number of a task, such as \
                 /tasks pause 7.";
    for text in ["/tasks all", "/tasks pause", "/tasks pause moss", "/tasks 1", "/tasks delete 1 2", "/tasks pause -1"]
    {
        assert_eq!(say(&f, text).await, tasks, "{text}");
    }
    let workers =
        "Send /workers on its own, or with cancel and the number of a worker or all, such as /workers cancel 12.";
    for text in ["/workers 12", "/workers cancel", "/workers cancel twelve", "/workers cancel 12 13"] {
        assert_eq!(say(&f, text).await, workers, "{text}");
    }
    assert_eq!(say(&f, "/restart now").await, "Send /restart on its own, without any text after it.");
    assert_eq!(f.store.store.task(task).await.unwrap().unwrap().status, TaskStatus::Active);
}

/// The hidden messages of the chat that are reports.
async fn reports(f: &Fixture) -> Vec<String> {
    f.reports().await.into_iter().filter(|text| text.starts_with("[WORK")).collect()
}

#[tokio::test]
async fn new_ends_the_workers_of_the_conversation_without_a_report() {
    let mut f = engine().await;
    let [done, open] = workers(&f, ["Find moss", "Find fern"]).await;
    // Both in one workflow, so that a report would tell of the one that is done.
    sqlx::query("UPDATE workers SET workflow_id = (SELECT MIN(id) FROM workflows)")
        .execute(&f.store.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM workflows WHERE id NOT IN (SELECT workflow_id FROM workers)")
        .execute(&f.store.pool)
        .await
        .unwrap();
    f.store.store.end_run(done, RunStatus::Done, None).await.unwrap();
    // A task has started a worker of its own, which has started another one.
    let task = task_in(&f, f.thread, "Water the moss", TaskMode::AutonomousNotify).await;
    let of_task = spawn(&f, worker(Parent::Task { task }, "Water it")).await;
    let below = spawn(&f, worker(asked_by(of_task, "Fetch water"), "Fetch water")).await;
    settle(&f).await;
    f.server.reply(Reply::Text("Kuang is ready.".into()));

    // Without a keeper, so the server might as well have been killed right after.
    let greeting = run_id(f.service().send(&f.user().await, f.thread, "/new", None).await.unwrap());
    f.ended(greeting).await;

    let known = f.store.store.known_workers(Asker::Chat(f.thread)).await.unwrap();
    assert_eq!(known.iter().map(|known| known.worker).collect::<Vec<_>>(), [of_task]);
    assert!(say(&f, "/workers").await.starts_with(&format!("Worker {of_task}, ")));
    for text in ["Yes.", "Yes.", "It is watered.", "All is watered."] {
        f.server.reply(Reply::Text(text.into()));
    }
    let _service = f.restarted().await;
    assert_eq!(f.ended(open).await.status, RunStatus::Cancelled);
    assert_eq!(f.ended(of_task).await.status, RunStatus::Done);
    let report = f.reported().await;
    assert_eq!(report.status, RunStatus::Done);
    let told = reports(&f).await;
    assert!(told.len() == 1 && told[0].starts_with(&format!("[WORKER {of_task} DONE]")), "{told:?}");
    assert_eq!(status(&f, below).await, RunStatus::Done);
    assert_eq!(f.store.store.task(task).await.unwrap().unwrap().status, TaskStatus::Active);
}

#[tokio::test]
async fn new_ends_a_worker_that_is_at_work() {
    let f = engine().await;
    f.server.reply(calls(&[("worker_delegation", json!({"objective": "Find moss"}))]));
    f.server.reply(Reply::Text("It is under way.".into()));
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    f.ask("How is the moss?").await;
    let service = f.service();
    service.resume().await.unwrap();
    until(|| f.server.requests().len() == 3).await;
    let worker: i64 = sqlx::query_scalar("SELECT run_id FROM workers").fetch_one(&f.store.pool).await.unwrap();
    assert_eq!(status(&f, worker).await, RunStatus::Running);
    f.server.reply(Reply::Text("Kuang is ready.".into()));

    let greeting = run_id(service.send(&f.user().await, f.thread, "/new", None).await.unwrap());

    assert_eq!(f.ended(greeting).await.status, RunStatus::Done);
    assert_eq!(f.ended(worker).await.status, RunStatus::Cancelled);
    closed_workflows(&f).await;
    assert_eq!(reports(&f).await, Vec::<String>::new());
    assert_eq!(f.server.requests().len(), 4);
}

#[tokio::test]
async fn new_that_does_not_go_through_leaves_the_workers_alone() {
    let mut f = engine().await;
    let [done, open] = workers(&f, ["Find moss", "Find fern"]).await;
    f.store.store.end_run(done, RunStatus::Done, None).await.unwrap();
    // The conversation cannot be put away.
    sqlx::query(
        "CREATE TRIGGER stop BEFORE UPDATE OF archived_at ON messages BEGIN SELECT RAISE(ABORT, 'killed'); END",
    )
    .execute(&f.store.pool)
    .await
    .unwrap();
    assert!(f.service().send(&f.user().await, f.thread, "/new", None).await.is_err());
    sqlx::query("DROP TRIGGER stop").execute(&f.store.pool).await.unwrap();

    let known = f.store.store.known_workers(Asker::Chat(f.thread)).await.unwrap();
    assert_eq!(known.iter().map(|known| known.worker).collect::<BTreeSet<_>>(), BTreeSet::from([done, open]));
    for text in ["It is a fern.", "Both are found."] {
        f.server.reply(Reply::Text(text.into()));
    }
    let _service = f.restarted().await;
    assert_eq!(f.ended(open).await.status, RunStatus::Done);
}

#[tokio::test]
async fn a_worker_that_is_started_while_new_stops_the_answer_goes_too() {
    let mut f = engine().await;
    let chat = f.send("go").await;
    // It comes in once the answer has been cancelled and before the conversation is put away.
    sqlx::query(
        "CREATE TRIGGER late AFTER UPDATE OF status ON runs WHEN NEW.status = 'cancelled' AND NEW.kind = 'chat' BEGIN
           INSERT INTO threads (id, user_id, name, origin, created_at, updated_at)
             SELECT 900, user_id, 'Worker', 'worker', created_at, created_at FROM threads WHERE id = NEW.thread_id;
           INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES (900, 900, 'worker', 'held', NEW.created_at);
           INSERT INTO workflows (id, thread_id, parent_run, created_at) VALUES (900, NEW.thread_id, NEW.id, NEW.created_at);
           INSERT INTO workers (run_id, workflow_id, parent_run, depth, profile, objective, seconds, ready)
             VALUES (900, 900, NEW.id, 1, 'full_worker', 'Late', 300, 1);
         END",
    )
    .execute(&f.store.pool)
    .await
    .unwrap();
    f.server.reply(Reply::Text("Kuang is ready.".into()));

    let greeting = run_id(f.service().send(&f.user().await, f.thread, "/new", None).await.unwrap());

    f.ended(greeting).await;
    assert_eq!(status(&f, chat.id).await, RunStatus::Cancelled);
    let _service = f.restarted().await;
    assert_eq!(f.ended(900).await.status, RunStatus::Cancelled);
    assert!(f.store.store.known_workers(Asker::Chat(f.thread)).await.unwrap().is_empty());
}

#[tokio::test]
async fn restart_is_only_for_a_server_that_systemd_starts_again() {
    let f = engine().await;
    assert_eq!(say(&f, "/restart").await, "Kuang does not run under systemd here, so restart it yourself.");
}

#[tokio::test]
async fn a_second_restart_is_answered_like_the_first() {
    let mut f = engine().await;
    f.supervised = true;
    let (service, alice) = (f.service(), f.user().await);
    for _ in 0..2 {
        let said = reply(service.send(&alice, f.thread, "/restart", None).await.unwrap());
        assert_eq!(said, "Kuang restarts now and is back in a moment.");
        service.restarting().await;
    }
}

#[tokio::test]
async fn a_restart_with_text_after_it_restarts_nothing() {
    let mut f = engine().await;
    f.supervised = true;
    let (service, alice) = (f.service(), f.user().await);
    let said = reply(service.send(&alice, f.thread, "/restart now", None).await.unwrap());
    assert_eq!(said, "Send /restart on its own, without any text after it.");
    assert!(tokio::time::timeout(Duration::from_millis(50), service.restarting()).await.is_err());
}

#[tokio::test]
async fn a_guest_is_told_of_the_commands_that_a_guest_can_use() {
    let f = engine().await;
    let (service, guest) = (f.service(), f.user_named("guest").await);
    let thread = f.store.store.thread(guest.id, None, Origin::Web).await.unwrap().id;
    let of_guest = async |text| reply(service.send(&guest, thread, text, None).await.unwrap());
    let names = |list: String| -> Vec<String> {
        list.lines().map(|line| line.split([':', ' ']).next().unwrap().to_owned()).collect()
    };

    let everyone = ["/new", "/stop", "/compact", "/status", "/good", "/bad"];
    let list = of_guest("/commands").await;
    assert!(!list.contains("lite"), "{list}");
    assert_eq!(names(list), [&everyone[..], &["/set", "/commands"]].concat());
    assert_eq!(
        names(say(&f, "/commands").await),
        [
            &everyone[..],
            &[
                "/allow",
                "/deny",
                "/tasks",
                "/workers",
                "/set",
                "/memory",
                "/loops",
                "/rebuild-index",
                "/restart",
                "/commands"
            ]
        ]
        .concat()
    );
    for text in [
        "/tasks",
        "/tasks pause 1",
        "/tasks nonsense",
        "/workers",
        "/workers cancel all",
        "/restart",
        "/restart now",
        "/allow 1",
        "/allow",
        "/deny nonsense",
        "/loops",
        "/loops now",
    ] {
        assert_eq!(of_guest(text).await, OWNER_ONLY, "{text}");
    }
}

#[tokio::test]
async fn a_call_can_be_allowed_and_denied_by_its_number() {
    let f = engine_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let (service, alice) = (f.service(), f.user().await);
    let say = async |text: String| reply(service.send(&alice, f.thread, &text, None).await.unwrap());
    let usage = |name: &str| format!("Send /{name} with the number of the call, such as /{name} 38.");
    for (name, said, status) in [("allow", "allowed", StepStatus::Done), ("deny", "declined", StepStatus::Failed)] {
        f.server.reply(calls(&[("write_file", json!({"path": format!("{name}.txt"), "content": "hello"}))]));
        let run = run_id(service.send(&alice, f.thread, "Write it.", None).await.unwrap());
        let step = f.waiting_step(run).await;
        for wrong in ["", " x", " -1", " 1 2"] {
            assert_eq!(say(format!("/{name}{wrong}")).await, usage(name));
        }
        assert_eq!(say(format!("/{name} 999")).await, "There is no call 999 that waits for you.");
        let gate = tokio_util::sync::CancellationToken::new();
        f.server.reply(Reply::Once(gate.clone(), "So be it.".into()));
        assert_eq!(say(format!("/{name} {step}")).await, format!("Call {step} is {said}."));
        assert_eq!(say(format!("/{name} {step}")).await, "This call has already been decided.");
        gate.cancel();
        f.ended(run).await;
        assert_eq!(say(format!("/{name} {step}")).await, "This run has already ended.");
        let steps = f.store.store.steps(run).await.unwrap();
        assert_eq!(steps.iter().find(|s| s.id == step).unwrap().status, status);
        assert_eq!(f.place.workspace.join(format!("{name}.txt")).exists(), name == "allow");
    }
}

#[tokio::test]
async fn stop_ends_only_the_run_under_way() {
    let f = engine().await;
    let (service, alice) = (f.service(), f.user().await);
    assert_eq!(say(&f, "/stop").await, "No answer is under way.");
    f.server.reply(Reply::Slow(Duration::from_secs(60)));
    let slow = run_id(service.send(&alice, f.thread, "What else?", None).await.unwrap());
    let next = run_id(service.send(&alice, f.thread, "And then?", None).await.unwrap());
    until(|| f.server.requests().len() == 1).await;
    f.server.reply(Reply::Text("Nothing.".into()));
    let stopped = reply(service.send(&alice, f.thread, "/stop", None).await.unwrap());
    assert_eq!(stopped, "Stopped. One more answer is to come.");
    assert_eq!(f.ended(slow).await.status, RunStatus::Cancelled);
    assert_eq!(f.ended(next).await.status, RunStatus::Done);
}

#[tokio::test]
async fn loops_says_what_each_is_for_and_what_has_to_happen_first() {
    let f = engine().await;
    let said = say(&f, "/loops").await;
    for part in [
        "Memories: Help more often than they mislead.\nNothing measured in the last 28 days.",
        "Judges: Decide as you would.",
        "Left out by chance, to compare:\nMemories: none could be left out in the last 28 days.",
        "Cases: None yet.",
        "Night: There was none yet. The next one begins",
        "Dreaming: Dreaming is off.",
    ] {
        assert!(said.contains(part), "{said}");
    }
    assert!(say(&f, "/loops now").await.contains("on its own"));
}
