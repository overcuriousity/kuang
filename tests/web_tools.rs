#![allow(clippy::unwrap_used)]

mod support;

use axum::Router;
use axum::response::Redirect;
use axum::routing::get;
use kuang::tools::is_public;
use serde_json::json;
use support::tools::{Site, allowing, tools, tools_with};

#[tokio::test]
async fn a_private_address_is_refused_even_behind_a_redirect() {
    let secret = Site::on("127.0.0.2", Router::new().fallback(|| async { "secret" })).await;
    let target = secret.url("/admin");
    let open = Site::start(Router::new().fallback(move || async move { Redirect::temporary(&target) })).await;
    let t = tools_with(&allowing(&["127.0.0.1/32"])).await;
    for url in [secret.url("/admin"), open.url("/")] {
        let done = t.run("fetch_url", json!({"url": url})).await;
        assert!(!done.ok && done.outside, "{}", done.text);
        assert!(done.text.starts_with("127.0.0.2 is on a private network"), "{}", done.text);
    }
    assert_eq!((open.hits(), secret.hits()), (1, 0));
}

#[tokio::test]
async fn a_name_that_resolves_to_a_private_address_is_refused() {
    let site = Site::start(Router::new().fallback(|| async { "secret" })).await;
    let url = format!("http://localhost:{}/", site.address.port());
    let done = tools().await.run("fetch_url", json!({"url": url})).await;
    assert!(!done.ok);
    assert!(done.text.starts_with("localhost is on a private network"), "{}", done.text);
    assert_eq!(site.hits(), 0);
}

#[test]
fn an_embedded_private_ipv4_address_is_not_public() {
    for ip in ["::ffff:10.0.0.1", "64:ff9b::a00:1", "2002:a00:1::", "2002:7f00:1::1"] {
        assert!(!is_public(ip.parse().unwrap()), "{ip}");
    }
    for ip in ["::ffff:8.8.8.8", "64:ff9b::808:808", "2002:808:808::1"] {
        assert!(is_public(ip.parse().unwrap()), "{ip}");
    }
}

#[tokio::test]
async fn a_configured_private_network_is_allowed() {
    let page = "<html><head><title>Wiki</title></head><body><p>Hello <b>there</b></p></body></html>";
    let pages = Router::new().route("/", get(move || async move { ([("content-type", "text/html")], page) }));
    let site = Site::start(pages).await;
    let t = tools_with(&allowing(&["127.0.0.0/8"])).await;
    for url in [site.url("/"), format!("http://localhost:{}/", site.address.port())] {
        let done = t.run("fetch_url", json!({"url": url})).await;
        assert_eq!((done.text.as_str(), done.ok, done.outside), ("Wiki\n\nHello there", true, true));
    }
}

#[tokio::test]
async fn search_is_absent_until_configured() {
    let without = tools().await;
    assert_eq!(
        without.names(),
        [
            "execute_shell",
            "read_file",
            "write_file",
            "fetch_url",
            "worker_delegation",
            "task",
            "append_memory",
            "recall",
            "skill",
            "send_file"
        ]
    );
    let called = without.run("search_web", json!({"query": "x"})).await;
    assert!(!called.ok && called.text.starts_with("There is no tool named search_web"), "{}", called.text);

    let mut settings = support::settings();
    settings.search.duckduckgo = true;
    assert!(tools_with(&settings).await.names().contains(&"search_web"));
    settings.search.duckduckgo = false;
    settings.search.searxng_url = Some("http://127.0.0.1:8888".parse().unwrap());
    assert!(tools_with(&settings).await.names().contains(&"search_web"));
}
