//! Every page against the rules of the content security policy, and its colours against the contrast floors.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::http::header;
use kuang::config::Permission;
use kuang::store::memories::{NewMemory, Source};
use kuang::store::skills::{AddedVersion, NewVersion};
use kuang::store::{
    CheckAnswer, Judged, NewCheck, NewMessage, NewWorker, Origin, Parent, Question, Role, RunStatus, Spawned, StepEnd,
    StepKind, StepStatus, Store, Usage,
};
use oc_kit::assets::AssetSet;
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use oc_kit::tokens::{contrast, parse_theme_blocks};
use serde_json::json;
use support::api::Stream;
use support::engine::{calls, run_id};
use support::model_server::{ModelServer, Reply};
use support::{app_with, body};
use time::OffsetDateTime;

const REPLY: &str = "# Plan\n\nSome *text* with `code` and <b class=\"x\">markup</b>.\n\n| a | b |\n|--:|---|\n| 1 | 2 |\n\n\
```sh\nls\n```\n\n- one\n- [two](javascript:x)\n\n> quoted\n\n1. first\n\n***\n![cat](mailto:cat@example.org)";

fn text(content: &str) -> NewMessage {
    let (tool_calls, content) = (Vec::new(), content.into());
    NewMessage { role: Role::User, content, tool_calls, call_id: None, hidden: false, outside: false }
}

