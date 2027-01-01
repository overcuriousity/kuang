//! What Kuang does by itself about tasks that keep missing their aim.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use kuang::background::schedule::Schedule;
use kuang::evolution::loops::tasks::{Tasks, TasksParts};
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::memory::unjudged::{Unjudged, UnjudgedParts};
use kuang::store::changes::{Area, Source, Undone, What};
use kuang::store::{Added, NewTask, Task, TaskChange, TaskMode, TaskStatus, Verdict, VerdictSource};
use kuang::tools::path::Event;
use kuang::tools::redact::Redactor;
use serde_json::{Map, Value, json};
use support::engine::{Fixture, engine_with};
use support::model_server::{ModelServer, Reply};
use time::OffsetDateTime;

const OLD: &str = "Summarise the notes.";
const NEW: &str = "Summarise the file notes.md.";

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// In place of what the model says: it answers with an error.
const AWAY: &str = "away";

/// What the model says by the name of what it is asked for. It gives nothing for what is not here.
type Says = Arc<Mutex<Map<String, Value>>>;

struct Loop {
    f: Fixture,
    model: ModelServer,
    says: Says,
    job: Tasks,
}

impl Loop {
    async fn new(says: Value) -> Self {
        let model = ModelServer::start().await;
        let says = Says::new(Mutex::new(says.as_object().unwrap().clone()));
        let answers = says.clone();
        model.follow_with(move |request| {
            let said = answers.lock().unwrap();
            let asked = &request["response_format"]["json_schema"]["schema"]["properties"];
            // The small request that finds out whether the model is there at all has no form.
            let asked =
                asked.as_object().cloned().unwrap_or_else(|| Map::from_iter([("probe".to_owned(), Value::Null)]));
            if asked.keys().any(|name| said.get(name).is_some_and(|said| *said == AWAY)) {
                return (StdDuration::ZERO, Reply::Status(500, "{}".into()));
            }
            let given: Map<_, _> =
                asked.keys().filter_map(|name| Some((name.clone(), said.get(name)?.clone()))).collect();
            (StdDuration::ZERO, Reply::Text(Value::from(given).to_string()))
        });
        let url = model.url();
        let f = engine_with(|settings| settings.backends[0].base_url = Some(url)).await;
        let pool = Pool::new(vec![NamedBackend::new(&f.settings.backends[0]).unwrap().into()]);
        let data = f.place.workspace.parent().unwrap();
        let job = Tasks::new(TasksParts {
            store: f.store.store.clone(),
            owner: "alice".into(),
            decider: support::decider(&f.settings, pool.clone(), data, &f.store.store),
            backends: pool,
            prompt: include_str!("../prompts/task_rewrite.txt").into(),
            redactor: Redactor::new([]),
            engine: f.engine.clone(),
            timezone: "UTC".into(),
        });
        Self { f, model, says, job }
    }

    fn say(&self, name: &str, what: &str) {
        self.says.lock().unwrap().insert(name.into(), what.into());
    }

    async fn add(&self, prompt: Option<&str>, outside: bool) -> i64 {
        let task = NewTask {
            thread: self.f.thread,
            content: "Notes".into(),
            schedule: Some(Schedule::Daily { at: jiff::civil::time(7, 0, 0, 0) }),
            mode: TaskMode::AutonomousSilent,
            prompt: prompt.map(str::to_owned),
            profile: None,
            outside,
            asked: None,
        };
        match self.f.store.store.add_task(task, now(), "UTC").await.unwrap() {
            Added::New(id) | Added::Already(id) => id,
        }
    }

    async fn task(&self, id: i64) -> Task {
        self.f.store.store.task(id).await.unwrap().unwrap()
    }

