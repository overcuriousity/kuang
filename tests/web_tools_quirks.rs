#![allow(clippy::unwrap_used)]

mod support;

use std::io::Write;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, RawQuery};
use axum::http::Response;
use axum::response::Redirect;
use axum::routing::get;
use kuang::tools::{ToolOutput, is_public};
use serde_json::json;
use support::tools::{Site, Tools, allowing, tools, tools_with};
use tokio_util::sync::CancellationToken;

/// A site that gives the same answer everywhere.
async fn page(kind: &'static str, body: impl Into<Vec<u8>>) -> Site {
    let body = body.into();
    let answer = move || async move {
        let answer = Response::builder().header("content-type", kind);
        // Compressed bodies are told apart by how they start.
        let answer = if body.starts_with(&[0x1f, 0x8b]) { answer.header("content-encoding", "gzip") } else { answer };
        answer.body(Body::from(body)).unwrap()
    };
    Site::start(Router::new().fallback(answer)).await
}

async fn local() -> Tools {
    tools_with(&allowing(&["127.0.0.0/8"])).await
}

async fn fetch(t: &Tools, url: &str) -> ToolOutput {
    t.run("fetch_url", json!({"url": url})).await
}

#[test]
fn addresses_that_are_not_on_the_internet_are_not_public() {
    for ip in [
        "0.0.0.0",
        "0.1.2.3",
        "10.1.1.1",
        "100.64.0.1",
        "100.127.255.255",
        "127.0.0.1",
        "169.254.169.254",
        "172.16.0.1",
        "172.31.255.255",
        "192.0.0.1",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.0.1",
        "198.18.0.1",
        "198.19.255.255",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "239.255.255.250",
        "240.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::10.0.0.1",
        "::8.8.8.8",
        "64:ff9b:1::1",
        "64:ff9b:1::808:808",
        "100::1",
        "100:0:0:1::1",
        "2001::1",
        "2001:2::1",
        "2001:10::1",
        "2001:1ff::1",
        "2001:db8::1",
        "3fff::1",
        "3fff:fff::1",
        "4000::1",
        "5f00::1",
        "fc00::1",
        "fd12::1",
        "fe80::1",
        "fec0::1",
        "ff02::1",
        "::ffff:0.0.0.0",
        "64:ff9b::7f00:1",
        "2002:a9fe:a9fe::",
    ] {
        assert!(!is_public(ip.parse().unwrap()), "{ip}");
    }
    for ip in [
        "1.1.1.1",
        "9.255.255.255",
        "11.0.0.0",
        "100.63.255.255",
        "100.128.0.0",
        "172.15.0.1",
        "172.32.0.1",
        "192.0.1.1",
        "198.17.0.1",
        "198.20.0.1",
        "223.255.255.255",
        "2001:4860:4860::8888",
        "2001:200::1",
        "2001:1::1",
        "2001:20::1",
        "2606:4700::1111",
        "2a00:1450::1",
    ] {
        assert!(is_public(ip.parse().unwrap()), "{ip}");
    }
}

#[tokio::test]
async fn every_spelling_of_a_private_address_is_refused() {
    let site = page("text/plain", "secret").await;
    let t = tools().await;
    let port = site.address.port();
    for host in ["127.0.0.1", "2130706433", "0x7f.1", "127.1", "[::1]", "[::ffff:127.0.0.1]", "0", "LOCALHOST"] {
        let done = fetch(&t, &format!("http://{host}:{port}/")).await;
        assert!(!done.ok && done.text.contains("is on a private network"), "{host}: {}", done.text);
    }
    assert_eq!(site.hits(), 0);
}

#[tokio::test]
async fn an_allowed_network_opens_no_other_one() {
    let t = tools_with(&allowing(&["10.0.0.0/8"])).await;
    for host in ["127.0.0.1", "localhost", "192.168.0.1", "[::1]"] {
        let done = fetch(&t, &format!("http://{host}:1/")).await;
        assert!(done.text.contains("is on a private network"), "{host}: {}", done.text);
    }
}

#[tokio::test]
async fn a_redirect_to_a_private_name_or_a_password_is_refused() {
    let secret = Site::on("127.0.0.1", Router::new().fallback(|| async { "secret" })).await;
    let port = secret.address.port();
    let t = tools_with(&allowing(&["127.0.0.2/32"])).await;
    for (target, reason) in [
        (format!("http://localhost:{port}/"), "is on a private network"),
        (format!("//127.0.0.1:{port}/"), "is on a private network"),
        ("http://me:pw@example.org/".into(), "with a user name or password"),
        ("file:///etc/passwd".into(), "Only http and https"),
    ] {
        let pages = Router::new().fallback(move || async move { Redirect::permanent(&target) });
        let done = fetch(&t, &Site::on("127.0.0.2", pages).await.url("/")).await;
        assert!(!done.ok && done.text.contains(reason), "{}", done.text);
    }
    assert_eq!(secret.hits(), 0);
}

