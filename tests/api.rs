#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use kuang::background::schedule::Schedule;
use kuang::config::{Checks, Permission};
use kuang::store::{Added, NewTask, NewWorker, Origin, Parent, Spawned, Store, TaskMode};
use oc_kit::config::OcConfig;
use serde_json::{Value, json};
use support::api::*;
use support::engine::calls;
use support::model_server::{ModelServer, Reply};
use support::{App, app_with, signed_in};
use time::OffsetDateTime;

#[tokio::test]
async fn a_token_can_send_a_message_and_follow_the_reply() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    server.reply(Reply::Text("Two things are due.".into()));

    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "what is due?"})).await;
    assert_eq!(res.status(), StatusCode::ACCEPTED);
    let run = json(res).await["run"].as_i64().unwrap();

    let events = stream.until_ended().await;
    for (name, data) in &events {
        assert_eq!(data["type"], **name);
        assert_eq!((data["thread"].as_i64(), data["run"].as_i64()), (Some(thread), Some(run)));
    }
    assert_eq!((events[0].0.as_str(), events[1].0.as_str()), ("queued", "started"));
    let deltas: String = events.iter().filter_map(|(_, data)| data["text"].as_str()).collect();
    assert_eq!(deltas, "Two things are due.");
    let reply = &events.iter().find(|(name, _)| name == "reply").unwrap().1;
    assert_eq!(reply["markdown"], "Two things are due.");
    assert_eq!(events.last().unwrap().1["status"], "done");

    let detail = json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await;
    assert_eq!((&detail["status"], &detail["thread"]), (&json!("done"), &json!(thread)));
    assert_eq!(
        detail["reply"],
        json!({"message": reply["message"], "text": "Two things are due.", "continues": false, "questions": []})
    );
    let step = &detail["steps"][0];
    assert_eq!((&step["kind"], &step["status"], &step["backend"]), (&json!("model"), &json!("done"), &json!("local")));
    assert!(step["duration_ms"].as_i64().unwrap() >= 0);

    assert_eq!((&detail["verdict"], &detail["verdict_source"]), (&json!("unknown"), &Value::Null));
    post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "/good"})).await;
    let detail = json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await;
    assert_eq!((&detail["verdict"], &detail["verdict_source"]), (&json!("met"), &json!("owner")));

    let messages = json(get(&a, &format!("/api/v1/threads/{thread}/messages"), &token).await).await;
    let said: Vec<(&Value, &Value)> =
        messages.as_array().unwrap().iter().map(|m| (&m["role"], &m["content"])).collect();
    assert_eq!(said, [(&json!("user"), &json!("what is due?")), (&json!("assistant"), &json!("Two things are due."))]);
}

#[tokio::test]
async fn a_thread_of_another_user_is_not_found() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "/status"})).await;
    assert_eq!(res.status(), StatusCode::OK);
    server.reply(Reply::Text("ok".into()));
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "hello"})).await;
    let run = json(res).await["run"].as_i64().unwrap();
    let other = support::api::token(&a, "eve").await;
    let step = loop {
        let detail = json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await;
        if detail["status"] == "done" {
            break detail["steps"][0]["id"].as_i64().unwrap();
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    };

    let uris = [
        format!("/api/v1/threads/{thread}/messages"),
        format!("/api/v1/threads/{thread}/events"),
        format!("/api/v1/runs/{run}"),
        format!("/api/v1/status?thread={thread}"),
    ];
    let mut answers = Vec::new();
    for uri in uris {
        answers.push(refusal(get(&a, &uri, &other).await).await);
    }
    let writes = [
        (format!("/api/v1/threads/{thread}/messages"), json!({"text": "hello"})),
        (format!("/api/v1/runs/{run}/cancel"), json!({})),
        (format!("/api/v1/steps/{step}/decision"), json!({"allow": true})),
    ];
    for (uri, body) in writes {
        answers.push(refusal(post(&a, &uri, &other, &body).await).await);
    }
    for answer in answers {
        assert_eq!(answer, (StatusCode::NOT_FOUND, "Not found.".to_owned()));
    }
    assert_eq!(json(get(&a, "/api/v1/threads", &other).await).await, json!([]));
}

#[tokio::test]
async fn a_reader_that_falls_behind_is_told_to_resync() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    // Far more pieces than a reader may fall behind.
    server.reply(Reply::Text("word ".repeat(2000)));
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "go"})).await;
    let run = json(res).await["run"].as_i64().unwrap();
    loop {
        if json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await["status"] == "done" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }

    assert_eq!(stream.next().await.unwrap().0, "resync");
    let events = stream.until_ended().await;
    assert_eq!(events.last().unwrap().1["status"], "done");
}

#[tokio::test]
async fn every_reference_in_the_openapi_document_names_something_in_it() {
    fn references<'a>(value: &'a Value, found: &mut Vec<&'a str>) {
        match value {
            Value::Object(entries) => {
                found.extend(entries.get("$ref").and_then(Value::as_str));
                entries.values().for_each(|value| references(value, found));
            }
            Value::Array(values) => values.iter().for_each(|value| references(value, found)),
            _ => {}
        }
    }
    let (a, _server, token) = api_app().await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    let mut found = Vec::new();
    references(&spec, &mut found);
    assert!(found.len() > 10);
    found.retain(|name| name.strip_prefix('#').and_then(|pointer| spec.pointer(pointer)).is_none());
    assert_eq!(found, [""; 0]);
}

