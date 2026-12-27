//! Every page against the rules of the content security policy, and its colours against the contrast floors.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::http::header;
use kuang::config::Permission;
use kuang::store::Origin;
use oc_kit::assets::AssetSet;
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use oc_kit::tokens::{contrast, parse_theme_blocks};
use serde_json::json;
use support::api::Stream;
use support::engine::{calls, run_id};
use support::model_server::{ModelServer, Reply};
use support::{app_with, body};

const REPLY: &str = "# Plan\n\nSome *text* with `code` and <b class=\"x\">markup</b>.\n\n| a | b |\n|--:|---|\n| 1 | 2 |\n\n\
```sh\nls\n```\n\n- one\n- [two](javascript:x)\n\n> quoted\n\n1. first\n\n***\n![cat](mailto:cat@example.org)";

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

    let mut pages = vec![
        ("/".to_owned(), "kg-chat"),
        (format!("/threads/{garden}"), "id=\"allow-"),
        (format!("/threads/{garden}?before={}", runs[2]), "<h3>Plan</h3>"),
        (format!("/threads/{empty}"), "No messages yet."),
        ("/account".into(), "API tokens"),
        ("/nope".into(), "Page not found."),
        ("/runs/999".into(), "Page not found."),
    ];
    // Without it, the stream opens and none of its events reaches the page.
    pages.push((format!("/threads/{empty}"), "sse-swap=\"thread,turn,delta,say\""));
    pages.extend(runs.iter().map(|run| (format!("/runs/{run}"), "kg-step__name")));
    let mut findings = Vec::new();
    let mut check = |uri: &str, html: &str| {
        let found = oc_check::check_html_for(html, "http://localhost:8080");
        findings.extend(found.into_iter().map(|f| format!("{uri}:{}: {}", f.line, f.message)));
    };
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
    let command = format!("/threads/{garden}/messages");
    check(&command, &body(a.post(&command, "text=/commands").await).await);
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
    const PAIRS: [(&str, &str, f64); 9] = [
        ("fg-primary", "bg-active", 7.0),
        ("fg-primary", "bg-hover", 7.0),
        ("fg-primary", "bg-surface", 7.0),
        ("fg-secondary", "bg-base", 4.5),
        ("fg-secondary", "bg-elevated", 4.5),
        ("fg-secondary", "bg-surface", 4.5),
        ("fg-muted", "bg-base", 4.5),
        ("fg-muted", "bg-surface", 4.5),
        ("warning", "bg-surface", 4.5),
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