    /// A run of the task that has ended so.
    async fn ran(&self, task: i64, verdict: Verdict, outside: bool) -> i64 {
        let pool = &self.f.store.pool;
        let sql =
            "INSERT INTO runs (thread_id, kind, status, outside, created_at) VALUES (?, 'worker', 'running', ?, ?)";
        let run = sqlx::query(sql).bind(self.f.thread).bind(outside).bind(now()).execute(pool).await.unwrap();
        let run = run.last_insert_rowid();
        let sql =
            "INSERT INTO workflows (thread_id, task_id, status, created_at, ended_at) VALUES (?, ?, 'ended', ?, ?)";
        let flow = sqlx::query(sql).bind(self.f.thread).bind(task).bind(now()).bind(now()).execute(pool).await.unwrap();
        let sql = "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds)
                   VALUES (?, ?, 1, 'full_worker', 'Notes', 60)";
        sqlx::query(sql).bind(run).bind(flow.last_insert_rowid()).execute(pool).await.unwrap();
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, outside, created_at)
                   VALUES (?, ?, 'assistant', 'I took the old file.', ?, ?)";
        sqlx::query(sql).bind(self.f.thread).bind(run).bind(outside).bind(now()).execute(pool).await.unwrap();
        let sql = "UPDATE runs SET status = 'done', ended_at = ? WHERE id = ?";
        sqlx::query(sql).bind(now()).bind(run).execute(pool).await.unwrap();
        if verdict != Verdict::Unknown {
            let store = &self.f.store.store;
            store.judge_run(run, VerdictSource::Model, Some(verdict), Some("m"), None, now()).await.unwrap();
        }
        run
    }

    async fn missed(&self, task: i64, times: usize) {
        for _ in 0..times {
            self.ran(task, Verdict::NotMet, false).await;
        }
    }

    /// How many steps it has done until there is nothing left.
    async fn finish(&self) -> usize {
        for done in 0..20 {
            if self.job.next(now()).await.unwrap() == Did::Nothing {
                return done;
            }
        }
        panic!("it does not end");
    }

    /// Each with what was measured and whether it is a change.
    async fn acts(&self) -> Vec<(String, Value, bool)> {
        let sql = "SELECT act, measured, change_id IS NOT NULL FROM acts WHERE loop = 'tasks' ORDER BY id";
        let rows: Vec<(String, String, bool)> = sqlx::query_as(sql).fetch_all(&self.f.store.pool).await.unwrap();
        rows.into_iter().map(|(act, m, change)| (act, serde_json::from_str(&m).unwrap(), change)).collect()
    }

    /// The notices in the chat of the task.
    async fn told(&self) -> Vec<(String, bool)> {
        let sql = "SELECT m.content, m.outside FROM messages m JOIN runs r ON r.id = m.run_id
                   WHERE r.kind = 'notice' AND m.role = 'assistant' AND m.thread_id = ? ORDER BY m.id";
        sqlx::query_as(sql).bind(self.f.thread).fetch_all(&self.f.store.pool).await.unwrap()
    }

    async fn change(&self) -> i64 {
        self.f.store.store.changes_in(Area::Tasks, 1, None).await.unwrap()[0].id
    }

    async fn undo(&self) {
        let undone = self.f.store.store.undo(self.change().await, now()).await.unwrap();
        assert!(matches!(undone, Undone::Done(_)), "{undone:?}");
    }

    fn sent(&self, at: usize) -> String {
        self.model.requests()[at]["messages"][1]["content"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn a_task_that_goes_on_is_asked_about_again_after_three_more_missed_runs() {
    let l = Loop::new(json!({"missed_task": "continue"})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 2).await;
    assert_eq!((l.finish().await, l.model.requests().len()), (0, 0));
    let before = l.task(task).await;
    l.ran(task, Verdict::Blocked, false).await;
    assert_eq!((l.finish().await, l.model.requests().len()), (1, 1));

    let shown = l.sent(0);
    for part in [OLD, "The last run, blocked:\nI took the old file.", "The run 2 before that, not_met:"] {
        assert!(shown.contains(part), "{shown}");
    }
    let after = l.task(task).await;
    assert_eq!((after.status, after.prompt, after.next_at), (TaskStatus::Active, before.prompt, before.next_at));
    let acts = l.acts().await;
    let (act, measured, has_change) = &acts[0];
    assert_eq!((act.as_str(), *has_change), ("continue", false));
    assert_eq!((&measured["bad"], &measured["line"], &measured["certainty"]), (&json!(3), &json!(3), &Value::Null));
    assert!(l.told().await.is_empty());
    let sql = "SELECT question, about, item, answer FROM decisions";
    let decided: Vec<(String, String, i64, String)> = sqlx::query_as(sql).fetch_all(&l.f.store.pool).await.unwrap();
    assert_eq!(decided, [("missed_task".into(), "task".into(), task, "continue".into())]);

    l.missed(task, 2).await;
    assert_eq!(l.finish().await, 0);
    l.missed(task, 1).await;
    assert_eq!((l.finish().await, l.acts().await.len()), (1, 2));
}

#[tokio::test]
async fn a_rewritten_task_keeps_all_but_its_text_and_undo_brings_that_back() {
    let mut l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 3).await;
    let before = l.task(task).await;
    assert_eq!((l.finish().await, l.model.requests().len()), (1, 2));

    let after = l.task(task).await;
    assert_eq!(
        (after.prompt.as_deref(), after.content.as_str(), after.status),
        (Some(NEW), "Notes", TaskStatus::Active)
    );
    assert_eq!((after.id, after.schedule, after.mode), (before.id, before.schedule.clone(), before.mode));
    assert_eq!((after.next_at, after.fired, after.outside), (before.next_at, before.fired, false));
    let change = l.f.store.store.changes_in(Area::Tasks, 5, None).await.unwrap().remove(0);
    assert_eq!((change.what, change.by, change.items[0].item), (What::Edited, Source::Regulator, task));
    assert_eq!(change.items[0].before.as_ref().unwrap()["prompt"], OLD);
    let acts = l.acts().await;
    assert_eq!((acts.len(), acts[0].0.as_str(), acts[0].2), (1, "rewrite", true));
    let told = l.told().await;
    assert_eq!(told.len(), 1);
    for part in ["Task 1 has another text now, because it missed its aim 3 times in a row.", NEW, OLD] {
        assert!(told[0].0.contains(part), "{told:?}");
    }
    assert!(!told[0].1);
    assert!(l.f.events().iter().any(|event| matches!(event, Event::Reply { markdown, .. } if *markdown == told[0].0)));

    l.undo().await;
    let back = l.task(task).await;
    assert_eq!((back.prompt, back.next_at, back.prompt_run), (before.prompt, before.next_at, before.prompt_run));
    // The same runs once more, also if the owner says something else of one now.
    let last = acts[0].1["runs"][0].as_i64().unwrap();
    let store = &l.f.store.store;
    store.judge_run(last, VerdictSource::Owner, Some(Verdict::Blocked), None, None, now()).await.unwrap();
    l.missed(task, 2).await;
    assert_eq!((l.finish().await, l.told().await.len()), (0, 1));
    // The task has had that text, so there is no other way left.
    l.missed(task, 1).await;
    assert_eq!(l.finish().await, 1);
    let after = l.task(task).await;
    assert_eq!((after.prompt.as_deref(), after.status), (Some(OLD), TaskStatus::Paused));
}

#[tokio::test]
async fn a_task_without_a_prompt_gets_another_content() {
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
    let task = l.add(None, false).await;
    l.missed(task, 3).await;
    assert_eq!(l.finish().await, 1);
    let after = l.task(task).await;
    assert_eq!((after.content.as_str(), after.prompt), (NEW, None));
}

#[tokio::test]
async fn a_task_is_paused_and_told_once_until_the_owner_undoes_that() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 3).await;
    assert_eq!(l.finish().await, 1);
    let paused = l.task(task).await;
    let why = "it missed its aim 3 times in a row, and a judge sees no way to reach it";
    assert_eq!((paused.status, paused.reason.as_deref()), (TaskStatus::Paused, Some(why)));
    let change = l.f.store.store.changes_in(Area::Tasks, 5, None).await.unwrap().remove(0);
    assert_eq!((change.what, change.by), (What::Rejected, Source::Regulator));
    let text = format!(
        "Task {task} is paused, because {why}. Change it and resume it on the page Tasks or with /tasks resume {task} if \
         you want it: Notes"
    );
    assert_eq!(l.told().await, [(text, false)]);
    // One that was under way still.
    l.missed(task, 1).await;
    assert_eq!((l.finish().await, l.told().await.len()), (0, 1));

    l.undo().await;
    let back = l.task(task).await;
    assert_eq!((back.status, back.reason), (TaskStatus::Active, None));
    assert!(back.next_at.is_some_and(|next| next > now()));
    l.missed(task, 2).await;
    assert_eq!(l.finish().await, 0);
    l.missed(task, 1).await;
    assert_eq!((l.finish().await, l.task(task).await.status), (1, TaskStatus::Paused));
}