#[tokio::test]
async fn at_most_five_redirects_are_followed() {
    let pages = Router::new().route(
        "/{left}",
        get(|Path(left): Path<u32>| async move {
            match left {
                0 => Err("arrived"),
                left => Ok(Redirect::temporary(&format!("{}", left - 1))),
            }
        }),
    );
    let site = Site::start(pages).await;
    let t = local().await;
    assert_eq!(fetch(&t, &site.url("/5")).await.text, "arrived");
    assert_eq!(site.hits(), 6);
    let done = fetch(&t, &site.url("/6")).await;
    assert!(!done.ok && done.text.starts_with("This address redirects more than 5 times"), "{}", done.text);
    assert_eq!(site.hits(), 12);
}

#[tokio::test]
async fn only_plain_web_addresses_are_fetched() {
    let t = local().await;
    for (url, reason) in [
        ("example.org/page", "This is not a full address"),
        ("ftp://example.org/", "Only http and https"),
        ("file:///etc/passwd", "Only http and https"),
        ("http://me@example.org/", "with a user name or password"),
    ] {
        let done = fetch(&t, url).await;
        assert!(!done.ok && done.outside && done.text.contains(reason), "{url}: {}", done.text);
    }
}

fn zipped(unit: &[u8], times: usize) -> Vec<u8> {
    let mut out = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    for _ in 0..times {
        out.write_all(unit).unwrap();
    }
    out.finish().unwrap()
}

#[tokio::test]
async fn the_size_limit_counts_unpacked_bytes() {
    let t = local().await;
    let unit = [b'a'; 1024];
    let small = page("text/plain", zipped(&unit, 1)).await;
    assert_eq!(fetch(&t, &small.url("/")).await.text, "a".repeat(1024));
    for body in [zipped(&unit, 1 << 17), vec![b'a'; (8 << 20) + 1]] {
        let done = fetch(&t, &page("text/plain", body).await.url("/")).await;
        assert!(!done.ok && done.text.starts_with("This page is larger than 8 MiB"), "{}", &done.text[..80]);
    }
}

#[tokio::test]
async fn a_page_is_decoded_as_it_says() {
    let t = local().await;
    for (kind, body, expected) in [
        ("text/plain; charset=ISO-8859-1", b"caf\xe9".to_vec(), "café"),
        ("text/html", b"<html><meta charset=\"windows-1252\"><p>\x80 5".to_vec(), "€ 5"),
        ("text/html", "<html><p>ü".into(), "ü"),
        ("", "<!DOCTYPE html><p>a</p>".into(), "a"),
        ("application/json", "{\"a\": \"<p>\"}".into(), "{\"a\": \"<p>\"}"),
        ("text/plain", b"broken \xff text".to_vec(), "broken \u{fffd} text"),
    ] {
        let done = fetch(&t, &page(kind, body).await.url("/")).await;
        assert_eq!((done.text.as_str(), done.ok), (expected, true), "{kind}");
    }
}

#[tokio::test]
async fn a_page_that_is_not_text_is_refused_with_a_reason() {
    let t = local().await;
    let image = page("image/png", [0x89, 0, 1, 2].repeat(8)).await;
    let done = fetch(&t, &image.url("/")).await;
    assert_eq!(done.text, "This is not a text page (image/png, 32 bytes); try another address.");
    let empty = page("text/html", "<script>app()</script>").await;
    let done = fetch(&t, &empty.url("/")).await;
    assert!(!done.ok && done.text.starts_with("This page has no text"), "{}", done.text);
}

#[tokio::test]
async fn a_failed_request_is_one_sentence() {
    let t = local().await;
    let missing = Site::start(Router::new()).await;
    let done = fetch(&t, &missing.url("/x")).await;
    assert_eq!(done.text, "127.0.0.1 answered with status 404 Not Found; try another address.");
    let nowhere = support::llm::nowhere();
    let done = fetch(&t, nowhere.as_str()).await;
    assert_eq!(done.text, "127.0.0.1 cannot be reached; check the address or try another one.");
}