#[tokio::test]
async fn every_route_is_in_the_openapi_document() {
    let (a, _server, token) = api_app().await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    let mut routes = Vec::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        routes.extend(item.as_object().unwrap().keys().map(|method| format!("{} {path}", method.to_uppercase())));
    }
    routes.sort();
    assert_eq!(
        routes,
        [
            "DELETE /api/v1/checks/{id}/mark",
            "DELETE /api/v1/memories/{id}",
            "DELETE /api/v1/skills/{name}",
            "DELETE /api/v1/tasks/{id}",
            "GET /api/v1/changes",
            "GET /api/v1/checks",
            "GET /api/v1/connections",
            "GET /api/v1/files/{id}",
            "GET /api/v1/loops",
            "GET /api/v1/me",
            "GET /api/v1/memories",
            "GET /api/v1/openapi.json",
            "GET /api/v1/runs/{id}",
            "GET /api/v1/search",
            "GET /api/v1/skills",
            "GET /api/v1/skills/{name}",
            "GET /api/v1/status",
            "GET /api/v1/tasks",
            "GET /api/v1/threads",
            "GET /api/v1/threads/latest",
            "GET /api/v1/threads/{id}/events",
            "GET /api/v1/threads/{id}/messages",
            "GET /api/v1/threads/{id}/runs",
            "GET /api/v1/threads/{id}/settings",
            "GET /api/v1/threads/{id}/workers",
            "GET /api/v1/workflows/{id}",
            "PATCH /api/v1/memories/{id}",
            "PATCH /api/v1/skills/{name}",
            "PATCH /api/v1/tasks/{id}",
            "PATCH /api/v1/threads/{id}/settings",
            "POST /api/v1/changes/{id}/undo",
            "POST /api/v1/connections/outbox/{id}/discard",
            "POST /api/v1/connections/outbox/{id}/restore",
            "POST /api/v1/connections/outbox/{id}/retry",
            "POST /api/v1/connections/verification/{id}",
            "POST /api/v1/loops/undo",
            "POST /api/v1/memories",
            "POST /api/v1/memories/{id}/restore",
            "POST /api/v1/night",
            "POST /api/v1/runs/{id}/cancel",
            "POST /api/v1/skills",
            "POST /api/v1/skills/{name}/restore",
            "POST /api/v1/skills/{name}/versions/{version}/use",
            "POST /api/v1/steps/{id}/decision",
            "POST /api/v1/tasks/{id}/complete",
            "POST /api/v1/tasks/{id}/pause",
            "POST /api/v1/tasks/{id}/restore",
            "POST /api/v1/tasks/{id}/resume",
            "POST /api/v1/threads",
            "POST /api/v1/threads/{id}/messages",
            "POST /api/v1/threads/{id}/tasks",
            "POST /api/v1/workers/{run}/cancel",
            "PUT /api/v1/checks/{id}/mark",
        ]
    );
}

#[tokio::test]
async fn without_a_token_the_answer_is_401_json() {
    // One address may not send as many requests at once.
    let cfg = OcConfig { trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()], ..OcConfig::default() };
    let a = app_with(cfg, |_| {}).await;
    let token = token(&a, "alice").await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    for (n, (path, item)) in spec["paths"].as_object().unwrap().iter().enumerate() {
        let uri =
            ["{id}", "{run}", "{name}", "{version}"].iter().fold(path.clone(), |uri, part| uri.replace(part, "1"));
        for method in item.as_object().unwrap().keys() {
            for bad in ["", "kuang_nonsense.token"] {
                let r = request(&method.to_uppercase(), &uri, bad)
                    .header("x-forwarded-for", format!("192.0.2.{n}"))
                    .header(axum::http::header::ACCEPT, "text/html")
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap();
                let answer = refusal(a.send(r).await).await;
                assert_eq!(answer, (StatusCode::UNAUTHORIZED, "Sign in first.".to_owned()), "{method} {path}");
            }
        }
    }
}

#[tokio::test]
async fn an_empty_message_is_refused() {
    let (a, server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "  "})).await;
    assert_eq!(refusal(res).await, (StatusCode::UNPROCESSABLE_ENTITY, "Write a message first.".to_owned()));
    assert!(server.requests().is_empty());
}

const FORBIDDEN: &str = "You do not have access to this.";

async fn user(a: &App, name: &str) -> i64 {
    oc_kit::identity::users::by_username(&a.st.pool, name).await.unwrap().unwrap().id
}