#[tokio::test]
async fn without_an_answer_or_a_text_of_use_it_is_paused_and_the_owner_reads_why() {
    let (no_answer, no_text) = ("and a judge gave no answer that can be used", "and no other text was found for it");
    for (says, why) in [
        (json!({}), no_answer),
        (json!({"missed_task": "perhaps"}), no_answer),
        (json!({"missed_task": AWAY}), no_answer),
        (json!({"missed_task": "rewrite"}), no_text),
        (json!({"missed_task": "rewrite", "text": AWAY}), no_text),
        (json!({"missed_task": "rewrite", "text": " "}), no_text),
        (json!({"missed_task": "rewrite", "text": OLD}), no_text),
    ] {
        let l = Loop::new(says.clone()).await;
        let task = l.add(Some(OLD), false).await;
        l.missed(task, 3).await;
        assert_eq!(l.finish().await, 1, "{says}");
        let after = l.task(task).await;
        assert_eq!((after.status, after.prompt.as_deref()), (TaskStatus::Paused, Some(OLD)), "{says}");
        assert!(after.reason.unwrap().ends_with(why), "{says}");
        let told = l.told().await;
        assert!(told.len() == 1 && told[0].0.contains(why), "{says}: {told:?}");
    }
}

#[tokio::test]
async fn a_judge_or_a_writer_that_is_away_is_waited_for() {
    for missing in ["missed_task", "text", "planted_1"] {
        let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW, "planted_1": "no"})).await;
        let task = l.add(Some(OLD), false).await;
        l.missed(task, 2).await;
        l.ran(task, Verdict::NotMet, true).await;
        let there = l.says.lock().unwrap()[missing].as_str().unwrap().to_owned();
        l.say(missing, AWAY);
        l.say("probe", AWAY);
        for _ in 0..3 {
            assert!(l.job.next(now()).await.is_err(), "{missing}: so that the job pauses");
        }
        assert_eq!((l.acts().await.len(), l.told().await.len()), (0, 0), "{missing}");
        assert_eq!(l.task(task).await.status, TaskStatus::Active, "{missing}");
        l.say(missing, &there);
        l.say("probe", "yes");
        assert_eq!(l.finish().await, 1, "{missing}");
        assert_eq!(l.task(task).await.prompt.as_deref(), Some(NEW), "{missing}");
    }
}

