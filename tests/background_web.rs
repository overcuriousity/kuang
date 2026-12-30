//! The pages and forms for tasks and workers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Response, StatusCode, header};
use kuang::background::schedule::Schedule;
use kuang::config::{BackendConfig, Permission};
use kuang::store::{
    Added, NewMessage, NewTask, NewWorker, Origin, Parent, Role, RunStatus, Spawned, StepEnd, StepKind, StepStatus,
    Store, TaskFilter, TaskMode, TaskStatus, Usage,
};
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use serde_json::json;
use support::api::Stream;
use support::engine::calls;
use support::model_server::{ModelServer, Reply};
use support::{App, app_with, body};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

/// The owner with a thread, and nothing that works on its workers.
struct Garden {
    a: App,
    store: Store,
    server: ModelServer,
    thread: i64,
}

async fn garden() -> Garden {
    let server = ModelServer::start().await;
    let url = server.url();
    let mut a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.backends.push(BackendConfig { name: "large".into(), ..s.backends[0].clone() });
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    a.sign_in("alice").await;
    let store = Store::new(a.st.pool.clone());
    let thread = store.thread(user(&a, "alice").await, Some("garden"), Origin::Web).await.unwrap().id;
    Garden { a, store, server, thread }
}

async fn user(a: &App, name: &str) -> i64 {
    users::by_username(&a.st.pool, name).await.unwrap().unwrap().id
}

/// Signed in afterwards.
async fn guest(g: &mut Garden) -> i64 {
    let password = Some("pw-eve-12345");
    users::create(&g.a.st.pool, "eve", "Eve", false, password, OffsetDateTime::now_utc()).await.unwrap();
    g.a.sign_in("eve").await;
    let eve = user(&g.a, "eve").await;
    g.store.thread(eve, Some("hall"), Origin::Web).await.unwrap().id
}