/// A thread with a task and a worker, as if a message of this user had asked for both.
async fn background(a: &App, name: &str) -> (i64, i64, i64, i64) {
    let store = Store::new(a.st.pool.clone());
    let thread = store.thread(user(a, name).await, Some("hall"), Origin::Web).await.unwrap().id;
    let task = NewTask {
        thread,
        content: "Water the beans".into(),
        schedule: Some(Schedule::Daily { at: jiff::civil::time(9, 0, 0, 0) }),
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    let Added::New(task) = store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap() else { panic!() };
    let first = kuang::store::NewMessage {
        role: kuang::store::Role::User,
        content: "go".into(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
    };
    let run = store.enqueue(thread, first).await.unwrap().id;
    let worker = spawn(&store, run, "Look").await;
    let workflow = store.worker(worker).await.unwrap().unwrap().workflow;
    (thread, task, worker, workflow)
}

async fn spawn(store: &Store, parent: i64, objective: &str) -> i64 {
    let worker = NewWorker {
        parent: Parent::Call { run: parent, message: 1, call: objective.into() },
        objective: objective.into(),
        context: None,
        profile: "full_worker".into(),
        seconds: 300,
        needs: Vec::new(),
        not_before: None,
        run_if_failed: false,
        outside: false,
    };
    let Spawned::New(worker) = store.spawn(worker).await.unwrap() else { panic!("spawned before") };
    worker
}

/// Every route about background work, with a body that would do for the right user.
fn routes(thread: i64, task: i64, worker: i64, workflow: i64) -> Vec<(&'static str, String, Option<Value>)> {
    vec![
        ("POST", format!("/threads/{thread}/tasks"), Some(json!({"content": "Rest"}))),
        ("PATCH", format!("/tasks/{task}"), Some(json!({"content": "Rest"}))),
        ("POST", format!("/tasks/{task}/pause"), None),
        ("POST", format!("/tasks/{task}/resume"), None),
        ("POST", format!("/tasks/{task}/complete"), None),
        ("POST", format!("/tasks/{task}/restore"), None),
        ("DELETE", format!("/tasks/{task}"), None),
        ("GET", format!("/threads/{thread}/workers"), None),
        ("GET", format!("/workflows/{workflow}"), None),
        ("POST", format!("/workers/{worker}/cancel"), None),
    ]
}

async fn refused(a: &App, token: &str, (method, path, body): (&str, String, Option<Value>)) -> (StatusCode, String) {
    refusal(call(a, method, &format!("/api/v1{path}"), token, body.as_ref()).await).await
}

/// The first answer at `uri` for which `reached` holds.
async fn once(a: &App, token: &str, uri: &str, reached: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let value = json(get(a, uri, token).await).await;
        if reached(&value) {
            return value;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "it did not happen: {value}");
        tokio::time::sleep(Duration::from_millis(600)).await;
    }
}

#[tokio::test]
async fn background_work_of_another_user_is_not_found() {
    let (a, _server, alice) = api_app().await;
    token(&a, "eve").await;
    let (thread, task, worker, workflow) = background(&a, "eve").await;
    let mut routes = routes(thread, task, worker, workflow);
    routes.push(("GET", format!("/threads/{thread}/settings"), None));
    routes.push(("PATCH", format!("/threads/{thread}/settings"), Some(json!({"lite": true}))));
    routes.push(("GET", format!("/threads/{thread}/runs"), None));
    // The thread in which a worker works is nobody's to look at, also when the worker is one's own.
    let (_, _, own, _) = background(&a, "alice").await;
    for worker in [worker, own] {
        let hidden = Store::new(a.st.pool.clone()).worker(worker).await.unwrap().unwrap().run.thread_id;
        routes.extend(
            self::routes(hidden, task, worker, workflow).into_iter().filter(|(_, path, _)| path.contains("/threads/")),
        );
        for path in ["settings", "runs", "messages", "events"] {
            routes.push(("GET", format!("/threads/{hidden}/{path}"), None));
        }
        routes.push(("PATCH", format!("/threads/{hidden}/settings"), Some(json!({"lite": true}))));
    }
    for route in routes {
        let name = format!("{} {}", route.0, route.1);
        assert_eq!(refused(&a, &alice, route).await, (StatusCode::NOT_FOUND, "Not found.".to_owned()), "{name}");
    }
    let tasks = json(get(&a, "/api/v1/tasks?status=all", &alice).await).await;
    assert!(tasks.as_array().unwrap().iter().all(|of_alice| of_alice["id"] != task), "{tasks}");
    let store = Store::new(a.st.pool.clone());
    assert_eq!(store.task(task).await.unwrap().unwrap().content, "Water the beans");
    assert!(!store.worker(worker).await.unwrap().unwrap().run.status.has_ended());
}

#[tokio::test]
async fn background_work_is_for_the_owner_only() {
    let (a, _server, _) = api_app().await;
    let eve = token(&a, "eve").await;
    let (thread, task, worker, workflow) = background(&a, "eve").await;
    let mut routes = routes(thread, task, worker, workflow);
    routes.push(("GET", "/tasks".into(), None));
    for route in routes {
        let name = format!("{} {}", route.0, route.1);
        assert_eq!(refused(&a, &eve, route).await, (StatusCode::FORBIDDEN, FORBIDDEN.to_owned()), "{name}");
    }
}

#[tokio::test]
async fn tasks_are_added_changed_and_listed() {
    let (a, _server, token) = api_app().await;
    let (garden, kitchen) = (thread(&a, &token, "garden").await, thread(&a, &token, "kitchen").await);
    let mut stream = Stream::open(&a, &token, garden).await;
    let add = |thread: i64, body: Value| {
        let (a, token) = (&a, &token);
        async move { call(a, "POST", &format!("/api/v1/threads/{thread}/tasks"), token, Some(&body)).await }
    };
    // As small models write it: numbers as text, and arguments that are not wanted left blank.
    let body =
        json!({"content": "Prune", "schedule_type": "monthly", "day_of_month": "31", "at": "08:00", "ai_prompt": ""});
    let res = add(garden, body).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let prune = json(res).await;
    let first = prune["id"].as_i64().unwrap();
    assert_eq!(
        (&prune["thread"], &prune["content"], &prune["status"]),
        (&json!(garden), &json!("Prune"), &json!("active"))
    );
    assert_eq!(prune["schedule"], json!({"schedule_type": "monthly", "day_of_month": 31, "at": "08:00"}));
    assert_eq!((&prune["when"], &prune["timezone"]), (&json!("monthly on day 31 at 08:00"), &json!("UTC")));
    assert_eq!((&prune["execution_mode"], &prune["outside"]), (&json!("reminder"), &json!(false)));
    assert!(prune["next_at"].as_str().unwrap().contains("T08:00:00"), "{prune}");
    let told = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
    let (name, data) = told.expect("nothing tells of the task").unwrap();
    assert_eq!(
        (name.as_str(), serde_json::from_str::<Value>(&data).unwrap()),
        ("background", json!({"type": "background", "thread": garden}))
    );

    let body = json!({"content": "Shop", "schedule_type": "daily", "at": "10:00",
        "execution_mode": "autonomous_notify", "ai_prompt": "Compare prices", "profile": "researcher"});
    let shop = json(add(kitchen, body).await).await["id"].as_i64().unwrap();
    let goal = json(add(kitchen, json!({"content": "Eat less sugar"})).await).await;
    assert_eq!((&goal["schedule"], &goal["when"], &goal["next_at"]), (&Value::Null, &Value::Null, &Value::Null));

    let uri = |task: i64, action: &str| format!("/api/v1/tasks/{task}{action}");
    let changed = json(call(&a, "PATCH", &uri(first, ""), &token, Some(&json!({"at": "07:30"}))).await).await;
    assert_eq!((&changed["when"], &changed["content"]), (&json!("monthly on day 31 at 07:30"), &json!("Prune")));
    let changed = call(&a, "PATCH", &uri(shop, ""), &token, Some(&json!({"execution_mode": "reminder"}))).await;
    assert_eq!(json(changed).await["ai_prompt"], Value::Null);
    let paused = json(call(&a, "POST", &uri(first, "/pause"), &token, None).await).await;
    assert_eq!((&paused["status"], &paused["next_at"]), (&json!("paused"), &Value::Null));
    let listed = |status: &'static str| {
        let (a, token) = (&a, &token);
        async move {
            let tasks = json(get(a, &format!("/api/v1/tasks{status}"), token).await).await;
            let mut ids: Vec<i64> = tasks.as_array().unwrap().iter().map(|task| task["id"].as_i64().unwrap()).collect();
            ids.sort_unstable();
            ids
        }
    };
    let goal = goal["id"].as_i64().unwrap();
    assert_eq!(listed("?status=paused").await, [first]);
    assert_eq!(listed("?status=active").await, [shop, goal]);
    let resumed = json(call(&a, "POST", &uri(first, "/resume"), &token, None).await).await;
    assert!(resumed["next_at"].is_string(), "{resumed}");
    let completed = json(call(&a, "POST", &uri(shop, "/complete"), &token, None).await).await;
    assert_eq!(
        (&completed["status"], &completed["reason"]),
        (&json!("completed"), &json!("The user has completed it."))
    );
    call(&a, "POST", &uri(first, "/pause"), &token, None).await;
    assert_eq!(listed("").await, [first, goal]);
    assert_eq!(listed("?status=completed").await, [shop]);
    assert_eq!(listed("?status=all").await, [first, shop, goal]);
    assert_eq!(call(&a, "DELETE", &uri(first, ""), &token, None).await.status(), StatusCode::NO_CONTENT);
    assert_eq!(listed("?status=all").await, [shop, goal]);
    assert_eq!(refusal(call(&a, "DELETE", &uri(first, ""), &token, None).await).await.0, StatusCode::NOT_FOUND);
    assert_eq!(refusal(get(&a, "/api/v1/tasks?status=lost", &token).await).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_task_is_refused_with_a_sentence_for_a_person() {
    let (a, _server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let uri = format!("/api/v1/threads/{thread}/tasks");
    let task = json(post(&a, &uri, &token, &json!({"content": "Prune"})).await).await["id"].as_i64().unwrap();
    let task = format!("/api/v1/tasks/{task}");
    let wrong = [
        ("POST", &uri, json!({"content": " "}), "Give content that says what the task is."),
        (
            "POST",
            &uri,
            json!({"content": "a", "at": "09:00"}),
            "at needs a schedule_type; give once, daily, weekly, monthly or interval.",
        ),
        (
            "POST",
            &uri,
            json!({"content": "a", "schedule_type": "once", "at": "2020-01-01T09:00"}),
            "at: That time has passed; give one after ",
        ),
        ("POST", &uri, json!({"content": "a", "color": 1}), "Correct these fields: "),
        (
            "POST",
            &uri,
            json!({"content": "a", "status": "paused"}),
            "Leave status out; a task is paused, resumed and completed at addresses of their own.",
        ),
        (
            "POST",
            &uri,
            json!({"content": "a", "action": "delete"}),
            "Leave action out; the address says what is to be done.",
        ),
        (
            "PATCH",
            &task,
            json!({"task_id": 5, "content": "b"}),
            "Leave task_id out; the address says what is to be done.",
        ),
        (
            "PATCH",
            &task,
            json!({}),
            "Say what is to change; give content, a time, execution_mode, ai_prompt or profile.",
        ),
        (
            "PATCH",
            &task,
            json!({"status": "paused"}),
            "Leave status out; a task is paused, resumed and completed at addresses of their own.",
        ),
        (
            "PATCH",
            &task,
            json!({"execution_mode": "autonomous_notify"}),
            "execution_mode autonomous_notify needs ai_prompt, which says what is to be done each time.",
        ),
        ("PATCH", &task, json!({"content": null}), "content cannot be null; leave it out to keep it."),
        (
            "PATCH",
            &task,
            json!({"content": "b", "profile": null}),
            "profile cannot be null; leave it out to keep it, or set execution_mode to reminder to take ai_prompt and \
             profile away.",
        ),
        (
            "PATCH",
            &task,
            json!({"content": "b", "at": null}),
            "at cannot be null; leave it out to keep it, or give schedule_type and everything that belongs to it for a \
             new schedule.",
        ),
        ("PATCH", &task, json!({"content": " "}), "content cannot be empty; leave it out to keep it."),
        (
            "PATCH",
            &task,
            json!({"content": "b", "at": ""}),
            "at cannot be empty; leave it out to keep it, or give schedule_type and everything that belongs to it for a \
             new schedule.",
        ),
        ("PATCH", &task, json!({"content": "b", "window_end": " "}), "window_end cannot be empty; leave it out to "),
        ("PATCH", &task, json!({"content": "b", "schedule_type": ""}), "schedule_type cannot be empty; leave it out "),
        ("PATCH", &task, json!({"content": "b", "execution_mode": ""}), "execution_mode cannot be empty; leave it "),
        ("PATCH", &task, json!({"content": "b", "profile": ""}), "profile cannot be empty; leave it out to keep it, "),
    ];
    for (method, uri, body, sentence) in wrong {
        let (status, said) = refusal(call(&a, method, uri, &token, Some(&body)).await).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(said.starts_with(sentence), "{body}: {said}");
    }
    let tasks = json(get(&a, "/api/v1/tasks", &token).await).await;
    assert_eq!((tasks.as_array().unwrap().len(), &tasks[0]["content"]), (1, &json!("Prune")));
}

#[tokio::test]
async fn a_deleted_task_is_brought_back() {
    let (a, _server, token) = api_app().await;
    let eve = self::token(&a, "eve").await;
    let (_, task, ..) = background(&a, "alice").await;
    let uri = format!("/api/v1/tasks/{task}");
    call(&a, "DELETE", &uri, &token, None).await;
    assert_eq!(get(&a, &format!("{uri}/restore"), &token).await.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(refused(&a, &eve, ("POST", format!("/tasks/{task}/restore"), None)).await.0, StatusCode::FORBIDDEN);
    // Twice, because the first answer can be lost.
    for _ in 0..2 {
        let back = json(call(&a, "POST", &format!("{uri}/restore"), &token, None).await).await;
        assert_eq!((&back["id"], &back["status"]), (&json!(task), &json!("paused")));
    }

    let (_, other, ..) = background(&a, "eve").await;
    Store::new(a.st.pool.clone()).delete_task(other).await.unwrap();
    let answer = refused(&a, &token, ("POST", format!("/tasks/{other}/restore"), None)).await;
    assert_eq!(answer.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_change_that_the_state_of_a_task_does_not_allow_is_a_conflict() {
    let (a, _server, token) = api_app().await;
    let thread = thread(&a, &token, "garden").await;
    let mut ids = Vec::new();
    for content in ["Prune", "Water"] {
        let task = post(&a, &format!("/api/v1/threads/{thread}/tasks"), &token, &json!({"content": content})).await;
        ids.push(json(task).await["id"].as_i64().unwrap());
    }
    let (done, open) = (ids[0], ids[1]);
    for _ in 0..2 {
        let res = call(&a, "POST", &format!("/api/v1/tasks/{done}/complete"), &token, None).await;
        assert_eq!(res.status(), StatusCode::OK);
    }
    let change = || Some(json!({"content": "b"}));
    let sentence = format!("Task {done} has been completed; add a new one instead.");
    for route in [
        ("PATCH", format!("/tasks/{done}"), change()),
        ("POST", format!("/tasks/{done}/pause"), None),
        ("POST", format!("/tasks/{done}/resume"), None),
    ] {
        let name = format!("{} {}", route.0, route.1);
        assert_eq!(refused(&a, &token, route).await, (StatusCode::CONFLICT, sentence.clone()), "{name}");
    }
    // As if somebody else had always been a moment faster.
    sqlx::query("CREATE TRIGGER faster BEFORE UPDATE ON tasks BEGIN SELECT RAISE(IGNORE); END")
        .execute(&a.st.pool)
        .await
        .unwrap();
    for route in [
        ("POST", format!("/tasks/{open}/pause"), None),
        ("POST", format!("/tasks/{open}/complete"), None),
        ("DELETE", format!("/tasks/{open}"), None),
    ] {
        let name = format!("{} {}", route.0, route.1);
        let (status, said) = refused(&a, &token, route).await;
        assert_eq!((status, said.as_str()), (StatusCode::CONFLICT, CHANGED), "{name}");
    }
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    for (method, action) in
        [("patch", ""), ("delete", ""), ("post", "/pause"), ("post", "/resume"), ("post", "/complete")]
    {
        let conflict = &spec["paths"][format!("/api/v1/tasks/{{id}}{action}")][method]["responses"]["409"];
        assert!(conflict["description"].as_str().is_some_and(|said| !said.is_empty()), "{method} {action}");
    }
}

const CHANGED: &str = "The task was changed at the same moment; look at it again before you repeat this.";

#[tokio::test]
async fn the_openapi_document_names_the_fields_of_a_task_and_their_values() {
    let (a, _server, token) = api_app().await;
    let spec = json(get(&a, "/api/v1/openapi.json", &token).await).await;
    for (path, method) in [("/api/v1/threads/{id}/tasks", "post"), ("/api/v1/tasks/{id}", "patch")] {
        let body = &spec["paths"][path][method]["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(body["$ref"], "#/components/schemas/TaskArguments", "{path}");
    }
    let fields = spec["components"]["schemas"]["TaskArguments"]["properties"].as_object().unwrap();
    let tool = kuang::tools::defs::defs().into_iter().find(|def| def.name == "task").unwrap();
    let mut expected: Vec<&String> = tool.parameters["properties"].as_object().unwrap().keys().collect();
    expected.retain(|name| !["action", "task_id", "status", "reason"].contains(&name.as_str()));
    let mut names: Vec<&String> = fields.keys().collect();
    names.sort();
    expected.sort();
    assert_eq!(names, expected);
    assert_eq!(fields["schedule_type"]["enum"], json!(["once", "daily", "weekly", "monthly", "interval"]));
    assert_eq!((&fields["day_of_month"]["minimum"], &fields["day_of_month"]["maximum"]), (&json!(1), &json!(31)));
    for (name, field) in fields {
        assert!(field["type"].is_string() && field["description"].is_string(), "{name}: {field}");
    }
}

#[tokio::test]
async fn settings_are_changed_together_or_not_at_all() {
    let (a, _server, alice) = api_app().await;
    let garden = thread(&a, &alice, "garden").await;
    let uri = format!("/api/v1/threads/{garden}/settings");
    let settings = json(get(&a, &uri, &alice).await).await;
    assert_eq!(settings[2], json!({"name": "lite", "value": "off", "source": "default"}));
    let patch = |body: Value| {
        let (a, alice, uri) = (&a, &alice, &uri);
        async move { call(a, "PATCH", uri, alice, Some(&body)).await }
    };
    let changed =
        json(patch(json!({"lite": true, "inline_rounds": 5, "language": "de", "backend": "local"})).await).await;
    assert_eq!(changed[2], json!({"name": "lite", "value": "on", "source": "set for this thread"}));
    assert_eq!((&changed[1]["value"], &changed[3]["value"]), (&json!("de"), &json!("5")));
    let (status, sentence) = refusal(patch(json!({"inline_rounds": null, "lite": "maybe"})).await).await;
    assert_eq!(
        (status, sentence.as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "lite cannot be maybe; use one of on, off or default.")
    );
    let (status, sentence) = refusal(patch(json!({"lite": "off", "colour": 1})).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(sentence.starts_with("There is no setting colour; use one of backend, "), "{sentence}");
    assert_eq!(json(get(&a, &uri, &alice).await).await, changed);
    let back = json(patch(json!({"lite": null, "inline_rounds": "default"})).await).await;
    assert_eq!((&back[2]["source"], &back[3]["value"]), (&json!("default"), &json!("3")));

    let eve = token(&a, "eve").await;
    let hall = format!("/api/v1/threads/{}/settings", thread(&a, &eve, "hall").await);
    let own = json(get(&a, &hall, &eve).await).await;
    assert_eq!((own.as_array().unwrap().len(), &own[0]["name"]), (1, &json!("language")));
    let changed = json(call(&a, "PATCH", &hall, &eve, Some(&json!({"language": "de"}))).await).await;
    assert_eq!(changed[0]["value"], "de");
    let refused = refusal(call(&a, "PATCH", &hall, &eve, Some(&json!({"language": "en", "lite": true}))).await).await;
    assert_eq!(refused, (StatusCode::FORBIDDEN, FORBIDDEN.to_owned()));
    assert_eq!(json(get(&a, &hall, &eve).await).await, changed);
}

#[tokio::test]
async fn a_call_of_a_worker_is_seen_in_full_and_approved() {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let token = token(&a, "alice").await;
    let thread = thread(&a, &token, "garden").await;
    server.reply(calls(&[("worker_delegation", json!({"objective": "Write it down"}))]));
    server.reply(Reply::Text("Asked.".into()));
    let uri = format!("/api/v1/threads/{thread}/messages");
    let run = json(post(&a, &uri, &token, &json!({"text": "go"})).await).await["run"].as_i64().unwrap();
    once(&a, &token, &format!("/api/v1/runs/{run}"), |run| run["status"] == "done").await;

    let mut stream = Stream::open(&a, &token, thread).await;
    let content = "long ".repeat(100);
    server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": content}))]));
    server.reply(Reply::Text("Written.".into()));
    server.reply(Reply::Text("It is written down.".into()));
    a.st.service.resume().await.unwrap();
    let told = async { while stream.next().await.unwrap().0 != "background" {} };
    tokio::time::timeout(Duration::from_secs(20), told).await.expect("nothing tells of the worker");
    let workers = format!("/api/v1/threads/{thread}/workers");
    let listed = once(&a, &token, &workers, |workers| workers[0]["approval"].is_object()).await;
    let worker = &listed[0];
    assert_eq!(
        (&worker["objective"], &worker["status"], &worker["parent_run"]),
        (&json!("Write it down"), &json!("waiting"), &json!(run))
    );
    let approval = &worker["approval"];
    assert_eq!((&approval["name"], &approval["line"]), (&json!("write_file"), &json!("write_file: a.txt")));
    assert_eq!(approval["input"], json!({"path": "a.txt", "content": content}));

    let uri = format!("/api/v1/steps/{}/decision", approval["step"]);
    assert_eq!(post(&a, &uri, &token, &json!({"allow": true})).await.status(), StatusCode::NO_CONTENT);
    let workflow = format!("/api/v1/workflows/{}", worker["workflow"]);
    let ended = once(&a, &token, &workflow, |workflow| workflow["report_run"].is_number()).await;
    assert_eq!(
        (&ended["status"], &ended["parent_run"], &ended["thread"]),
        (&json!("ended"), &json!(run), &json!(thread))
    );
    assert_eq!((&ended["workers"][0]["status"], &ended["workers"][0]["approval"]), (&json!("done"), &Value::Null));

    // A client that was away learns of the report from the list of runs.
    let report = &ended["report_run"];
    once(&a, &token, &format!("/api/v1/runs/{report}"), |run| run["status"] == "done").await;
    let runs = format!("/api/v1/threads/{thread}/runs");
    let newer = json(get(&a, &format!("{runs}?after={run}"), &token).await).await;
    assert_eq!(newer, json!([{"id": report, "status": "done", "unasked": true}]));
    assert_eq!(json(get(&a, &runs, &token).await).await, newer);
    assert_eq!(json(get(&a, &format!("{runs}?after=0"), &token).await).await[0]["unasked"], false);
}

#[tokio::test]
async fn a_worker_that_is_stopped_as_a_run_takes_those_it_has_started_with_it() {
    let (a, server, token) = api_app().await;
    let (_, _, worker, _) = background(&a, "alice").await;
    let second = spawn(&Store::new(a.st.pool.clone()), worker, "Look closer").await;
    for _ in 0..3 {
        server.reply(Reply::Slow(Duration::from_secs(60)));
    }
    a.st.service.resume().await.unwrap();
    let uri = |run: i64| format!("/api/v1/runs/{run}");
    once(&a, &token, &uri(worker), |run| run["status"] == "running").await;
    for _ in 0..2 {
        let stopped = post(&a, &format!("{}/cancel", uri(worker)), &token, &json!({})).await;
        assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
        for ended in [worker, second] {
            once(&a, &token, &uri(ended), |run| run["status"] == "cancelled").await;
        }
    }
    // Only the keeper ends workers, and this is how it is asked to.
    let asked = "SELECT cancel FROM workers WHERE run_id = ?";
    assert!(sqlx::query_scalar::<_, bool>(asked).bind(worker).fetch_one(&a.st.pool).await.unwrap());
}

#[tokio::test]
async fn a_worker_of_any_level_is_listed_and_cancelled_once() {
    let (a, _server, token) = api_app().await;
    let (thread, _, worker, workflow) = background(&a, "alice").await;
    let store = Store::new(a.st.pool.clone());
    let second = spawn(&store, worker, "Look closer").await;
    let uri = format!("/api/v1/threads/{thread}/workers");
    let listed = json(get(&a, &uri, &token).await).await;
    let of = |n: usize| (&listed[n]["run"], &listed[n]["depth"], &listed[n]["parent_run"], &listed[n]["status"]);
    assert_eq!(of(0).0, &json!(worker));
    assert_eq!(of(1), (&json!(second), &json!(2), &json!(worker), &json!("held")));
    let cancel = |worker: i64| format!("/api/v1/workers/{worker}/cancel");
    assert_eq!(call(&a, "POST", &cancel(second), &token, None).await.status(), StatusCode::ACCEPTED);
    a.st.service.resume().await.unwrap();
    once(&a, &token, &uri, |workers| workers[1]["status"] == "cancelled").await;
    let answer = refusal(call(&a, "POST", &cancel(second), &token, None).await).await;
    assert_eq!(answer, (StatusCode::CONFLICT, "This run has already ended.".to_owned()));
    // A run that is no worker, and a workflow that does not exist.
    assert_eq!(refusal(call(&a, "POST", &cancel(1), &token, None).await).await.0, StatusCode::NOT_FOUND);
    let missing = format!("/api/v1/workflows/{}", workflow + 100);
    assert_eq!(refusal(get(&a, &missing, &token).await).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn only_the_workers_that_ended_last_are_listed() {
    let (a, _server, token) = api_app().await;
    let (thread, _, open, _) = background(&a, "alice").await;
    let store = Store::new(a.st.pool.clone());
    let mut ended = Vec::new();
    for n in 0..25 {
        let worker = spawn(&store, 1, &n.to_string()).await;
        store.end_run(worker, kuang::store::RunStatus::Failed, Some("Lost.")).await.unwrap();
        ended.push(worker);
    }
    let listed = json(get(&a, &format!("/api/v1/threads/{thread}/workers"), &token).await).await;
    let ids: Vec<i64> = listed.as_array().unwrap().iter().map(|worker| worker["run"].as_i64().unwrap()).collect();
    assert_eq!(ids, [&[open], &ended[5..]].concat());
    assert_eq!(listed[1]["error"], "Lost.");
}

#[tokio::test]
async fn a_tool_that_is_switched_off_adds_no_task_but_leaves_the_others_to_the_user() {
    let a = app_with(OcConfig::default(), |s| {
        s.tools.insert("task".into(), Permission::Deny);
    })
    .await;
    let token = token(&a, "alice").await;
    let (thread, task, ..) = background(&a, "alice").await;
    let uri = format!("/api/v1/threads/{thread}/tasks");
    let (status, sentence) = refusal(post(&a, &uri, &token, &json!({"content": "Rest"})).await).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(sentence.starts_with("The tool task is switched off in app.tools"), "{sentence}");
    let paused = call(&a, "POST", &format!("/api/v1/tasks/{task}/pause"), &token, None).await;
    assert_eq!(json(paused).await["status"], "paused");
}

#[tokio::test]
async fn a_change_with_a_cookie_from_elsewhere_is_refused() {
    let a = signed_in().await;
    let (_, task, ..) = background(&a, "alice").await;
    for method in ["PATCH", "DELETE"] {
        let r = a.req(method, &format!("/api/v1/tasks/{task}")).header("content-type", "application/json");
        let mut r = r.body(axum::body::Body::from(r#"{"content": "Rest"}"#)).unwrap();
        r.headers_mut().insert("origin", "https://elsewhere.example".parse().unwrap());
        assert_eq!(refusal(a.send(r).await).await.0, StatusCode::FORBIDDEN, "{method}");
    }
    let store = Store::new(a.st.pool.clone());
    assert_eq!(store.task(task).await.unwrap().unwrap().content, "Water the beans");
}

/// An app that checks answers, and a thread with one that claims what did not happen. Gives its run too.
async fn claimed() -> (App, String, i64, i64) {
    let server = ModelServer::start().await;
    let url = server.url();
    let a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.checks.answers = true;
        s.limits.rounds = 1;
    })
    .await;
    let token = token(&a, "alice").await;
    let thread = thread(&a, &token, "garden").await;
    let mut stream = Stream::open(&a, &token, thread).await;
    server.reply(Reply::Text("I have set the reminder.".into()));
    let verdict = json!({"claimed_task": {"quote": "set the reminder", "verdict": "yes"}});
    server.reply(Reply::Text(verdict.to_string()));
    let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "wake me"})).await;
    let run = json(res).await["run"].as_i64().unwrap();
    let events = stream.until_ended().await;
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).filter(|name| *name != "delta").collect();
    assert_eq!(names, ["queued", "started", "reply", "checking", "checked", "ended"]);
    let of = |wanted: &str| &events.iter().find(|(name, _)| name == wanted).unwrap().1;
    assert_eq!(
        (&of("checking")["message"], &of("checked")["message"]),
        (&of("reply")["message"], &of("reply")["message"])
    );
    assert_eq!(of("checked")["questions"], json!(["claimed_task"]));
    (a, token, thread, run)
}

#[tokio::test]
async fn checks_can_be_read_and_marked() {
    let (a, token, thread, run) = claimed().await;
    let reply = async || json(get(&a, &format!("/api/v1/runs/{run}"), &token).await).await["reply"].clone();
    assert_eq!(reply().await["questions"], json!(["claimed_task"]));

    let checks = json(get(&a, "/api/v1/checks?only=flagged", &token).await).await;
    assert_eq!(checks.as_array().unwrap().len(), 1, "{checks}");
    let check = &checks[0];
    assert_eq!((&check["run"], &check["message"]), (&json!(run), &reply().await["message"]));
    assert_eq!((&check["question"], &check["answer"]), (&json!("claimed_task"), &json!("yes")));
    assert_eq!((&check["judge"], &check["language_answer"]), (&json!("language"), &json!("yes")));
    assert_eq!((&check["reason"], &check["mark"]), (&json!("set the reminder"), &Value::Null));
    assert!(check["evidence"].as_str().unwrap().contains("I have set the reminder."), "{check}");
    let of_question = json(get(&a, "/api/v1/checks?question=claimed_task", &token).await).await;
    assert_eq!(of_question[0]["id"], check["id"]);
    let id = check["id"].as_i64().unwrap();
    assert!(json(get(&a, "/api/v1/checks", &token).await).await.as_array().unwrap().len() > 1);
    let before = json(get(&a, &format!("/api/v1/checks?only=flagged&before={id}"), &token).await).await;
    assert_eq!(before, json!([]));

    let mut stream = Stream::open(&a, &token, thread).await;
    let mark = format!("/api/v1/checks/{id}/mark");
    let marked = call(&a, "PUT", &mark, &token, Some(&json!({"answer": "no"}))).await;
    assert_eq!(marked.status(), StatusCode::OK);
    let marked = json(marked).await;
    assert_eq!((&marked["id"], &marked["mark"]), (&json!(id), &json!("no")));
    assert!(marked["marked_at"].is_string());
    let (name, data) = stream.next().await.unwrap();
    let data: Value = serde_json::from_str(&data).unwrap();
    assert_eq!((name.as_str(), &data["run"], &data["questions"]), ("marked", &json!(run), &json!([])));
    assert_eq!(reply().await["questions"], json!([]));

    let back = json(call(&a, "DELETE", &mark, &token, None).await).await;
    assert_eq!((&back["mark"], &back["marked_at"]), (&Value::Null, &Value::Null));
    assert_eq!(reply().await["questions"], json!(["claimed_task"]));
}

#[tokio::test]
async fn only_the_owner_can_read_and_mark_checks() {
    let (mut a, token, ..) = claimed().await;
    let eve = support::api::token(&a, "eve").await;
    let forbidden = json(get(&a, "/api/v1/tasks", &eve).await).await;
    let id = json(get(&a, "/api/v1/checks?only=flagged", &token).await).await[0]["id"].as_i64().unwrap();
    let mark = format!("/api/v1/checks/{id}/mark");
    let no = json!({"answer": "no"});
    for refused in [
        get(&a, "/api/v1/checks", &eve).await,
        call(&a, "PUT", &mark, &eve, Some(&no)).await,
        call(&a, "DELETE", &mark, &eve, None).await,
    ] {
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(json(refused).await, forbidden);
    }
    for (uri, body, status) in [
        (mark.as_str(), json!({"answer": "met"}), 422),
        (&mark, json!({"answer": "unknown"}), 422),
        (&mark, json!({"answer": "perhaps"}), 422),
        ("/api/v1/checks/999/mark", no.clone(), 404),
    ] {
        assert_eq!(call(&a, "PUT", uri, &token, Some(&body)).await.status(), status, "{uri} {body}");
    }

    // With the cookie of a browser, a write has to come from this site.
    a.sign_in("alice").await;
    let write = |method: &str, origin: &str| {
        let request = a.req(method, &mark).header("content-type", "application/json");
        let mut request = request.body(no.to_string().into()).unwrap();
        request.headers_mut().insert("origin", origin.parse().unwrap());
        request
    };
    assert_eq!(a.send(write("PUT", "https://evil.example")).await.status(), StatusCode::FORBIDDEN);
    let mark_of = async || json(get(&a, "/api/v1/checks?only=flagged", &token).await).await[0]["mark"].clone();
    assert_eq!(mark_of().await, Value::Null);
    let here = format!("http://{}", a.host);
    assert_eq!(a.send(write("PUT", &here)).await.status(), StatusCode::OK);
    assert_eq!(mark_of().await, "no");
    assert_eq!(a.send(write("DELETE", "https://evil.example")).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(mark_of().await, "no");
    assert_eq!(a.send(write("DELETE", &here)).await.status(), StatusCode::OK);
    assert_eq!(mark_of().await, Value::Null);
}

#[tokio::test]
async fn a_check_of_a_guest_is_for_the_owner_one_that_does_not_exist() {
    let (a, token, ..) = claimed().await;
    let id = json(get(&a, "/api/v1/checks?only=flagged", &token).await).await[0]["id"].as_i64().unwrap();
    // The run of the owner becomes one of a guest.
    support::api::token(&a, "eve").await;
    let eve = oc_kit::identity::users::by_username(&a.st.pool, "eve").await.unwrap().unwrap().id;
    hand_over(&a, eve).await;

    assert_eq!(json(get(&a, "/api/v1/checks", &token).await).await, json!([]));
    for method in ["PUT", "DELETE"] {
        let body = (method == "PUT").then(|| json!({"answer": "no"}));
        let mut answers = Vec::new();
        for id in [id, 9999] {
            let res = call(&a, method, &format!("/api/v1/checks/{id}/mark"), &token, body.as_ref()).await;
            answers.push((res.status(), json(res).await));
        }
        assert_eq!(answers[0].0, StatusCode::NOT_FOUND, "{method}");
        assert_eq!(answers[0], answers[1], "{method}");
    }
    let mark: Option<String> =
        sqlx::query_scalar("SELECT mark FROM checks WHERE id = ?").bind(id).fetch_one(&a.st.pool).await.unwrap();
    assert_eq!(mark, None);
}

async fn hand_over(a: &App, user: i64) {
    for table in ["threads", "checks"] {
        let hand_over = sqlx::AssertSqlSafe(format!("UPDATE {table} SET user_id = ?"));
        sqlx::query(hand_over).bind(user).execute(&a.st.pool).await.unwrap();
    }
}

#[tokio::test]
async fn the_status_says_which_checks_are_on() {
    for (correct, line) in [(true, "of answers only"), (false, "of answers only, without corrections")] {
        let checks = Checks { answers: true, workers: false, correct, learned: false, afterwards: false };
        let a = app_with(OcConfig::default(), |s| s.checks = checks).await;
        let token = token(&a, "alice").await;
        let status = json(get(&a, "/api/v1/status", &token).await).await;
        assert_eq!(status["checks"], json!({"answers": true, "workers": false, "correct": correct}));
        let thread = thread(&a, &token, "garden").await;
        let res = post(&a, &format!("/api/v1/threads/{thread}/messages"), &token, &json!({"text": "/status"})).await;
        let said = json(res).await["reply"].as_str().unwrap().to_owned();
        assert!(said.contains(&format!("\nChecks: {line}\n")), "{said}");
    }
}