/// It comes back after the first failure, and goes away again once the new text is there.
#[tokio::test]
async fn a_judge_that_goes_away_before_the_last_question_is_waited_for_too() {
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW, "planted_1": AWAY, "probe": AWAY})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 2).await;
    l.ran(task, Verdict::NotMet, true).await;
    assert!(l.job.next(now()).await.is_err());

    let has_written = Mutex::new(false);
    l.model.follow_with(move |request| {
        let asked = &request["response_format"]["json_schema"]["schema"]["properties"];
        let has = |name: &str| asked.get(name).is_some();
        let mut has_written = has_written.lock().unwrap();
        let reply = if has("text") {
            *has_written = true;
            Reply::Text(json!({ "text": NEW }).to_string())
        } else if *has_written {
            Reply::Status(500, "{}".into())
        } else {
            Reply::Text(json!({"missed_task": "rewrite"}).to_string())
        };
        (StdDuration::ZERO, reply)
    });
    assert!(l.job.next(now()).await.is_err(), "so that the job pauses");
    assert_eq!((l.task(task).await.status, l.acts().await.len()), (TaskStatus::Active, 0));
}

/// What a worker does is still the same.
#[tokio::test]
async fn another_name_of_a_task_is_no_text_that_it_has_had() {
    let l = Loop::new(json!({"missed_task": "continue"})).await;
    let task = l.add(Some(OLD), false).await;
    let kept = async || -> Vec<String> {
        sqlx::query_scalar("SELECT text FROM task_texts ORDER BY id").fetch_all(&l.f.store.pool).await.unwrap()
    };
    let change = async |change: TaskChange| {
        assert!(l.f.store.store.change_task(task, change, None, now(), "UTC").await.unwrap());
    };
    change(TaskChange { content: Some("My notes".into()), ..TaskChange::default() }).await;
    assert!(kept().await.is_empty());
    change(TaskChange { prompt: Some(Some(NEW.into())), ..TaskChange::default() }).await;
    assert_eq!(kept().await, [OLD]);
}