fn message(role: Role, text: &str) -> NewMessage {
    NewMessage { role, content: text.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

impl Garden {
    async fn page(&self, uri: &str) -> String {
        let res = self.a.get(uri).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        body(res).await
    }

    async fn chat(&self) -> String {
        self.page(&format!("/threads/{}", self.thread)).await
    }

    /// As a browser without JavaScript does it.
    async fn press(&self, uri: &str, form: &str) -> Response<Body> {
        let form = form.to_owned();
        let r = self.a.req("POST", uri).header(header::ACCEPT, "text/html");
        self.a
            .send(r.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded").body(form.into()).unwrap())
            .await
    }

    async fn task(&self, content: &str, mode: TaskMode) -> i64 {
        let prompt = (mode != TaskMode::Reminder).then(|| "Look at the soil".to_owned());
        let task = NewTask {
            thread: self.thread,
            content: content.into(),
            schedule: Some(Schedule::Daily { at: jiff::civil::time(9, 0, 0, 0) }),
            mode,
            prompt,
            profile: None,
            outside: false,
            asked: None,
        };
        match self.store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap() {
            Added::New(id) | Added::Already(id) => id,
        }
    }

    async fn mark(&self, table: &str, id: i64) {
        let query = sqlx::AssertSqlSafe(format!("UPDATE {table} SET outside = 1 WHERE id = {id}"));
        sqlx::query(query).execute(&self.a.st.pool).await.unwrap();
    }

    async fn status(&self, task: i64) -> TaskStatus {
        self.store.task(task).await.unwrap().unwrap().status
    }

    /// A message in the chat that has been answered, and its run.
    async fn answered(&self, thread: i64, text: &str) -> (i64, i64) {
        let run = self.store.enqueue(thread, message(Role::User, "go")).await.unwrap().id;
        let id = self.say(thread, run, text).await;
        self.store.end_run(run, RunStatus::Done, None).await.unwrap();
        (run, id)
    }

    async fn say(&self, thread: i64, run: i64, text: &str) -> i64 {
        sqlx::query(
            "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, 'assistant', ?, ?)",
        )
        .bind(thread)
        .bind(run)
        .bind(text)
        .bind(OffsetDateTime::now_utc())
        .execute(&self.a.st.pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    async fn worker(&self, parent: i64, objective: &str, needs: &[i64]) -> i64 {
        let worker = NewWorker {
            parent: Parent::Call { run: parent, message: 1, call: objective.into() },
            objective: objective.into(),
            context: None,
            profile: "researcher".into(),
            seconds: 300,
            needs: needs.to_vec(),
            not_before: None,
            run_if_failed: false,
            outside: false,
        };
        let Spawned::New(worker) = self.store.spawn(worker).await.unwrap() else { panic!("spawned before") };
        worker
    }

    /// A run of the chat that is still open, so that workers can be started from it.
    async fn parent(&self) -> i64 {
        self.store.enqueue(self.thread, message(Role::User, "go")).await.unwrap().id
    }

    /// As one that was at work before.
    async fn end(&self, worker: i64, status: RunStatus, error: Option<&str>) {
        self.set(worker, "status = 'running'").await;
        assert!(self.store.end_run(worker, status, error).await.unwrap());
    }

    async fn set(&self, run: i64, change: &str) {
        let query = sqlx::AssertSqlSafe(format!("UPDATE runs SET {change} WHERE id = {run}"));
        sqlx::query(query).execute(&self.a.st.pool).await.unwrap();
    }

    async fn workflow(&self, worker: i64) -> i64 {
        self.store.worker(worker).await.unwrap().unwrap().workflow
    }

    async fn waiting(&self, worker: i64, input: &serde_json::Value) -> i64 {
        self.set(worker, "status = 'waiting'").await;
        let (kind, status) = (StepKind::Tool, StepStatus::Waiting);
        self.store.begin_step(worker, kind, status, "write_file", Some("c"), input).await.unwrap().id
    }

    async fn live(&self) -> (Stream, String) {
        let mut stream = Stream::read(self.a.get(&format!("/threads/{}/live", self.thread)).await);
        let (name, whole) = stream.next().await.unwrap();
        assert_eq!(name, "thread");
        (stream, whole)
    }
}

/// The stream says something at least every 15 seconds, also when nothing happens.
async fn next(stream: &mut Stream) -> (String, String) {
    let next = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
    next.expect("the page is told nothing").unwrap()
}

/// The part of a page from the first of these texts up to the second.
fn between<'a>(page: &'a str, from: &str, to: &str) -> &'a str {
    let start = page.find(from).unwrap_or_else(|| panic!("no {from} in {page}"));
    page[start..].split_once(to).unwrap_or_else(|| panic!("no {to} after {from} in {page}")).0
}

/// The strip of workers.
fn strip(page: &str) -> &str {
    between(page, "id=\"kg-workers\"", "</section>")
}

fn location(res: &Response<Body>) -> &str {
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    res.headers()[header::LOCATION].to_str().unwrap()
}

#[tokio::test]
async fn the_task_page_shows_every_task_under_its_state() {
    let g = garden().await;
    let empty = g.page("/tasks").await;
    assert!(empty.contains("No tasks yet."), "{empty}");

    let active = g.task("Water the beans", TaskMode::AutonomousNotify).await;
    let paused = g.task("Cut the hedge", TaskMode::Reminder).await;
    let done = g.task("Buy seeds", TaskMode::Reminder).await;
    let deleted = g.task("Sweep", TaskMode::Reminder).await;
    g.store.pause_task(paused).await.unwrap();
    g.store.complete_task(done, "They are here.", false).await.unwrap();
    g.store.delete_task(deleted).await.unwrap();
    sqlx::query("UPDATE tasks SET last_result = 'The soil is **dry**.', fired = 3, last_fired_at = ? WHERE id = ?")
        .bind(OffsetDateTime::now_utc())
        .bind(active)
        .execute(&g.a.st.pool)
        .await
        .unwrap();

    g.mark("tasks", paused).await;
    let run = g.store.enqueue(g.thread, message(Role::User, "Add it")).await.unwrap().id;
    let by_call = "UPDATE tasks SET asked_run = ?, asked_message = 1, asked_call = 'c' WHERE id = ?";
    sqlx::query(by_call).bind(run).bind(paused).execute(&g.a.st.pool).await.unwrap();

    let html = g.page("/tasks").await;

    let next = g.store.task(active).await.unwrap().unwrap().next_at.unwrap().date();
    let group = between(&html, "id=\"active\"", "</section>");
    for shown in [
        "Water the beans",
        "daily at 09:00",
        &format!("{next} 09:00"),
        "The soil is <strong>dry</strong>.",
        "Look at the soil",
        "/pause\"",
        "/complete\"",
        "/delete\"",
        &format!("href=\"/threads/{}\"", g.thread),
    ] {
        assert!(group.contains(shown), "no {shown} in {group}");
    }
    assert!(!group.contains("/resume\"") && !group.contains("Cut the hedge"), "{group}");
    assert!(!group.contains("With text from a web page, a file or a command"), "{group}");
    let group = between(&html, "id=\"paused\"", "</section>");
    assert!(group.contains("Cut the hedge") && group.contains("/resume\"") && !group.contains("/pause\""), "{group}");
    assert!(!group.contains("Next") && group.contains("With text from a web page, a file or a command"), "{group}");
    assert!(group.contains(&format!("href=\"/runs/{run}\">Added in run {run}</a>")), "{group}");
    let group = between(&html, "id=\"completed\"", "</section>");
    assert!(group.contains("Buy seeds") && group.contains("They are here.") && !group.contains("/resume\""), "{group}");
    let group = between(&html, "id=\"deleted\"", "</section>");
    assert!(group.contains("Deleted in the last 30 days") && group.contains("Sweep"), "{group}");
    assert_eq!((group.matches("<form").count(), group.matches("/restore\"").count()), (1, 1), "{group}");
    assert_eq!(html.matches("Sweep").count(), 1, "{html}");
}

#[tokio::test]
async fn a_task_is_paused_resumed_completed_and_deleted_with_its_buttons() {
    let g = garden().await;
    let task = g.task("Water the beans", TaskMode::Reminder).await;
    for (action, status, place) in [
        ("pause", TaskStatus::Paused, format!("/tasks#task-{task}")),
        ("resume", TaskStatus::Active, format!("/tasks#task-{task}")),
        ("complete", TaskStatus::Completed, format!("/tasks#task-{task}")),
        ("delete", TaskStatus::Deleted, format!("/tasks?deleted={task}")),
    ] {
        let done = g.press(&format!("/tasks/{task}/{action}"), "").await;
        assert_eq!(location(&done), place, "{action}");
        assert_eq!(g.status(task).await, status, "{action}");
    }
    assert_eq!(g.press(&format!("/tasks/{task}/pause"), "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(g.press("/tasks/999/pause", "").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_task_that_cannot_be_resumed_says_why_where_it_stands() {
    let g = garden().await;
    let task = g.task("Water the beans", TaskMode::Reminder).await;
    g.store.pause_task(task).await.unwrap();
    sqlx::query("UPDATE tasks SET schedule = ? WHERE id = ?")
        .bind(json!({"type": "once", "at": "2020-01-01T00:00:00Z"}).to_string())
        .bind(task)
        .execute(&g.a.st.pool)
        .await
        .unwrap();

    let refused = g.press(&format!("/tasks/{task}/resume"), "").await;

    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body(refused).await;
    let row = between(&html, &format!("id=\"task-{task}\""), "</li>");
    assert!(row.contains("The time of this task has passed; give it a later one."), "{row}");
}

#[tokio::test]
async fn a_deleted_task_is_gone_at_once_and_can_be_brought_back() {
    let mut g = garden().await;
    let task = g.task(&format!("Water <the> beans {}", "x".repeat(200)), TaskMode::Reminder).await;
    let notice = |html: &str| html.contains("Deleted '") || html.contains("Undo");
    assert!(!notice(&g.page("/tasks").await));
    assert!(!notice(&g.page(&format!("/tasks?deleted={task}")).await), "it is not deleted");

    let deleted = g.press(&format!("/tasks/{task}/delete"), "").await;

    let place = location(&deleted).to_owned();
    assert_eq!((place.as_str(), g.status(task).await), (&*format!("/tasks?deleted={task}"), TaskStatus::Deleted));
    let html = g.page(&place).await;
    let undo = between(&html, "data-oc-autohide=\"6000\"", "</form>");
    assert!(undo.contains("Deleted 'Water &#60;the&#62; beans") && undo.contains("Undo"), "{undo}");
    assert!(undo.contains(&format!("action=\"/tasks/{task}/restore\"")) && undo.contains("x…'"), "{undo}");
    assert!(!html.contains("id=\"active\""), "{html}");

    let back = g.press(&format!("/tasks/{task}/restore"), "").await;
    assert_eq!((location(&back), g.status(task).await), (&*format!("/tasks#task-{task}"), TaskStatus::Paused));
    assert!(!notice(&g.page(&place).await));

    // Neither of these is told anything of it.
    g.press(&format!("/tasks/{task}/delete"), "").await;
    assert_eq!(g.a.get("/tasks?deleted=x").await.status(), StatusCode::NOT_FOUND);
    assert!(!notice(&g.page("/tasks?deleted=999").await));
    guest(&mut g).await;
    assert_eq!(g.press(&format!("/tasks/{task}/restore"), "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(g.status(task).await, TaskStatus::Deleted);
}

#[tokio::test]
async fn deleted_tasks_can_be_brought_back_for_thirty_days() {
    let mut g = garden().await;
    let [old, first, last] = [
        g.task("Rake", TaskMode::Reminder).await,
        g.task("Prune", TaskMode::Reminder).await,
        g.task("Sweep", TaskMode::AutonomousNotify).await,
    ];
    // One that was completed long before it was deleted counts from then on.
    g.store.complete_task(first, "It is short.", false).await.unwrap();
    for task in [first, old, last] {
        g.store.delete_task(task).await.unwrap();
    }
    let days_ago = async |task: i64, column: &str, days: i64| {
        let query = sqlx::AssertSqlSafe(format!("UPDATE tasks SET {column} = ? WHERE id = ?"));
        let time = OffsetDateTime::now_utc() - Duration::from_secs(days as u64 * 86_400);
        sqlx::query(query).bind(time).bind(task).execute(&g.a.st.pool).await.unwrap();
    };
    days_ago(old, "deleted_at", 31).await;
    days_ago(first, "deleted_at", 29).await;
    days_ago(first, "ended_at", 90).await;

    let html = g.page("/tasks").await;

    let group = between(&html, "id=\"deleted\"", "</section>");
    assert!(group.find("Sweep").unwrap() < group.find("Prune").unwrap() && !html.contains("Rake"), "{html}");
    assert!(group.contains("Deleted: ") && group.contains("Bring back"), "{group}");
    let back = g.press(&format!("/tasks/{first}/restore"), "").await;
    assert_eq!(location(&back), format!("/tasks#task-{first}"));
    let html = g.page("/tasks").await;
    assert!(between(&html, "id=\"completed\"", "</section>").contains("Prune"), "{html}");
    assert!(!between(&html, "id=\"deleted\"", "</section>").contains("Prune"), "{html}");

    guest(&mut g).await;
    assert_eq!(g.a.get("/tasks").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_task_that_cannot_be_brought_back_says_why() {
    let g = garden().await;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
         INSERT INTO tasks (thread_id, content, mode, created_at) SELECT ?, 'Rest', 'reminder', ? FROM n",
    )
    .bind(g.thread)
    .bind(OffsetDateTime::now_utc())
    .execute(&g.a.st.pool)
    .await
    .unwrap();
    g.press("/tasks/1/delete", "").await;
    g.press("/tasks", &format!("thread={}&content=One+more&execution_mode=reminder", g.thread)).await;

    let refused = g.press("/tasks/1/restore", "").await;

    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body(refused).await;
    assert!(html.contains("There are already 100 active tasks; complete or delete some first."), "{html}");
}

#[tokio::test]
async fn a_task_that_has_ended_meanwhile_is_a_conflict_as_in_the_api() {
    let g = garden().await;
    let task = g.task("Water the beans", TaskMode::Reminder).await;
    g.store.complete_task(task, "It rained.", false).await.unwrap();

    let refused = g.press(&format!("/tasks/{task}/pause"), "").await;

    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let html = body(refused).await;
    let row = between(&html, &format!("id=\"task-{task}\""), "</li>");
    assert!(row.contains("has been completed; add a new one instead."), "{row}");
}

#[tokio::test]
async fn only_the_latest_completed_tasks_are_on_the_first_page() {
    let g = garden().await;
    let open = g.task("Still open", TaskMode::Reminder).await;
    let mut done = Vec::new();
    for n in 0..45 {
        let task = g.task(&format!("Done {n}"), TaskMode::Reminder).await;
        g.store.complete_task(task, "It rained.", false).await.unwrap();
        done.push(task);
    }
    // The order in which they ended counts, and not that in which they were added.
    let deleted = done.pop().unwrap();
    g.store.delete_task(deleted).await.unwrap();
    done.reverse();
    let shown = |html: &str| -> Vec<i64> {
        html.split("<li id=\"task-").skip(1).map(|row| row.split_once('"').unwrap().0.parse().unwrap()).collect()
    };

    let html = g.page("/tasks").await;
    assert_eq!(shown(&html), [&[open], &done[..20], &[deleted]].concat());
    assert!(between(&html, "id=\"completed\"", "</h2>").contains("44"), "{html}");
    assert!(html.contains("href=\"/tasks?page=2\"") && !html.contains("page=0") && !html.contains("page=1\""));
    let html = g.page("/tasks?page=2").await;
    assert_eq!(shown(&html), done[20..40]);
    assert!(html.contains("href=\"/tasks?page=3\"") && html.contains("href=\"/tasks\""), "{html}");
    let html = g.page("/tasks?page=3").await;
    assert_eq!(shown(&html), done[40..]);
    assert!(!html.contains("page=4"), "{html}");
    for nowhere in ["4", "0", "x", "-1", "99999999999999999999", "4000000000"] {
        assert_eq!(g.a.get(&format!("/tasks?page={nowhere}")).await.status(), StatusCode::NOT_FOUND, "{nowhere}");
    }

    // What is said about one that is not on the page is not lost.
    let refused = body(g.press(&format!("/tasks/{}/pause", done[43]), "").await).await;
    assert!(refused.contains("has been completed; add a new one instead."), "{refused}");
}

#[tokio::test]
async fn the_latest_deleted_tasks_are_on_the_first_page_and_the_others_on_pages_of_their_own() {
    let g = garden().await;
    let mut gone = Vec::new();
    for n in 0..45 {
        let task = g.task(&format!("Gone {n}"), TaskMode::Reminder).await;
        g.store.delete_task(task).await.unwrap();
        gone.push(task);
    }
    gone.reverse();
    let shown = |html: &str| -> Vec<i64> {
        html.split("<li id=\"task-").skip(1).map(|row| row.split_once('"').unwrap().0.parse().unwrap()).collect()
    };
    let html = g.page("/tasks").await;
    assert_eq!(shown(&html), gone[..20]);
    let group = between(&html, "id=\"deleted\"", "</section>");
    assert!(between(group, "id=\"deleted\"", "</h2>").contains("45"), "{group}");
    assert!(group.contains("href=\"/tasks?deleted_page=2\"") && !html.contains("href=\"/tasks?page"), "{html}");
    let html = g.page("/tasks?deleted_page=2").await;
    assert_eq!(shown(&html), gone[20..40]);
    assert!(html.contains("href=\"/tasks?deleted_page=3\"") && html.contains("/restore\""), "{html}");
    let html = g.page("/tasks?deleted_page=3").await;
    assert_eq!(shown(&html), gone[40..]);
    assert!(html.contains("href=\"/tasks?deleted_page=2\"") && !html.contains("deleted_page=4"), "{html}");
    assert_eq!(g.a.get("/tasks?deleted_page=4").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn undo_leads_to_the_page_where_a_completed_task_stands() {
    let g = garden().await;
    let mut done = Vec::new();
    for n in 0..41 {
        let task = g.task(&format!("Done {n}"), TaskMode::Reminder).await;
        g.store.complete_task(task, "It rained.", false).await.unwrap();
        done.push(task);
    }
    done.reverse();
    for (at, page) in [(0, "/tasks"), (19, "/tasks"), (20, "/tasks?page=2"), (40, "/tasks?page=3")] {
        let task = done[at];
        g.press(&format!("/tasks/{task}/delete"), "").await;
        let back = g.press(&format!("/tasks/{task}/restore"), "").await;
        assert_eq!(location(&back), format!("{page}#task-{task}"));
        assert!(g.page(page).await.contains(&format!("id=\"task-{task}\"")), "{page}");
    }
}

#[tokio::test]
async fn a_task_that_has_run_says_so_in_words() {
    let g = garden().await;
    let task = g.task("Water the beans", TaskMode::Reminder).await;
    g.store.complete_task(task, "fired", false).await.unwrap();
    let html = g.page("/tasks").await;
    let row = between(&html, &format!("id=\"task-{task}\""), "</li>");
    assert!(row.contains("It was due and has run.") && !row.contains("fired"), "{row}");
}

#[tokio::test]
async fn line_breaks_of_a_form_are_saved_as_everywhere_else() {
    let g = garden().await;
    let fields = format!(
        "thread={}&content=Beans%0D%0Aand+peas&execution_mode=autonomous_notify&ai_prompt=Look%0D%0Aat+them&profile=researcher\
         &schedule_type=daily&at=09%3A00",
        g.thread
    );
    g.press("/tasks", &fields).await;
    let task = only_task(&g).await;
    assert_eq!((task.content.as_str(), task.prompt.as_deref()), ("Beans\nand peas", Some("Look\nat them")));
}

async fn only_task(g: &Garden) -> kuang::store::Task {
    let mut tasks = g.store.tasks_in(g.thread, TaskFilter::All).await.unwrap();
    assert_eq!(tasks.len(), 1);
    tasks.pop().unwrap()
}

#[tokio::test]
async fn a_task_is_added_with_the_fields_of_its_schedule() {
    let g = garden().await;
    let form = g.page("/tasks").await;
    for field in ["content", "schedule_type", "at", "day_of_week", "day_of_month", "every", "unit", "window_start"] {
        assert!(form.contains(&format!("name=\"{field}\"")), "{field}");
    }
    // What was typed for another schedule before is hidden by then, and does not count.
    let fields = format!(
        "thread={}&content=Water+the+beans&schedule_type=weekly&at=07%3A30&day_of_week=tue&day_of_month=40&every=x\
         &unit=hours&window_start=8&window_end=&execution_mode=reminder&ai_prompt=left&profile=researcher",
        g.thread
    );

    let added = g.press("/tasks", &fields).await;

    let task = only_task(&g).await;
    assert_eq!(location(&added), format!("/tasks#task-{}", task.id));
    let at = jiff::civil::time(7, 30, 0, 0);
    assert_eq!(task.schedule, Some(Schedule::Weekly { day: jiff::civil::Weekday::Tuesday, at }));
    assert_eq!((task.content.as_str(), task.mode, task.prompt), ("Water the beans", TaskMode::Reminder, None));
}

#[tokio::test]
async fn an_interval_is_given_in_minutes_hours_or_days() {
    let g = garden().await;
    let fields = format!(
        "thread={}&content=Look&schedule_type=interval&at=&every=2&unit=hours&window_start=08%3A00&window_end=20%3A00\
         &execution_mode=autonomous_notify&ai_prompt=Look+at+the+soil&profile=researcher",
        g.thread
    );
    g.press("/tasks", &fields).await;
    let task = only_task(&g).await;
    let window = Some((jiff::civil::time(8, 0, 0, 0), jiff::civil::time(20, 0, 0, 0)));
    assert_eq!(task.schedule, Some(Schedule::Interval { seconds: 7200, window }));
    assert_eq!((task.prompt.as_deref(), task.profile.as_deref()), (Some("Look at the soil"), Some("researcher")));
}

#[tokio::test]
async fn a_task_that_is_refused_keeps_what_was_typed() {
    let g = garden().await;
    let fields = format!(
        "thread={}&content=Water+%3Cthe%3E+beans&schedule_type=daily&at=25%3A00&execution_mode=autonomous_silent\
         &ai_prompt=Look+%22there%22&profile=researcher",
        g.thread
    );

    let refused = g.press("/tasks", &fields).await;

    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body(refused).await;
    let form = between(&html, "id=\"add-task\"", "</details>");
    for kept in ["Give the time as HH:MM, from 00:00 to 23:59.", "value=\"25:00\"", "value=\"daily\" checked"] {
        assert!(form.contains(kept), "no {kept} in {form}");
    }
    assert!(form.contains("value=\"autonomous_silent\" checked"), "{form}");
    assert!(form.contains("Water &#60;the&#62; beans") && form.contains("Look &#34;there&#34;"), "{form}");
    assert!(form.contains("<option value=\"researcher\" selected>"), "{form}");
    assert!(form.split_once('>').unwrap().0.contains(" open"), "{form}");
    assert!(g.store.tasks_in(g.thread, TaskFilter::All).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_form_that_is_sent_twice_adds_one_task() {
    let g = garden().await;
    let html = g.page("/tasks").await;
    let key = between(&html, "name=\"key\" value=\"", "\">").rsplit('"').next().unwrap().to_owned();
    let fields = format!("key={key}&thread={}&content=Look&execution_mode=reminder", g.thread);
    for _ in 0..2 {
        assert!(location(&g.press("/tasks", &fields).await).starts_with("/tasks"));
    }
    only_task(&g).await;
}

#[tokio::test]
async fn the_chat_shows_its_open_workers_above_the_message_box() {
    let g = garden().await;
    assert!(!strip(&g.chat().await).contains("<li"));
    let parent = g.parent().await;
    let first = g.worker(parent, "Find the frost dates", &[]).await;
    let second = g.worker(parent, "Plan the beds", &[first]).await;
    let ended = g.worker(parent, "Count the pots", &[]).await;
    g.set(first, "status = 'running', created_at = '2026-01-01T00:00:00Z'").await;
    g.end(ended, RunStatus::Done, None).await;

    let html = g.chat().await;

    let strip = strip(&html);
    let row = between(strip, &format!("id=\"worker-{first}\""), "</li>");
    let workflow = g.workflow(first).await;
    for shown in [
        "Find the frost dates".to_owned(),
        "At work".into(),
        " d</span>".into(),
        format!("href=\"/runs/{first}\""),
        format!("href=\"/workflows/{workflow}\""),
        format!("action=\"/runs/{first}/cancel\""),
    ] {
        assert!(row.contains(&shown), "no {shown} in {row}");
    }
    let row = between(strip, &format!("id=\"worker-{second}\""), "</li>");
    assert!(row.contains("Waits for other workers") && row.contains("under 1 min"), "{row}");
    assert!(!strip.contains("Count the pots"), "{strip}");
    assert!(html.find("id=\"kg-workers\"") < html.find("id=\"kg-text\""));
}

#[tokio::test]
async fn a_worker_is_cancelled_from_the_chat() {
    let g = garden().await;
    let worker = g.worker(g.parent().await, "Look", &[]).await;

    let stopped = g.press(&format!("/runs/{worker}/cancel"), "").await;

    assert_eq!(location(&stopped), format!("/threads/{}", g.thread));
    g.a.st.service.resume().await.unwrap();
    for _ in 0..200 {
        if g.store.run(worker).await.unwrap().status == RunStatus::Cancelled {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the worker was not cancelled");
}

#[tokio::test]
async fn a_call_of_a_worker_waits_in_the_chat_in_full() {
    let g = garden().await;
    let worker = g.worker(g.parent().await, "Write it down", &[]).await;
    let (mut stream, _) = g.live().await;
    let content = format!("{}<b>end</b>\u{202e}", "long ".repeat(400));
    let step = g.waiting(worker, &json!({"path": "a.txt", "content": content})).await;
    // Any change makes the page look at the workers again.
    let task = g.task("Rest", TaskMode::Reminder).await;
    g.press(&format!("/tasks/{task}/pause"), "").await;

    let (name, piece) = next(&mut stream).await;
    assert_eq!(name, "workers", "{piece}");
    let said = next(&mut stream).await;

    for html in [piece, g.chat().await] {
        let box_ = between(strip(&html), &format!("id=\"step-{step}\""), "Decline</button>");
        let whole = format!("{}&lt;b&gt;end&lt;/b&gt;<mark class=\"kg-unseen\">U+202E</mark>", "long ".repeat(400));
        assert!(box_.contains(&whole) && box_.contains("a.txt"), "{box_}");
        assert!(box_.contains(&format!("id=\"allow-{step}\"")) && box_.contains(&format!("/runs/{worker}")), "{box_}");
        assert!(strip(&html).contains("Waits for approval"));
        // Whoever sees only the start of a long call still knows what else there is.
        let count = strip(&html).find("1 worker, 1 waiting for approval");
        assert!(count.is_some() && count < strip(&html).find("id=\"kg-approvals\""), "{html}");
    }
    assert_eq!(said, ("say".into(), format!("Worker {worker} asks for approval. write_file: a.txt")));

    // It is said once, also when another one asks later.
    let other = g.worker(g.parent().await, "Write more", &[]).await;
    g.waiting(other, &json!({"path": "b.txt", "content": ""})).await;
    g.press(&format!("/tasks/{task}/resume"), "").await;
    assert_eq!(next(&mut stream).await.0, "workers");
    let said = next(&mut stream).await;
    assert_eq!(said, ("say".into(), format!("Worker {other} asks for approval. write_file: b.txt")));

    // Without JavaScript. The thread of a worker is hidden, whatever the form says.
    let hidden = g.store.run(worker).await.unwrap().thread_id;
    let decided = g.press(&format!("/steps/{step}/decision"), &format!("allow=false&thread={hidden}")).await;
    assert_eq!(location(&decided), format!("/threads/{}", g.thread));
    assert!(!g.chat().await.contains(&format!("id=\"allow-{step}\"")));
}

#[tokio::test]
async fn many_changes_of_workers_are_shown_together() {
    let g = garden().await;
    let parent = g.parent().await;
    let task = g.task("Rest", TaskMode::Reminder).await;
    let (mut stream, _) = g.live().await;
    let changes = async {
        for n in 0..20 {
            g.worker(parent, &format!("Look {n}"), &[]).await;
            let action = if n % 2 == 0 { "pause" } else { "resume" };
            g.press(&format!("/tasks/{task}/{action}"), "").await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let begun = std::time::Instant::now();
    let shown = async {
        let mut pieces = 0;
        loop {
            let (name, piece) = next(&mut stream).await;
            assert_eq!(name, "workers");
            pieces += 1;
            if piece.contains("Look 19") {
                return pieces;
            }
        }
    };

    // Read while they happen, as a page does.
    let ((), pieces) = tokio::join!(changes, shown);

    assert!(pieces <= begun.elapsed().as_secs() + 2, "{pieces} pieces");
}

#[tokio::test]
async fn a_workflow_page_lists_its_workers_after_those_they_need() {
    let g = garden().await;
    let parent = g.parent().await;
    let first = g.worker(parent, "Find the frost dates", &[]).await;
    let second = g.worker(parent, "Plan the beds", &[first]).await;
    let third = g.worker(parent, "Order the seeds", &[second]).await;
    let thread = g.store.run(first).await.unwrap().thread_id;
    g.set(first, "tokens = 1234, active_ms = 61000").await;
    sqlx::query("UPDATE workers SET extensions = 2 WHERE run_id = ?").bind(first).execute(&g.a.st.pool).await.unwrap();
    g.say(thread, first, "The last frost is in **May**.").await;
    g.end(first, RunStatus::Done, None).await;
    g.end(second, RunStatus::Failed, Some("Stopped after 60 rounds.")).await;
    let workflow = g.workflow(third).await;

    let html = g.page(&format!("/workflows/{workflow}")).await;

    let at = |worker: i64| html.find(&format!("id=\"worker-{worker}\"")).unwrap();
    assert!(at(first) < at(second) && at(second) < at(third));
    let item = between(&html, &format!("id=\"worker-{first}\""), "</li>");
    for shown in ["Find the frost dates", "Done", "1 min 1 s", "1234", "in <strong>May</strong>.", "<dd>2</dd>"] {
        assert!(item.contains(shown), "no {shown} in {item}");
    }
    let item = between(&html, &format!("id=\"worker-{second}\""), "</li>");
    assert!(item.contains(&format!("href=\"#worker-{first}\"")), "{item}");
    assert!(item.contains("Failed") && item.contains("Stopped after 60 rounds."), "{item}");
    assert!(html.contains(&format!("href=\"/threads/{}\"", g.thread)), "{html}");
    assert_eq!(g.a.get("/workflows/999").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_run_page_of_a_worker_says_what_it_is_for() {
    let g = garden().await;
    let worker = g.worker(g.parent().await, "Find the frost dates\nfor this valley", &[]).await;
    let html = g.page(&format!("/runs/{worker}")).await;
    for shown in [
        "Find the frost dates\nfor this valley".to_owned(),
        "researcher".into(),
        format!("href=\"/workflows/{}\"", g.workflow(worker).await),
        format!("href=\"/threads/{}\"", g.thread),
    ] {
        assert!(html.contains(&shown), "no {shown} in {html}");
    }
    let hidden = g.store.run(worker).await.unwrap().thread_id;
    assert!(!html.contains(&format!("/threads/{hidden}")), "{html}");
}

#[tokio::test]
async fn the_settings_of_a_thread_are_changed_in_its_page() {
    let g = garden().await;
    let html = g.chat().await;
    let form = between(&html, "id=\"kg-settings\"", "</details>");
    assert!(form.contains("<option value=\"default\" selected>Default (local)</option>"), "{form}");
    let uri = format!("/threads/{}/settings", g.thread);

    let saved = g.press(&uri, "backend=large&language=default&lite=on&inline_rounds=5&plain_calls=default").await;

    assert_eq!(location(&saved), format!("/threads/{}", g.thread));
    let html = g.chat().await;
    let form = between(&html, "id=\"kg-settings\"", "</details>");
    assert!(form.contains("<option value=\"large\" selected>") && form.contains("value=\"5\""), "{form}");
    let saved = g.store.settings(g.thread).await.unwrap();
    assert_eq!((saved.backend.as_deref(), saved.lite, saved.inline_rounds), (Some("large"), Some(true), Some(5)));
    assert_eq!((saved.language, saved.plain_calls), (None, None));

    let res = g.a.post(&uri, "backend=default&inline_rounds=").await;
    assert_eq!(res.status(), StatusCode::OK);
    let note = body(res).await;
    assert!(note.contains("id=\"kg-settings-note\"") && note.contains("Saved."), "{note}");
    let saved = g.store.settings(g.thread).await.unwrap();
    assert_eq!((saved.backend, saved.lite, saved.inline_rounds), (None, Some(true), None));
}

#[tokio::test]
async fn a_backend_that_is_no_longer_configured_is_left_or_taken_back_in_the_form() {
    let g = garden().await;
    let uri = format!("/threads/{}/settings", g.thread);
    let lose = async || {
        let query = "INSERT OR REPLACE INTO thread_settings (thread_id, backend) VALUES (?, 'gone')";
        sqlx::query(query).bind(g.thread).execute(&g.a.st.pool).await.unwrap();
    };
    let backend = async || g.store.settings(g.thread).await.unwrap().backend;
    lose().await;
    let html = g.chat().await;
    let field = between(&html, "id=\"field-backend\"", "id=\"field-language\"");
    assert!(field.contains("<option value=\"gone\" selected>gone (no longer configured)</option>"), "{field}");
    assert!(field.contains("gone, which was chosen here, is no longer configured."), "{field}");

    // Saving something else leaves it.
    assert_eq!(g.a.post(&uri, &submitted(&html, &[("lite", "on")])).await.status(), StatusCode::OK);
    assert_eq!(backend().await.as_deref(), Some("gone"));
    let saved = body(g.a.post(&uri, &submitted(&html, &[("backend", "default")])).await).await;
    assert_eq!(backend().await, None);
    assert!(!saved.contains("no longer configured"), "{saved}");

    // chat.js replaces only a field whose `data-was` is another one, so this has to change with the note.
    lose().await;
    let html = g.chat().await;
    let was = |html: &str| between(html, "id=\"field-backend\"", ">").to_owned();
    g.press(&format!("/threads/{}/messages", g.thread), "text=%2Fset+backend+default&key=k").await;
    let after = g.chat().await;
    assert!(!after.contains("no longer configured") && was(&after) != was(&html), "{}", was(&after));
}

#[tokio::test]
async fn a_setting_that_is_refused_is_shown_at_the_form() {
    let g = garden().await;
    let uri = format!("/threads/{}/settings", g.thread);
    let fields = "backend=large&inline_rounds=%22many";
    let refused = g.press(&uri, fields).await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body(refused).await;
    let form = between(&html, "id=\"kg-settings\"", "</details>");
    assert!(form.split_once('>').unwrap().0.contains(" open"), "{form}");
    assert!(form.contains("inline_rounds cannot be") && form.contains("value=\"&#34;many\""), "{form}");
    assert!(form.contains("<option value=\"large\" selected>"), "{form}");
    let refused = g.a.post(&uri, fields).await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(refused).await.contains("id=\"kg-settings-note\""));
    assert_eq!(g.store.settings(g.thread).await.unwrap(), kuang::store::ThreadSettings::default());
}

/// What a browser sends for the form of the settings on this page once these fields have been changed.
fn submitted(page: &str, changes: &[(&str, &str)]) -> String {
    let form = between(page, "id=\"kg-settings-fields\"", "id=\"kg-save-settings\"");
    let fields = ["backend", "language", "lite", "inline_rounds", "plain_calls"].map(|name| {
        let was = between(form, &format!("name=\"was_{name}\" value=\""), "\">").rsplit('"').next().unwrap();
        let value = changes.iter().find(|(changed, _)| *changed == name).map_or(was, |(_, value)| value);
        format!("{name}={value}&was_{name}={was}")
    });
    fields.join("&")
}

#[tokio::test]
async fn saving_the_settings_changes_only_what_was_changed_in_the_form() {
    let g = garden().await;
    let uri = format!("/threads/{}/settings", g.thread);
    let old = g.chat().await;
    g.store.change_settings(g.thread, |s| (s.lite, s.inline_rounds) = (Some(true), Some(7))).await.unwrap();

    let saved = g.a.post(&uri, &submitted(&old, &[("backend", "large")])).await;

    assert_eq!(saved.status(), StatusCode::OK);
    let own = g.store.settings(g.thread).await.unwrap();
    assert_eq!((own.backend.as_deref(), own.lite, own.inline_rounds), (Some("large"), Some(true), Some(7)));
    // With the answer, the form knows what is saved, so the next change counts from there.
    let fields = body(saved).await;
    assert!(fields.contains("name=\"was_lite\" value=\"on\"") && fields.contains("Saved."), "{fields}");
    assert!(fields.contains("<option value=\"large\" selected>") && fields.contains("data-was=\"7\""), "{fields}");

    // A value that is refused does not bring the others back to what they were either.
    let refused = g.press(&uri, &submitted(&old, &[("inline_rounds", "many")])).await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = body(refused).await;
    assert!(html.contains("name=\"was_inline_rounds\" value=\"7\"") && html.contains("value=\"many\""), "{html}");
    let form = between(&html, "id=\"field-lite\"", "</select>");
    assert!(form.contains("<option value=\"on\" selected>"), "{form}");
    g.press(&uri, &submitted(&html, &[("inline_rounds", "")])).await;
    let own = g.store.settings(g.thread).await.unwrap();
    assert_eq!((own.backend.as_deref(), own.lite, own.inline_rounds), (Some("large"), Some(true), None));
}

#[tokio::test]
async fn the_answer_to_set_brings_the_form_of_the_settings() {
    let g = garden().await;
    let uri = format!("/threads/{}/messages", g.thread);
    let answer = body(g.a.post(&uri, "text=%2Fset+lite+on").await).await;
    assert!(answer.contains("id=\"kg-note\""), "{answer}");
    let form = between(&answer, "id=\"field-lite\"", "</select>");
    assert!(form.contains("<option value=\"on\" selected>") && form.contains("data-was=\"on\""), "{form}");
    let answer = body(g.a.post(&uri, "text=%2Fcommands").await).await;
    assert!(!answer.contains("kg-settings-fields"), "{answer}");
}

fn marked(page: &str, thread: i64) -> bool {
    let list = between(page, "id=\"kg-threads\"", "</nav>");
    between(list, &format!("href=\"/threads/{thread}\""), "</a>").contains("kg-unread")
}

#[tokio::test]
async fn a_thread_with_new_messages_is_marked_until_it_is_opened() {
    let g = garden().await;
    let alice = user(&g.a, "alice").await;
    let shed = g.store.thread(alice, Some("shed"), Origin::Terminal).await.unwrap().id;
    g.store.enqueue(shed, message(Role::User, "mine")).await.unwrap();
    assert!(!marked(&g.chat().await, shed), "the user has written it");
    let (run, _) = g.answered(shed, "Look here.").await;
    assert!(marked(&g.chat().await, shed));

    // A page of older messages does not show the new ones, but whoever reads it has the thread open.
    assert!(!marked(&g.page(&format!("/threads/{shed}?before={run}")).await, shed));
    assert!(marked(&g.chat().await, shed));
    let html = g.page(&format!("/threads/{shed}")).await;
    assert!(!marked(&html, shed), "{html}");
    assert!(!marked(&g.chat().await, shed));

    g.answered(shed, "And here.").await;
    assert!(marked(&g.chat().await, shed));
}

#[tokio::test]
async fn messages_that_an_open_page_has_received_are_not_new() {
    let mut g = garden().await;
    let alice = user(&g.a, "alice").await;
    let shed = g.store.thread(alice, Some("shed"), Origin::Web).await.unwrap().id;
    let (run, first) = g.answered(shed, "One.").await;
    // Sent to a page, which need not have received it.
    let whole = Stream::read(g.a.get(&format!("/threads/{shed}/live")).await).next().await.unwrap().1;
    assert!(whole.contains(&format!("id=\"run-{run}\" data-last=\"{first}\"")), "{whole}");
    assert!(marked(&g.chat().await, shed));

    let uri = format!("/threads/{shed}/seen");
    assert_eq!(g.a.post(&uri, &format!("message={first}")).await.status(), StatusCode::NO_CONTENT);
    assert!(!marked(&g.chat().await, shed));
    g.answered(shed, "Two.").await;
    g.a.post(&uri, &format!("message={first}")).await;
    assert!(marked(&g.chat().await, shed));
    // No message that is still to come can be seen already.
    g.a.post(&uri, "message=9999999").await;
    assert!(!marked(&g.chat().await, shed));
    g.answered(shed, "Three.").await;
    assert!(marked(&g.chat().await, shed));

    guest(&mut g).await;
    assert_eq!(g.a.post(&uri, "message=9999999").await.status(), StatusCode::NOT_FOUND);
    g.a.sign_in("alice").await;
    assert!(marked(&g.chat().await, shed));
}

#[tokio::test]
async fn text_of_a_worker_is_escaped() {
    let g = garden().await;
    let evil = "\"><script>x</script><img src=x onerror=y>";
    let worker = g.worker(g.parent().await, evil, &[]).await;
    g.waiting(worker, &json!({"path": evil, evil: evil})).await;
    let task = g.task(evil, TaskMode::AutonomousNotify).await;
    sqlx::query("UPDATE tasks SET last_result = ?1, prompt = ?1, profile = ?1, reason = ?1, fired = 1 WHERE id = ?2")
        .bind(evil)
        .bind(task)
        .execute(&g.a.st.pool)
        .await
        .unwrap();
    let ended = g.worker(g.parent().await, "Look", &[]).await;
    g.say(g.store.run(ended).await.unwrap().thread_id, ended, evil).await;
    g.end(ended, RunStatus::Failed, Some(evil)).await;
    let whole = g.live().await.1;
    let mut pages = vec![("live".to_owned(), whole)];
    for uri in [
        format!("/threads/{}", g.thread),
        "/tasks".into(),
        format!("/workflows/{}", g.workflow(worker).await),
        format!("/workflows/{}", g.workflow(ended).await),
        format!("/runs/{worker}"),
        format!("/runs/{ended}"),
    ] {
        pages.push((uri.clone(), g.page(&uri).await));
    }
    for (uri, html) in pages {
        assert!(html.contains("onerror=y"), "{uri} does not show it");
        assert!(!html.contains("<script>x") && !html.contains("<img"), "{uri}: {html}");
    }
}

#[tokio::test]
async fn a_guest_sees_no_task_page() {
    let mut g = garden().await;
    let worker = g.worker(g.parent().await, "Look", &[]).await;
    let task = g.task("Rest", TaskMode::Reminder).await;
    let workflow = g.workflow(worker).await;
    let alices = g.thread;
    let hall = guest(&mut g).await;

    for uri in ["/tasks".to_owned(), format!("/workflows/{workflow}"), format!("/runs/{worker}")] {
        assert_eq!(g.a.get(&uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    let fields = format!("thread={hall}&content=Look&execution_mode=reminder");
    for (uri, fields) in [
        ("/tasks".to_owned(), fields.as_str()),
        (format!("/tasks/{task}/pause"), ""),
        (format!("/tasks/{task}/delete"), ""),
        (format!("/runs/{worker}/cancel"), ""),
        (format!("/threads/{alices}/settings"), "language=de"),
    ] {
        assert_eq!(g.press(&uri, fields).await.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    assert_eq!(g.status(task).await, TaskStatus::Active);
    assert!(g.store.tasks_in(hall, TaskFilter::All).await.unwrap().is_empty());

    let html = g.page(&format!("/threads/{hall}")).await;
    assert!(!html.contains("href=\"/tasks\"") && !strip(&html).contains("<li"), "{html}");
    let form = between(&html, "id=\"kg-settings\"", "</details>");
    assert!(form.contains("name=\"language\"") && !form.contains("name=\"backend\""), "{form}");
    let settings = format!("/threads/{hall}/settings");
    assert_eq!(location(&g.press(&settings, "language=de").await), format!("/threads/{hall}"));
    assert_eq!(g.press(&settings, "lite=on").await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn forms_refuse_another_origin() {
    let g = garden().await;
    let worker = g.worker(g.parent().await, "Look", &[]).await;
    let task = g.task("Rest", TaskMode::Reminder).await;
    let step = g.waiting(worker, &json!({"path": "a"})).await;
    for (uri, fields) in [
        ("/tasks".to_owned(), format!("thread={}&content=Look&execution_mode=reminder", g.thread)),
        (format!("/tasks/{task}/delete"), String::new()),
        (format!("/threads/{}/settings", g.thread), "lite=on".into()),
        (format!("/threads/{}/seen", g.thread), "message=1".into()),
        (format!("/runs/{worker}/cancel"), String::new()),
        (format!("/steps/{step}/decision"), "allow=true".into()),
    ] {
        let mut r = g.a.req("POST", &uri).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        r.headers_mut().unwrap().insert(header::ORIGIN, "https://example.org".parse().unwrap());
        let refused = g.a.send(r.body(fields.into()).unwrap()).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    assert_eq!(g.status(task).await, TaskStatus::Active);
    assert_eq!(g.store.tasks_in(g.thread, TaskFilter::All).await.unwrap().len(), 1);
    assert_eq!(g.store.settings(g.thread).await.unwrap(), kuang::store::ThreadSettings::default());
    assert_eq!(g.store.open_steps(worker).await.unwrap()[0].status, StepStatus::Waiting);
}

#[tokio::test]
async fn a_translation_that_failed_is_shown_in_the_chat() {
    let g = garden().await;
    let run = g.parent().await;
    for (status, description) in [(StepStatus::Failed, "remind <me>"), (StepStatus::Done, "went well")] {
        let input = json!({"tool": "task", "description": description});
        let (kind, started) = (StepKind::Translation, StepStatus::Started);
        let step = g.store.begin_step(run, kind, started, "translation", Some("c"), &input).await.unwrap().id;
        let output = "This call could not be understood.".to_owned();
        let (usage, elapsed) = (Usage::default(), Duration::ZERO);
        let end = StepEnd { status, output, backend: None, usage, outside: false, elapsed };
        g.store.end_step(step, end, Vec::new()).await.unwrap();
    }
    let html = g.chat().await;
    let line = between(&html, "<p class=\"kg-tool\"", "</p>");
    assert!(line.contains("Translate a call of task: remind &#60;me&#62;") && line.contains("failed"), "{line}");
    assert!(!html.contains("went well"), "{html}");
}

#[tokio::test]
async fn a_worker_that_the_model_starts_appears_and_goes() {
    let g = garden().await;
    let (mut stream, whole) = g.live().await;
    assert!(!strip(&whole).contains("<li"));
    g.server.reply(calls(&[("worker_delegation", json!({"objective": "Find the frost dates"}))]));
    g.server.reply(Reply::Text("Asked.".into()));
    g.a.post(&format!("/threads/{}/messages", g.thread), "text=go").await;
    while !next(&mut stream).await.1.contains("Asked.") {}
    let may_end = CancellationToken::new();
    g.server.reply(Reply::Once(may_end.clone(), "In May.".into()));
    g.server.reply(Reply::Text("It is in May.".into()));

    g.a.st.service.resume().await.unwrap();

    let mut shown = async |wanted: bool| {
        loop {
            let (name, piece) = next(&mut stream).await;
            if name == "workers" && piece.contains("Find the frost dates") == wanted {
                return;
            }
        }
    };
    shown(true).await;
    may_end.cancel();
    shown(false).await;
}

#[tokio::test]
async fn a_question_that_the_settings_do_not_ask_says_why() {
    let g = garden().await;
    let parent = g.parent().await;
    let worker = g.worker(parent, "Plan", &[]).await;
    let (mut stream, _) = g.live().await;
    let why = "It changes task 1, which is: <b>Mail</b>\u{202e}.";
    let mut asked = Vec::new();
    for run in [parent, worker] {
        g.set(run, "status = 'waiting'").await;
        let input = json!({"action": "resume", "task_id": 1});
        asked.push(
            g.store.begin_question(run, "task", "c", &input, Some(why), OffsetDateTime::now_utc()).await.unwrap().id,
        );
    }
    let task = g.task("Rest", TaskMode::Reminder).await;
    g.press(&format!("/tasks/{task}/pause"), "").await;
    while next(&mut stream).await.0 != "workers" {}
    let (name, said) = next(&mut stream).await;
    assert_eq!(name, "say");
    assert!(said.starts_with(&format!("Worker {worker} asks for approval. task")) && said.ends_with(why), "{said}");

    let chat = g.chat().await;
    let shown = "It changes task 1, which is: &lt;b&gt;Mail&lt;/b&gt;<mark class=\"kg-unseen\">U+202E</mark>.";
    for step in asked {
        let question = between(&chat, &format!("id=\"step-{step}\""), "Decline</button>");
        assert!(question.contains(shown), "{question}");
    }
    let page = g.page(&format!("/runs/{worker}")).await;
    assert!(page.contains("Asked because") && page.contains(shown), "{page}");
}
