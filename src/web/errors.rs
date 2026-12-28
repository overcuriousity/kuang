use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use oc_kit::prefs::{Prefs, PrefsSource};
use oc_kit::ui::{Html, Page, Profile, TopBar};

use crate::state::{AppState, BRANDING};

fn page(st: &AppState, status: StatusCode, message: &str, reference: Option<&str>) -> Response {
    let reference = reference
        .map(|r| format!("<p class=\"oc-secondary\">Reference <code class=\"oc-mono\">{r}</code></p>"))
        .unwrap_or_default();
    let body = Html::raw(format!(
        "<div class=\"kg-page oc-empty\"><p class=\"oc-text-section\">{}</p>{reference}<a href=\"/\">Back to chat</a></div>",
        askama::filters::escape(message, askama::filters::Html).map(|s| s.to_string()).unwrap_or_default()
    ));
    signed_out(st, status, message, body)
}

/// A page for someone whose session is not known.
pub(super) fn signed_out(st: &AppState, status: StatusCode, title: &str, body: Html) -> Response {
    let top = TopBar::new(BRANDING, "/", Prefs::default(), None);
    let mut page = Page::new(title, Profile::Workbench, top, body, PrefsSource::Local);
    page.extra_css = vec![st.assets.url("kuang.css")];
    (status, page).into_response()
}

pub async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Page not found.").into_response()
}

/// Turns plain-text errors into the shared error page for browser navigations; htmx and API clients keep the one-line
/// text.
pub async fn html_errors(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let wants_html =
        req.headers().get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("text/html"))
            && !req.headers().contains_key("hx-request");
    let path = req.uri().path().to_owned();
    let res = next.run(req).await;
    let status = res.status();
    let plain = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|c| c.starts_with("text/plain"));
    let worded = matches!(status, StatusCode::FORBIDDEN | StatusCode::CONFLICT);
    if !wants_html || !plain || !(worded || status == StatusCode::NOT_FOUND || status.is_server_error()) {
        return res;
    }
    if status.is_server_error() {
        let reference = oc_kit::identity::password::generate(10);
        tracing::error!(%reference, %path, %status, "request failed");
        return page(&st, status, "Something went wrong.", Some(&reference));
    }
    if worded {
        let sentence = axum::body::to_bytes(res.into_body(), 4096).await.unwrap_or_default();
        return page(&st, status, &String::from_utf8_lossy(&sentence), None);
    }
    page(&st, status, "Page not found.", None)
}