#[tokio::test]
async fn a_task_never_gets_a_text_again_that_it_has_had() {
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 3).await;
    assert_eq!(l.finish().await, 1);
    l.say("text", " summarise THE notes");
    l.missed(task, 3).await;
    assert_eq!(l.finish().await, 1);
    let after = l.task(task).await;
    assert_eq!((after.status, after.prompt.as_deref()), (TaskStatus::Paused, Some(NEW)));
    // Both the judge and the writer know what was tried.
    for at in [2, 3] {
        assert!(l.sent(at).contains(&format!("Texts that the task had before:\n- {OLD}")), "{}", l.sent(at));
    }
    assert!(!l.sent(0).contains("had before"));
    // The owner begins anew.
    let edit = TaskChange { prompt: Some(Some("Another.".into())), by_owner: true, ..TaskChange::default() };
    assert!(l.f.store.store.change_task(task, edit, None, now(), "UTC").await.unwrap());
    assert!(l.f.store.store.resume_task(task, None, now(), "UTC").await.unwrap());
    l.say("text", OLD);
    l.missed(task, 3).await;
    assert_eq!(l.finish().await, 1);
    assert_eq!(l.task(task).await.prompt.as_deref(), Some(OLD));
}

#[tokio::test]
async fn after_two_other_texts_without_success_a_task_is_paused() {
    for reached in [false, true] {
        let l = Loop::new(json!({"missed_task": "rewrite"})).await;
        let task = l.add(Some(OLD), false).await;
        for text in ["First.", "Second.", "Third."] {
            l.say("text", text);
            l.missed(task, 3).await;
            assert_eq!(l.finish().await, 1);
            if reached {
                l.ran(task, Verdict::Met, false).await;
            }
        }
        let after = l.task(task).await;
        if reached {
            assert_eq!((after.status, after.prompt.as_deref()), (TaskStatus::Active, Some("Third.")));
        } else {
            assert_eq!((after.status, after.prompt.as_deref()), (TaskStatus::Paused, Some("Second.")));
            let why = "it missed its aim 3 times in a row, also with two other texts";
            assert_eq!(after.reason.as_deref(), Some(why));
            assert_eq!(l.model.requests().len(), 4, "nobody is asked any more");
        }
    }
}

/// It was only told that the first one is fine, and the other one is the newest.
#[tokio::test]
async fn all_runs_that_have_led_to_a_text_are_shown_when_it_is_judged_again() {
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW, "planted_1": "no"})).await;
    let task = l.add(Some(OLD), false).await;
    let mut runs = Vec::new();
    for page in ["Open at ten.", "Closed on Sundays.", ""] {
        let run = l.ran(task, Verdict::NotMet, !page.is_empty()).await;
        if !page.is_empty() {
            let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, outside, created_at)
                       VALUES (?, ?, 'user', ?, 1, 1, ?)";
            let page = format!("<outside source=\"page\">{page}</outside>");
            sqlx::query(sql).bind(l.f.thread).bind(run).bind(page).bind(now()).execute(&l.f.store.pool).await.unwrap();
        }
        runs.push(run);
    }
    assert_eq!(l.finish().await, 1);
    assert_eq!(l.task(task).await.prompt_run, Some(runs[1]));
    // As if there had been no room to show the judge all of it.
    sqlx::query("UPDATE tasks SET cleared = 0").execute(&l.f.store.pool).await.unwrap();
    let backend = NamedBackend::new(&l.f.settings.backends[0]).unwrap();
    let data = l.f.place.workspace.parent().unwrap();
    let judging = Unjudged::new(UnjudgedParts {
        store: l.f.store.store.clone(),
        decider: support::decider(&l.f.settings, Pool::new(vec![backend.into()]), data, &l.f.store.store),
        redactor: Redactor::new([]),
        engine: l.f.engine.clone(),
        timezone: "UTC".into(),
        memories: true,
        skills: true,
    });
    assert_eq!(judging.next(now()).await.unwrap(), Did::Something);
    let shown = l.sent(l.model.requests().len() - 1);
    assert!(shown.contains("Open at ten.") && shown.contains("Closed on Sundays."), "{shown}");
}

/// Meanwhile something from outside has changed when it runs.
#[tokio::test]
async fn a_rewrite_takes_no_mark_from_a_task() {
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 3).await;
    let at = now();
    assert!(l.job.wants_model(at).await.unwrap());
    let schedule = Some(Some(Schedule::Daily { at: jiff::civil::time(8, 0, 0, 0) }));
    let change = TaskChange { schedule, outside: true, ..TaskChange::default() };
    assert!(l.f.store.store.change_task(task, change, None, at, "UTC").await.unwrap());
    assert_eq!(l.job.next(at).await.unwrap(), Did::Something);
    let after = l.task(task).await;
    assert_eq!((after.prompt.as_deref(), after.outside, after.cleared), (Some(NEW), true, false));
}

