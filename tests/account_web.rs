#![allow(clippy::unwrap_used)]

mod support;

use axum::http::{StatusCode, header};
use support::*;

#[tokio::test]
async fn a_signed_out_browser_is_sent_to_sign_in() {
    let a = app().await;
    let res = a.get("/").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers()[header::LOCATION], "/auth/sign-in?next=%2F");
}

#[tokio::test]
async fn the_account_page_offers_api_tokens() {
    let a = signed_in().await;
    let res = a.get("/account").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(body(res).await.contains("hx-post=\"/auth/tokens\""));
}

#[tokio::test]
async fn healthz_answers_without_signing_in() {
    let a = app().await;
    let res = a.get("/healthz").await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body(res).await, "ok");
}

#[tokio::test]
async fn rendered_pages_pass_the_html_rules() {
    let a = signed_in().await;
    for uri in ["/", "/account", "/nope"] {
        let page = body(a.get(uri).await).await;
        assert!(page.contains("<html"), "{uri}");
        let findings = oc_check::check_html_for(&page, "http://localhost:8080");
        assert!(findings.is_empty(), "{uri}: {findings:?}");
    }
}