#[tokio::test]
async fn a_server_that_never_answers_or_a_cancelled_call_ends() {
    let t = local().await;
    let silent = Site::start(Router::new().fallback(std::future::pending::<&str>)).await;
    let (url, cancel) = (json!({"url": silent.url("/")}), CancellationToken::new());
    let (done, ()) = tokio::join!(t.toolbox.run("fetch_url", url.as_object().unwrap(), t.owner(), &cancel), async {
        support::llm::until(|| silent.hits() == 1).await;
        cancel.cancel();
    });
    assert_eq!((done.text.as_str(), done.ok), ("This call was cancelled.", false));
    // The clock jumps ahead as soon as everything waits.
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    // Without the row for the run, for which the clock would jump too.
    let done = t.toolbox.run("fetch_url", url.as_object().unwrap(), t.owner(), &CancellationToken::new()).await;
    assert_eq!(done.text, "No complete answer came within 20 seconds; try another address.");
    assert_eq!(started.elapsed().as_secs(), 20);
}

#[tokio::test]
async fn a_search_that_takes_too_long_says_so() {
    let (_site, t) = searching(Router::new().fallback(std::future::pending::<&str>)).await;
    tokio::time::pause();
    // Without the row for the run, for which the clock would jump.
    let query = json!({"query": "x"});
    let cancel = CancellationToken::new();
    let done = t.toolbox.run("search_web", query.as_object().unwrap(), t.owner(), &cancel).await;
    let expected = "Search did not answer within 20 seconds; try again later or continue without it.";
    assert_eq!((done.text.as_str(), done.ok), (expected, false));
}

#[tokio::test]
async fn the_result_is_cut_to_the_wanted_length() {
    let site = page("text/plain", "ab".repeat(20_000)).await;
    let t = local().await;
    for (max, left_out) in [(json!(9), 39_991), (json!(1_000_000), 10_000), (json!(-1), 39_999)] {
        let done = t.run("fetch_url", json!({"url": site.url("/"), "max_chars": max})).await;
        assert!(done.text.contains(&format!("[… {left_out} characters left out …]")), "{max}");
    }
}

async fn searching(pages: Router) -> (Site, Tools) {
    let site = Site::start(pages).await;
    let mut settings = support::settings();
    settings.search.searxng_url = Some(site.url("/searx/").parse().unwrap());
    (site, tools_with(&settings).await)
}

#[tokio::test]
async fn the_search_server_may_be_private_and_its_results_are_listed() {
    let answer = |RawQuery(query): RawQuery| async move {
        assert_eq!(query.as_deref(), Some("q=tea+%26+cake&format=json&categories=general"));
        let results: Vec<_> = (1..=9)
            .map(|n| json!({"title": format!("T{n}"), "url": format!("https://{n}.example/"), "content": "a\n b"}))
            .collect();
        axum::Json(json!({"results": results}))
    };
    let (_site, t) = searching(Router::new().route("/searx/search", get(answer))).await;
    let done = t.run("search_web", json!({"query": "tea & cake", "max_results": 2})).await;
    assert_eq!(done.text, "1. T1\n   https://1.example/\n   a b\n2. T2\n   https://2.example/\n   a b");
    assert!(done.ok && done.outside);
    let done = t.run("search_web", json!({"query": "tea & cake"})).await;
    assert_eq!(done.text.matches("https://").count(), 5);
}

#[tokio::test]
async fn a_search_server_cannot_send_the_agent_to_a_private_address() {
    let secret = Site::start(Router::new().fallback(|| async { "{\"results\": []}" })).await;
    let target = secret.url("/");
    let (_site, t) = searching(Router::new().fallback(move || async move { Redirect::temporary(&target) })).await;
    let done = t.run("search_web", json!({"query": "x"})).await;
    let expected = "Search failed: 127.0.0.1 is on a private network, which is not allowed; try again later or \
                    continue without it.";
    assert_eq!((done.text.as_str(), done.ok), (expected, false));
    assert_eq!(secret.hits(), 0);
}

#[tokio::test]
async fn a_search_without_results_or_with_a_broken_answer_says_so() {
    for (body, ok, expected) in [
        ("{\"results\": []}", true, "Nothing was found; try other words."),
        ("<html>", false, "The search server did not answer with JSON; continue without search and tell the user."),
        ("[]", false, "The search server did not answer with JSON; continue without search and tell the user."),
    ] {
        let (_site, t) = searching(Router::new().fallback(move || async move { body })).await;
        let done = t.run("search_web", json!({"query": "x"})).await;
        assert_eq!((done.text.as_str(), done.ok, done.outside), (expected, ok, true));
    }
}