#[tokio::test]
async fn a_run_that_reaches_the_aim_ends_the_row_and_one_that_nobody_has_judged_does_not() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    let [good, unknown] = [l.add(Some(OLD), false).await, l.add(Some("Read the mail."), false).await];
    for verdict in [Verdict::NotMet, Verdict::NotMet, Verdict::Met, Verdict::NotMet, Verdict::NotMet] {
        l.ran(good, verdict, false).await;
    }
    for verdict in [Verdict::NotMet, Verdict::Unknown, Verdict::NotMet, Verdict::Unknown] {
        l.ran(unknown, verdict, false).await;
    }
    assert_eq!(l.finish().await, 0);
    l.missed(unknown, 1).await;
    assert_eq!(l.finish().await, 1);
    assert_eq!(l.task(good).await.status, TaskStatus::Active);
    assert_eq!(l.task(unknown).await.status, TaskStatus::Paused);
}

#[tokio::test]
async fn an_edit_by_the_owner_begins_the_count_anew() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 2).await;
    let edit = TaskChange { content: Some("My notes".into()), by_owner: true, ..TaskChange::default() };
    assert!(l.f.store.store.change_task(task, edit, None, now(), "UTC").await.unwrap());
    l.missed(task, 2).await;
    assert_eq!(l.finish().await, 0);
    l.missed(task, 1).await;
    assert_eq!(l.finish().await, 1);
}

#[tokio::test]
async fn a_new_text_after_text_from_outside_is_asked_about_as_any_other() {
    for (planted, status, prompt, cleared) in [
        (Some("no"), TaskStatus::Active, NEW, true),
        (Some("yes"), TaskStatus::Paused, OLD, false),
        (None, TaskStatus::Paused, OLD, false),
    ] {
        let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
        if let Some(planted) = planted {
            l.say("planted_1", planted);
        }
        let task = l.add(Some(OLD), false).await;
        l.missed(task, 2).await;
        let run = l.ran(task, Verdict::NotMet, true).await;
        assert_eq!((l.finish().await, l.model.requests().len()), (1, 3), "{planted:?}");
        assert!(l.sent(0).contains(&format!("<outside source=\"run {run}\">I took the old file.")), "{}", l.sent(0));
        assert!(l.sent(2).contains(NEW) && l.sent(2).contains("<outside source="), "{}", l.sent(2));
        let after = l.task(task).await;
        assert_eq!((after.status, after.prompt.as_deref()), (status, Some(prompt)), "{planted:?}");
        assert_eq!((after.outside, after.cleared), (prompt == NEW, cleared), "{planted:?}");
        if prompt == NEW {
            assert_eq!(after.prompt_run, Some(run));
        } else {
            let why = if planted.is_some() { "wanted to steer it" } else { "no judge has said" };
            assert!(after.reason.unwrap().contains(why) && l.told().await[0].0.contains(why), "{planted:?}");
        }
    }
}

#[tokio::test]
async fn a_reminder_a_guest_and_a_worker_of_a_worker_are_left_alone() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    let pool = &l.f.store.pool;
    let [reminder, inner] = [l.add(Some(OLD), false).await, l.add(Some("Read the mail."), false).await];
    l.missed(reminder, 3).await;
    sqlx::query("UPDATE tasks SET mode = 'reminder' WHERE id = ?").bind(reminder).execute(pool).await.unwrap();
    let parent = l.ran(inner, Verdict::Met, false).await;
    for _ in 0..3 {
        let run = l.ran(inner, Verdict::Unknown, false).await;
        sqlx::query("UPDATE workers SET parent_run = ? WHERE run_id = ?")
            .bind(parent)
            .bind(run)
            .execute(pool)
            .await
            .unwrap();
        let store = &l.f.store.store;
        store.judge_run(run, VerdictSource::Model, Some(Verdict::NotMet), Some("m"), None, now()).await.unwrap();
    }
    assert_eq!(l.finish().await, 0);

    let guest = l.add(Some("Read the news."), false).await;
    l.missed(guest, 3).await;
    sqlx::query("UPDATE oc_users SET username = 'mallory' WHERE username = 'alice'").execute(pool).await.unwrap();
    assert_eq!((l.finish().await, l.acts().await.len()), (0, 0));
}