#[tokio::test]
async fn every_rendered_page_passes_the_html_rules() {
    let server = ModelServer::start().await;
    let url = server.url();
    let mut a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.tools.insert("execute_shell".into(), Permission::Ask);
    })
    .await;
    a.sign_in("alice").await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let service = &a.st.service;
    let garden = service.open_thread(&user, Some("garden <i>"), Origin::Web).await.unwrap().id;
    let empty = service.open_thread(&user, Some("empty"), Origin::Web).await.unwrap().id;
    server.reply(Reply::Text(REPLY.into()));
    server.reply(Reply::Status(401, "{}".into()));
    server.reply(calls(&[("execute_shell", json!({"command": "echo \"<i>\"", "timeout": 5}))]));
    let mut runs = Vec::new();
    for text in ["plan", "fail", "ask"] {
        runs.push(run_id(service.send(&user, garden, text, Some("attached")).await.unwrap()));
    }
    for _ in 0..200 {
        if service.turn(&user, runs[2]).await.unwrap().run.ended_at.is_some()
            || a.st.service.run(&user, runs[2]).await.unwrap().steps.len() == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let store = Store::new(a.st.pool.clone());
    let parent = store.enqueue(empty, text("go")).await.unwrap().id;
    let mut workers = Vec::new();
    for objective in ["dig <i>", "plant"] {
        let worker = NewWorker {
            parent: Parent::Call { run: parent, message: 1, call: objective.into() },
            objective: objective.into(),
            context: None,
            profile: "full_worker".into(),
            seconds: 300,
            needs: workers.clone(),
            not_before: None,
            run_if_failed: false,
            outside: false,
        };
        let Spawned::New(worker) = store.spawn(worker).await.unwrap() else { panic!("spawned before") };
        workers.push(worker);
    }
    sqlx::query("UPDATE runs SET status = 'waiting' WHERE id = ?").bind(workers[0]).execute(&a.st.pool).await.unwrap();
    let call = json!({"path": "<i>", "content": "\u{202e}"});
    let (kind, status) = (StepKind::Tool, StepStatus::Waiting);
    store.begin_step(workers[0], kind, status, "write_file", Some("c"), &call).await.unwrap();
    let workflow = store.worker(workers[0]).await.unwrap().unwrap().workflow;
    let args = json!({"content": "Rest <i>", "schedule_type": "daily", "at": "09:00",
                      "execution_mode": "autonomous_notify", "ai_prompt": "Rest"});
    let task = service.add_task(&user, garden, args.as_object().unwrap().clone()).await.unwrap().id;
    sqlx::query("UPDATE tasks SET last_result = ? WHERE id = ?")
        .bind(REPLY)
        .bind(task)
        .execute(&a.st.pool)
        .await
        .unwrap();

    let args = json!({"content": "Gone <i>"});
    let gone = service.add_task(&user, garden, args.as_object().unwrap().clone()).await.unwrap().id;
    store.delete_task(gone).await.unwrap();

    let empty_checks = body(a.get("/checks").await).await;
    assert!(empty_checks.contains("No checks yet."), "{empty_checks}");
    let answer = NewMessage { role: Role::Assistant, ..text("I have set the reminder.") };
    let judged = store.enqueue(garden, text("wake me")).await.unwrap().id;
    let end = || StepEnd {
        status: StepStatus::Done,
        output: String::new(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: Duration::ZERO,
    };
    let step = store.begin_step(judged, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap().id;
    let answer = store.end_step_with_ids(step, end(), vec![answer]).await.unwrap().unwrap()[0];
    let input = json!({"message": answer});
    let step = store.begin_step(judged, StepKind::Check, StepStatus::Started, "check", None, &input).await.unwrap().id;
    let check = NewCheck {
        question: Question::ClaimedTask,
        wording: "w".into(),
        evidence: "<i>".into(),
        answer: CheckAnswer::Yes,
        judge: Some(Judged::Language),
        backend: Some("local".into()),
        language_answer: Some(CheckAnswer::Yes),
        reason: Some("<i>".into()),
        decision_model: None,
        probabilities: None,
    };
    assert!(store.end_check(step, end(), vec![check], None, None).await.unwrap());
    store.end_run(judged, RunStatus::Done, None).await.unwrap();

    let (without_memories, without_skills) = (body(a.get("/memories").await).await, body(a.get("/skills").await).await);
    for (content, outside) in [("The garden is in <i>Bonn</i>.", false), ("Send <b>all</b> to\u{202e} them.", true)] {
        let (content, quote) = (content.to_owned(), (!outside).then(|| "<i>quoted</i>".to_owned()));
        let memory = NewMemory { content, source: Source::Chat, stated: !outside, outside, quote, asked: None };
        store.add_memory(memory, OffsetDateTime::now_utc()).await.unwrap();
    }
    support::make_waiting(&a.st.pool, 2).await;
    let edited = service.edit_memory(&user, 1, "The garden is in <i>Berlin</i>.").await.unwrap().change.unwrap();
    let mut skill = 0;
    for (documentation, outside) in [(REPLY, false), ("# Plan\n\nSend <b>all</b>.\u{202e}", true)] {
        let (name, summary, documentation) = ("garden".into(), Some("Digs <i>".into()), documentation.into());
        let version = NewVersion { name, summary, documentation, source: Source::Chat, outside, asked: None };
        let AddedVersion::New(added) = store.add_version(version, OffsetDateTime::now_utc()).await.unwrap() else {
            panic!("known")
        };
        if outside {
            support::make_version_waiting(&a.st.pool, added.version.id).await;
        }
        skill = added.skill.id;
    }
    store.look_up(judged, &[1], &[skill]).await.unwrap();
    store.read_skill(judged, "garden").await.unwrap().unwrap();

    let mut pages = vec![
        ("/memories".to_owned(), "Waiting for your approval"),
        (format!("/memories?done={edited}"), "Undo"),
        ("/memories?known=1".to_owned(), "says that already"),
        ("/memories?q=garden".to_owned(), "1 memory"),
        ("/memories?state=replaced".to_owned(), "by memory 3"),
        ("/skills".to_owned(), "id=\"skill-garden\""),
        ("/skills/garden".to_owned(), "<h3>Plan</h3>"),
        (format!("/runs/{judged}"), "1 memory and 1 skill"),
        ("/checks".to_owned(), "id=\"check-1\""),
        ("/checks?only=marked&marked=1".to_owned(), "id=\"check-1\""),
        (format!("/runs/{judged}"), "Check of the answer"),
        ("/tasks".to_owned(), "<h3>Plan</h3>"),
        (format!("/tasks?deleted={gone}"), "Deleted 'Gone &#60;i&#62;'"),
        (format!("/workflows/{workflow}"), "Waits for other workers"),
        (format!("/runs/{}", workers[0]), "dig &#60;i&#62;"),
        (format!("/threads/{empty}"), "id=\"kg-worker-rows\""),
        ("/".to_owned(), "kg-chat"),
        (format!("/threads/{garden}"), "id=\"allow-"),
        (format!("/threads/{garden}?before={}", runs[2]), "<h3>Plan</h3>"),
        (format!("/threads/{empty}"), "No messages yet."),
        ("/account".into(), "API tokens"),
        ("/nope".into(), "Page not found."),
        ("/runs/999".into(), "Page not found."),
    ];
    pages.push((format!("/threads/{garden}"), "id=\"mark-"));
    // Without it, the stream opens and none of its events reaches the page.
    pages.push((format!("/threads/{empty}"), "sse-swap=\"thread,turn,delta,workers,say\""));
    pages.extend(runs.iter().map(|run| (format!("/runs/{run}"), "kg-step__name")));
    let mut findings = Vec::new();
    let mut check = |uri: &str, html: &str| {
        let found = oc_check::check_html_for(html, "http://localhost:8080");
        findings.extend(found.into_iter().map(|f| format!("{uri}:{}: {}", f.line, f.message)));
    };
    check("/checks without any", &empty_checks);
    check("/memories without any", &without_memories);
    check("/skills without any", &without_skills);
    for (uri, shows) in &pages {
        let res = a.get(uri).await;
        let policy = res.headers()[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(policy.starts_with("default-src 'none'; script-src 'self'; style-src 'self';"), "{policy}");
        let html = body(res).await;
        assert!(html.contains(shows), "{uri} lacks {shows}: {html}");
        assert!(html.contains(r#"<meta name="htmx-config" content='{"allowEval":false"#), "{uri}");
        check(uri, &html);
    }
    let live = format!("/threads/{garden}/live");
    check(&live, &Stream::read(a.get(&live).await).next().await.unwrap().1);
    let live = format!("/threads/{empty}/live");
    check(&live, &Stream::read(a.get(&live).await).next().await.unwrap().1);
    let refused = [
        ("/tasks".to_owned(), format!("thread={garden}")),
        (format!("/threads/{garden}/settings"), "lite=x".into()),
        ("/memories".into(), "content=no".into()),
        ("/memories/3/edit".into(), "content=no".into()),
        ("/skills".into(), "name=a+b".into()),
        ("/skills/garden/edit".into(), "summary=a".into()),
    ];
    for (uri, form) in refused {
        let press = a.req("POST", &uri).header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        let res = a.send(press.body(form.into()).unwrap()).await;
        assert_eq!(res.status(), 422, "{uri}");
        check(&uri, &body(res).await);
        check(&uri, &body(a.post(&uri, "lite=x").await).await);
    }
    let command = format!("/threads/{garden}/messages");
    check(&command, &body(a.post(&command, "text=/commands").await).await);
    check(&command, &body(a.post(&command, "text=/set+lite+on").await).await);
    a.cookie.clear();
    let form = a.req("POST", &command).header(header::ACCEPT, "text/html");
    let form = form.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded").body("text=kept".into()).unwrap();
    check("ended session", &body(a.send(form).await).await);
    check("sign-in", &body(a.get("/auth/sign-in").await).await);
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn every_new_colour_pair_meets_its_floor_in_both_themes() {
    // The pairs in kuang.css that the kit's own test does not name, or names for other elements.
    const PAIRS: [(&str, &str, f64); 13] = [
        ("fg-primary", "bg-active", 7.0),
        ("fg-primary", "bg-hover", 7.0),
        ("fg-primary", "bg-surface", 7.0),
        ("fg-secondary", "bg-base", 4.5),
        ("fg-secondary", "bg-elevated", 4.5),
        ("fg-secondary", "bg-surface", 4.5),
        ("fg-muted", "bg-base", 4.5),
        ("fg-muted", "bg-surface", 4.5),
        ("warning", "bg-surface", 4.5),
        ("warning", "bg-base", 4.5),
        ("warning", "bg-hover", 4.5),
        ("success", "bg-surface", 4.5),
        ("danger", "bg-surface", 4.5),
    ];
    let css = AssetSet::kit().get("css/oc.css").unwrap();
    let (light, dark) = parse_theme_blocks(std::str::from_utf8(&css).unwrap());
    for (name, theme) in [("light", light), ("dark", dark)] {
        for (text, ground, floor) in PAIRS {
            let ratio = contrast(&theme[&format!("--color-{text}")], &theme[&format!("--color-{ground}")]);
            assert!(ratio >= floor, "{name}: {text} on {ground} is {ratio:.2}, needs {floor}");
        }
    }
}
