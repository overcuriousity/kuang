//! A browser without JavaScript, and the store behind its pages.

use axum::body::Body;
use axum::http::{Response, StatusCode, header};
use kuang::config::Settings;
use kuang::store::{NewMessage, Origin, Role, RunStatus, StepEnd, StepKind, StepStatus, Store, Usage};
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use serde_json::json;
use time::OffsetDateTime;

use super::{App, app_with, body};

/// The owner with a thread.
pub struct Garden {
    pub a: App,
    pub store: Store,
    pub thread: i64,
}

pub async fn garden() -> Garden {
    garden_with(|_| {}).await
}

pub async fn garden_with(change: impl FnOnce(&mut Settings)) -> Garden {
    let mut a = app_with(OcConfig::default(), change).await;
    a.sign_in("alice").await;
    let store = Store::new(a.st.pool.clone());
    let owner = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap().id;
    let thread = store.thread(owner, Some("garden <i>"), Origin::Web).await.unwrap().id;
    Garden { a, store, thread }
}

pub fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

pub fn message(role: Role, text: &str) -> NewMessage {
    NewMessage { role, content: text.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

/// Of a step that is done.
pub fn end() -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: String::new(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: std::time::Duration::ZERO,
    }
}

impl Garden {
    /// Signs her in, in the place of the owner.
    pub async fn as_guest(&mut self) {
        users::create(&self.a.st.pool, "eve", "Eve", false, Some("pw-eve-12345"), now()).await.unwrap();
        self.a.sign_in("eve").await;
    }

    pub async fn page(&self, uri: &str) -> String {
        let res = self.a.get(uri).await;
        assert_eq!(res.status(), StatusCode::OK, "{uri}");
        body(res).await
    }

    pub async fn press(&self, uri: &str, form: &str) -> Response<Body> {
        let r = self.a.req("POST", uri).header(header::ACCEPT, "text/html");
        let r = r.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        self.a.send(r.body(form.to_owned().into()).unwrap()).await
    }

    /// Gives the page that the browser goes to then.
    pub async fn done(&self, uri: &str, form: &str) -> String {
        let res = self.press(uri, form).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER, "{uri}");
        let place = res.headers()[header::LOCATION].to_str().unwrap().to_owned();
        self.page(place.split('#').next().unwrap()).await
    }

    /// Gives the page that says why not.
    pub async fn refused(&self, uri: &str, form: &str, status: StatusCode) -> String {
        let res = self.press(uri, form).await;
        assert_eq!(res.status(), status, "{uri}");
        body(res).await
    }

    /// A run of the thread that has ended with an answer. Gives the run, the question and the answer.
    pub async fn answered(&self, asked: &str, answer: &str) -> (i64, i64, i64) {
        let run = self.store.enqueue(self.thread, message(Role::User, asked)).await.unwrap().id;
        let begun = self.store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await;
        let said = vec![message(Role::Assistant, answer)];
        let answer = self.store.end_step_with_ids(begun.unwrap().id, end(), said).await.unwrap().unwrap()[0];
        self.store.end_run(run, RunStatus::Done, None).await.unwrap();
        let asked = "SELECT MIN(id) FROM messages WHERE run_id = ?";
        (run, sqlx::query_scalar(asked).bind(run).fetch_one(&self.a.st.pool).await.unwrap(), answer)
    }

    pub async fn last_change(&self) -> i64 {
        self.store.changes(1, None).await.unwrap()[0].id
    }
}

/// The part of a page from the first of these texts up to the second.
pub fn between<'a>(page: &'a str, from: &str, to: &str) -> &'a str {
    let start = page.find(from).unwrap_or_else(|| panic!("no {from} in {page}"));
    page[start..].split_once(to).unwrap_or_else(|| panic!("no {to} after {from} in {page}")).0
}

/// The entry of a list with this id.
pub fn item<'a>(page: &'a str, id: &str) -> &'a str {
    between(page, &format!("<li id=\"{id}\""), "</li>")
}

/// What stands behind this in the ids of the entries, in their order.
pub fn listed(page: &str, kind: &str) -> Vec<String> {
    let start = format!("<li id=\"{kind}-");
    let rest = page.split(&start).skip(1);
    rest.map(|rest| rest.split_once('"').unwrap().0.to_owned()).collect()
}

/// The floating notices.
pub fn notices(page: &str) -> &str {
    between(page, "id=\"oc-notices\"", "id=\"oc-live\"")
}

#[track_caller]
pub fn has(text: &str, all: &[&str]) {
    for wanted in all {
        assert!(text.contains(wanted), "no {wanted} in {text}");
    }
}