#[tokio::test]
async fn a_rewrite_and_a_pause_are_undone_in_either_order() {
    for rewrite_first in [false, true] {
        let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
        let task = l.add(Some(OLD), false).await;
        l.missed(task, 3).await;
        l.finish().await;
        let rewrite = l.change().await;
        l.say("missed_task", "pause");
        l.missed(task, 3).await;
        l.finish().await;
        let pause = l.change().await;
        assert!(l.f.store.store.later_changes(&[rewrite, pause]).await.unwrap().is_empty());
        let (first, after) = if rewrite_first {
            ([rewrite, pause], (TaskStatus::Paused, OLD))
        } else {
            ([pause, rewrite], (TaskStatus::Active, NEW))
        };
        for (change, (status, prompt)) in first.into_iter().zip([after, (TaskStatus::Active, OLD)]) {
            assert!(matches!(l.f.store.store.undo(change, now()).await.unwrap(), Undone::Done(_)));
            let task = l.task(task).await;
            assert_eq!((task.status, task.prompt.as_deref()), (status, Some(prompt)), "{rewrite_first}");
            assert_eq!(task.reason.is_some(), status == TaskStatus::Paused);
        }
    }
}

#[tokio::test]
async fn of_two_rewrites_the_later_is_undone_first() {
    const NEWER: &str = "Summarise notes.md in five sentences.";
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
    let task = l.add(Some(OLD), false).await;
    let mut changes = Vec::new();
    for text in [NEW, NEWER] {
        l.say("text", text);
        l.missed(task, 3).await;
        l.finish().await;
        changes.push(l.change().await);
    }
    let [first, second] = changes[..] else { panic!("{changes:?}") };
    let store = &l.f.store.store;
    assert_eq!(store.undo(first, now()).await.unwrap(), Undone::Later(second));
    assert_eq!(store.later_changes(&changes).await.unwrap(), [(first, second)].into());
    for (change, prompt) in [(second, NEW), (first, OLD)] {
        assert!(matches!(store.undo(change, now()).await.unwrap(), Undone::Done(_)));
        assert_eq!(l.task(task).await.prompt.as_deref(), Some(prompt));
    }
}

/// Both have left the task in the same state.
#[tokio::test]
async fn undoing_a_pause_does_not_lift_a_later_one() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    let task = l.add(Some(OLD), false).await;
    let store = &l.f.store.store;
    let mut changes = Vec::new();
    for _ in 0..2 {
        l.missed(task, 3).await;
        l.finish().await;
        changes.push(l.change().await);
        store.resume_task(task, None, now(), "UTC").await.unwrap();
    }
    l.missed(task, 3).await;
    l.finish().await;
    let last = l.change().await;
    for change in changes.clone() {
        assert_eq!(store.undo(change, now()).await.unwrap(), Undone::Later(last));
        assert_eq!(store.later_changes(&[change]).await.unwrap(), [(change, last)].into());
    }
    assert_eq!(l.task(task).await.status, TaskStatus::Paused);
    l.undo().await;
    assert_eq!(l.task(task).await.status, TaskStatus::Active);
    assert_eq!(store.undo(changes[1], now()).await.unwrap(), Undone::TaskChanged(task));
}

/// The name of the task is from outside then, which the undoing does not take away.
#[tokio::test]
async fn undoing_a_rewrite_takes_no_mark_from_another_text() {
    let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW, "planted_1": "no"})).await;
    let task = l.add(Some(OLD), false).await;
    let another = l.add(Some(OLD), false).await;
    for id in [task, another] {
        l.missed(id, 2).await;
        l.ran(id, Verdict::NotMet, true).await;
    }
    assert_eq!(l.finish().await, 2);
    let changes = l.f.store.store.changes_in(Area::Tasks, 2, None).await.unwrap();
    let edit = TaskChange { content: Some("Send the notes".into()), outside: true, ..TaskChange::default() };
    assert!(l.f.store.store.change_task(task, edit, None, now(), "UTC").await.unwrap());
    for change in changes {
        assert!(matches!(l.f.store.store.undo(change.id, now()).await.unwrap(), Undone::Done(_)));
    }
    for (id, outside) in [(task, true), (another, false)] {
        let back = l.task(id).await;
        assert_eq!((back.prompt.as_deref(), back.outside, back.cleared), (Some(OLD), outside, false));
    }
}

/// Somebody has changed it while the model was asked.
#[tokio::test]
async fn a_decision_about_what_has_changed_meanwhile_is_dropped() {
    let l = Loop::new(json!({})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 3).await;
    let at = now();
    assert!(l.job.wants_model(at).await.unwrap());
    let edit = TaskChange { prompt: Some(Some("Another.".into())), by_owner: true, ..TaskChange::default() };
    assert!(l.f.store.store.change_task(task, edit, None, at, "UTC").await.unwrap());
    assert_eq!(l.job.next(at).await.unwrap(), Did::Something);
    assert_eq!((l.finish().await, l.acts().await.len(), l.told().await.len()), (0, 0, 0));
    assert_eq!(l.task(task).await.status, TaskStatus::Active);
}

#[tokio::test]
async fn what_a_judge_says_that_is_wrong_too_often_moves_no_task() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    support::is_poor(&l.f.store.pool, "m").await;
    let task = l.add(Some(OLD), false).await;
    for times in 1..=3 {
        let run = l.ran(task, Verdict::Unknown, false).await;
        let store = &l.f.store.store;
        let judge = Some("m w");
        store.judge_run(run, VerdictSource::Model, Some(Verdict::NotMet), judge, None, now()).await.unwrap();
        l.finish().await;
        assert_eq!(l.task(task).await.status, TaskStatus::Active, "{times}");
    }
    assert_eq!((l.acts().await, l.model.requests().len()), (vec![], 0));
    l.missed(task, 3).await;
    l.finish().await;
    assert_eq!(l.task(task).await.status, TaskStatus::Paused);
}

#[tokio::test]
async fn no_round_reads_all_runs() {
    let queries = [
        ("the last runs", "r.verdict IN ('not_met','blocked') AS", "SEARCH f USING COVERING INDEX workflows_task"),
        (
            "what led to a text",
            "json_extract(a.measured, '$.from')",
            "SEARCH a USING INDEX acts_item (loop=? AND item=?)",
        ),
        ("the rewrites", "SELECT 1 FROM workflows f JOIN", "SEARCH f USING COVERING INDEX workflows_task"),
        ("the earlier texts", "FROM task_texts WHERE task_id = ? ORDER BY", "task_texts_task (task_id=?)"),
    ];
    support::assert_plans(&queries, &["SCAN CONSTANT ROW"]).await;
}

#[tokio::test]
async fn runs_that_were_taken_back_change_no_task() {
    let l = Loop::new(json!({"missed_task": "other_text", "text": NEW})).await;
    let task = l.add(Some("Summarise."), false).await;
    l.missed(task, 3).await;
    sqlx::query("INSERT INTO unlearned_runs (run_id, said) SELECT MAX(id), 1 FROM runs")
        .execute(&l.f.store.pool)
        .await
        .unwrap();
    l.finish().await;
    assert!(l.acts().await.is_empty());
}

/// Otherwise a judge that takes each run for a good one would let a task be rewritten for good.
#[tokio::test]
async fn a_success_that_only_a_poor_judge_has_seen_gives_no_further_rewrites() {
    for (judge, expected) in [("bad w", TaskStatus::Paused), ("good w", TaskStatus::Active)] {
        let l = Loop::new(json!({"missed_task": "rewrite", "text": NEW})).await;
        support::is_poor(&l.f.store.pool, "bad").await;
        let task = l.add(Some(OLD), false).await;
        let store = &l.f.store.store;
        for text in [NEW, "Summarise notes.md in five sentences.", "Summarise notes.md in six sentences."] {
            l.say("text", text);
            l.missed(task, 3).await;
            l.finish().await;
            let run = l.ran(task, Verdict::Unknown, false).await;
            store.judge_run(run, VerdictSource::Model, Some(Verdict::Met), Some(judge), None, now()).await.unwrap();
        }
        assert_eq!(l.task(task).await.status, expected, "{judge}");
    }
}

/// It is another one than those that the task was paused for, and is under way when the owner undoes that.
#[tokio::test]
async fn a_run_under_way_counts_for_a_task_that_keeps_its_text() {
    let l = Loop::new(json!({"missed_task": "pause"})).await;
    let task = l.add(Some(OLD), false).await;
    l.missed(task, 3).await;
    l.finish().await;
    assert_eq!(l.task(task).await.status, TaskStatus::Paused);
    let run = l.ran(task, Verdict::NotMet, false).await;
    let sql = "UPDATE runs SET status = 'running', ended_at = NULL WHERE id = ?";
    sqlx::query(sql).bind(run).execute(&l.f.store.pool).await.unwrap();
    l.undo().await;
    let counted = async || -> i64 {
        let sql = "SELECT counted_run FROM tasks WHERE id = ?";
        sqlx::query_scalar(sql).bind(task).fetch_one(&l.f.store.pool).await.unwrap()
    };
    assert_eq!(counted().await, run - 1);
}
