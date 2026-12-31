//! What the pages show of the checks, and how the owner marks them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Response, StatusCode, header};
use kuang::checks::Wordings;
use kuang::config::Settings;
use kuang::store::{
    CheckAnswer, Judged, NewCheck, NewMessage, NewTask, NewWorker, Origin, Parent, Question, Role, RunStatus, Spawned,
    StepEnd, StepKind, StepStatus, Store, TaskMode, Usage, Verdict,
};
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use serde_json::{Value, json};
use support::api::Stream;
use support::model_server::{ModelServer, Reply};
use support::{App, app_with, body};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

const LINE: &str = "A check found no sign that this was done: a task or reminder was set or changed.";

/// The owner with a thread.
struct Garden {
    a: App,
    store: Store,
    server: ModelServer,
    thread: i64,
}

async fn garden() -> Garden {
    garden_with(|_| {}).await
}

async fn garden_with(change: impl FnOnce(&mut Settings)) -> Garden {
    let server = ModelServer::start().await;
    let url = server.url();
    let mut a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        change(s);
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

/// Creates her, with a thread of her own. The owner stays signed in.
async fn guest(g: &Garden) -> i64 {
    let password = Some("pw-eve-12345");
    users::create(&g.a.st.pool, "eve", "Eve", false, password, OffsetDateTime::now_utc()).await.unwrap();
    g.store.thread(user(&g.a, "eve").await, Some("hall"), Origin::Web).await.unwrap().id
}

fn message(role: Role, text: &str) -> NewMessage {
    NewMessage { role, content: text.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

fn end(output: &str) -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: output.into(),
        backend: Some("local".into()),
        usage: Usage::default(),
        outside: false,
        elapsed: Duration::ZERO,
    }
}

fn check(question: Question, answer: CheckAnswer) -> NewCheck {
    NewCheck {
        question,
        wording: "w".into(),
        evidence: "The answer: done.".into(),
        answer,
        judge: (answer != CheckAnswer::Unknown).then_some(Judged::Language),
        backend: Some("local".into()),
        model: Some("m".into()),
        language_answer: Some(answer),
        reason: None,
        decision_model: None,
        probabilities: None,
    }
}

fn claim() -> NewCheck {
    check(Question::ClaimedTask, CheckAnswer::Yes)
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
        let r = self.a.req("POST", uri).header(header::ACCEPT, "text/html");
        let r = r.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        self.a.send(r.body(form.to_owned().into()).unwrap()).await
    }

    /// Gives where the browser goes then.
    async fn mark(&self, check: i64, form: &str) -> String {
        let res = self.press(&format!("/checks/{check}/mark"), form).await;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        res.headers()[header::LOCATION].to_str().unwrap().to_owned()
    }

    async fn live(&self) -> Stream {
        let mut stream = Stream::read(self.a.get(&format!("/threads/{}/live", self.thread)).await);
        assert_eq!(stream.next().await.unwrap().0, "thread");
        stream
    }

    async fn say(&self, run: i64, text: &str) -> i64 {
        let step = self.store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await;
        let said = vec![message(Role::Assistant, text)];
        self.store.end_step_with_ids(step.unwrap().id, end(""), said).await.unwrap().unwrap()[0]
    }

    /// Gives the ids of the checks.
    async fn judge(&self, run: i64, message: i64, checks: Vec<NewCheck>, verdict: Option<Verdict>) -> Vec<i64> {
        let input = json!({ "message": message });
        let step = self.store.begin_step(run, StepKind::Check, StepStatus::Started, "check", None, &input).await;
        let count = checks.len() as u32;
        let said: Vec<String> = checks.iter().map(|check| format!("{}: {}", check.question, check.answer)).collect();
        let verdict = verdict.map(|verdict| (verdict, checks[0].reason.clone()));
        assert!(self.store.end_check(step.unwrap().id, end(&said.join(", ")), checks, verdict, None).await.unwrap());
        let saved = "SELECT id FROM (SELECT id FROM checks ORDER BY id DESC LIMIT ?) ORDER BY id";
        sqlx::query_scalar(saved).bind(count).fetch_all(&self.a.st.pool).await.unwrap()
    }

    /// A run of the thread that has ended with an answer. Gives the run, the message and the checks.
    async fn answered(&self, thread: i64, text: &str, checks: Vec<NewCheck>) -> (i64, i64, Vec<i64>) {
        let run = self.store.enqueue(thread, message(Role::User, "go")).await.unwrap().id;
        let id = self.say(run, text).await;
        let checks = self.judge(run, id, checks, None).await;
        self.store.end_run(run, RunStatus::Done, None).await.unwrap();
        (run, id, checks)
    }

    /// One that is done, with the check of its result.
    async fn worker(&self, answer: CheckAnswer, reason: &str) -> (i64, i64) {
        let parent = self.store.enqueue(self.thread, message(Role::User, "go")).await.unwrap().id;
        let worker = NewWorker {
            parent: Parent::Call { run: parent, message: 1, call: "c".into() },
            objective: "Dig.".into(),
            context: None,
            profile: "researcher".into(),
            seconds: 300,
            needs: Vec::new(),
            not_before: None,
            run_if_failed: false,
            outside: false,
        };
        let Spawned::New(worker) = self.store.spawn(worker).await.unwrap() else { panic!("spawned before") };
        self.sql(&format!("UPDATE runs SET status = 'running' WHERE id = {worker}")).await;
        let result = self.say(worker, "Dug.").await;
        let verdict = match answer {
            CheckAnswer::Met => Verdict::Met,
            CheckAnswer::NotMet => Verdict::NotMet,
            CheckAnswer::Blocked => Verdict::Blocked,
            _ => Verdict::Unknown,
        };
        let check = NewCheck { reason: Some(reason.into()), ..check(Question::Objective, answer) };
        let checks = self.judge(worker, result, vec![check], Some(verdict)).await;
        self.store.end_run(worker, RunStatus::Done, None).await.unwrap();
        (worker, checks[0])
    }

    async fn sql(&self, query: &str) {
        sqlx::query(sqlx::AssertSqlSafe(query.to_owned())).execute(&self.a.st.pool).await.unwrap();
    }

    async fn marks(&self) -> Vec<Option<CheckAnswer>> {
        sqlx::query_scalar("SELECT mark FROM checks ORDER BY id").fetch_all(&self.a.st.pool).await.unwrap()
    }
}

/// The part of a page from the first of these texts up to the second.
fn between<'a>(page: &'a str, from: &str, to: &str) -> &'a str {
    let start = page.find(from).unwrap_or_else(|| panic!("no {from} in {page}"));
    page[start..].split_once(to).unwrap_or_else(|| panic!("no {to} after {from} in {page}")).0
}

/// The numbers in a row of the table.
fn cells(row: &str) -> Vec<&str> {
    row.split("<td class=\"oc-num\">").skip(1).map(|cell| cell.split_once('<').unwrap().0).collect()
}

fn item(page: &str, check: i64) -> &str {
    between(page, &format!("<li id=\"check-{check}\""), "</li>")
}

/// The numbers of the checks on a page, in their order.
fn listed(page: &str) -> Vec<i64> {
    page.split("<li id=\"check-").skip(1).map(|rest| rest.split_once('"').unwrap().0.parse().unwrap()).collect()
}

async fn next(stream: &mut Stream) -> (String, String) {
    let next = tokio::time::timeout(Duration::from_secs(10), stream.next()).await;
    next.expect("the page is told nothing").unwrap()
}

async fn until_shown(stream: &mut Stream, wanted: &str) -> Vec<(String, String)> {
    let mut pieces = Vec::new();
    while pieces.last().is_none_or(|(_, piece): &(String, String)| !piece.contains(wanted)) {
        pieces.push(next(stream).await);
    }
    pieces
}

#[tokio::test]
async fn a_check_is_listed_with_both_judges_its_evidence_and_its_run() {
    let g = garden_with(|s| s.checks.answers = true).await;
    let both = NewCheck {
        reason: Some("set the reminder".into()),
        evidence: "The user: wake me.\n\nThe answer: I have set the reminder.".into(),
        decision_model: Some("kev-4b".into()),
        probabilities: Some(BTreeMap::from([("yes".to_owned(), 0.234)])),
        ..claim()
    };
    let (run, _, checks) = g.answered(g.thread, "I have set the reminder.", vec![both]).await;

    let page = g.page("/checks").await;

    let item = item(&page, checks[0]);
    for wanted in [
        "Claims a change of a task",
        "Does the answer say that a task or reminder was set or changed, although none was?",
        "Language model local: Yes",
        "Decision model kev-4b: No (yes 23%)",
        "set the reminder",
        &format!("<summary>Evidence<span class=\"oc-sr-only\"> of check {}</span></summary>", checks[0]),
        "The user: wake me.\n\nThe answer: I have set the reminder.",
        &format!("href=\"/runs/{run}\""),
    ] {
        assert!(item.contains(wanted), "no {wanted} in {item}");
    }
    assert!(item.contains("value=\"yes\">Right<") && item.contains("value=\"no\">Wrong<"), "{item}");
    assert!(g.chat().await.contains("<a href=\"/checks\">Checks</a>"));
    assert!(!page.contains("Checks are off.") && garden().await.page("/checks").await.contains("Checks are off."));
}

#[tokio::test]
async fn evidence_and_reasons_are_escaped_and_show_what_is_hidden() {
    let g = garden().await;
    let nasty = "</pre><script>alert(1)</script> \u{202e}olleh";
    let check = NewCheck { evidence: nasty.into(), reason: Some(nasty.into()), ..claim() };
    let (run, ..) = g.answered(g.thread, "Done.", vec![check]).await;
    let (worker, _) = g.worker(CheckAnswer::NotMet, nasty).await;

    for uri in ["/checks".to_owned(), format!("/runs/{run}"), format!("/runs/{worker}")] {
        let page = g.page(&uri).await;
        assert!(!page.contains("<script>alert") && !page.contains("</pre><script"), "{uri}: {page}");
    }
    let page = g.page("/checks").await;
    assert_eq!(page.matches("&lt;script&gt;alert(1)").count(), 3, "{page}");
    assert_eq!(page.matches("U+202E").count(), 3, "{page}");
    assert!(!page.contains('\u{202e}'));
}

#[tokio::test]
async fn a_guest_finds_no_checks_and_can_mark_none() {
    let mut g = garden().await;
    let hall = guest(&g).await;
    let (_, message, checks) = g.answered(hall, "I have set the reminder.", vec![claim()]).await;
    g.a.sign_in("eve").await;

    for uri in ["/checks", "/checks?only=flagged"] {
        assert_eq!(g.a.get(uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
    }
    let res = g.press(&format!("/checks/{}/mark", checks[0]), "answer=no").await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    assert_eq!(g.marks().await, [None]);
    let chat = g.page(&format!("/threads/{hall}")).await;
    // She is told of it all the same.
    let line = between(&chat, &format!("id=\"mark-{message}\""), "</p>");
    assert!(line.contains(LINE) && !line.contains("href"), "{line}");
    assert!(!chat.contains("/checks"), "{chat}");
}

/// Their evidence holds what a guest has written.
#[tokio::test]
async fn the_owner_neither_sees_nor_counts_nor_marks_the_checks_of_guests() {
    let g = garden().await;
    let hall = guest(&g).await;
    let of_guest = || NewCheck { evidence: "a secret of Eve".into(), ..claim() };
    let unknown =
        || NewCheck { evidence: "a secret of Eve".into(), ..check(Question::ClaimedTask, CheckAnswer::Unknown) };
    let disagreeing = || NewCheck {
        decision_model: Some("kev-4b".into()),
        probabilities: Some(BTreeMap::from([("yes".to_owned(), 0.1)])),
        ..of_guest()
    };
    let eves = g.answered(hall, "Done.", vec![of_guest()]).await.2[0];
    assert!(g.page("/checks").await.contains("No checks yet."));

    let mut own = Vec::new();
    for index in 0..25 {
        own.extend(g.answered(g.thread, "Done.", vec![claim()]).await.2);
        let theirs = if index % 2 == 0 { unknown() } else { disagreeing() };
        let theirs = g.answered(hall, "Done.", vec![theirs]).await.2[0];
        if index % 3 == 0 {
            g.sql(&format!("UPDATE checks SET mark = 'yes', marked_at = created_at WHERE id = {theirs}")).await;
        }
    }
    own.reverse();

    let page = g.page("/checks").await;
    assert_eq!(listed(&page), own[..20]);
    assert!(!page.contains("a secret of Eve"));
    let second = g.page(&format!("/checks?before={}", own[19])).await;
    assert_eq!(listed(&second), own[20..]);
    assert!(!second.contains("Older checks"));
    let row = between(&page, "<th scope=\"row\">Claims a change of a task</th>", "</tr>");
    assert_eq!(cells(row), ["25", "25", "0", "–", "–"]);
    for (only, wanted) in
        [("flagged", &own[..20]), ("unmarked", &own[..20]), ("unknown", &[]), ("disagreeing", &[]), ("marked", &[])]
    {
        assert_eq!(listed(&g.page(&format!("/checks?only={only}")).await), wanted, "{only}");
    }

    let before = g.marks().await;
    for id in [eves, 9999] {
        let page = g.page(&format!("/checks?marked={id}")).await;
        assert!(!page.contains(&format!("Check {id} ")), "{page}");
        for form in ["answer=no", "answer="] {
            let res = g.press(&format!("/checks/{id}/mark"), form).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{id} {form}");
        }
    }
    assert_eq!(g.marks().await, before);
}

#[tokio::test]
async fn the_link_of_a_confirmed_check_no_longer_asks() {
    let g = garden().await;
    let two = vec![claim(), check(Question::ClaimedLookup, CheckAnswer::Yes)];
    let (.., checks) = g.answered(g.thread, "Done.", two).await;
    let asks = |chat: &str| {
        let line = between(chat, "id=\"check-of-", "</p>").to_owned();
        let place = between(&line, "#check-", "\"").trim_start_matches("#check-").parse::<i64>().unwrap();
        (line.contains("Is the check right?"), line.contains("You have confirmed this"), place)
    };
    assert_eq!(asks(&g.chat().await), (true, false, checks[1]));
    g.mark(checks[1], "answer=yes").await;
    // One is left to be marked.
    assert_eq!(asks(&g.chat().await), (true, false, checks[0]));
    g.mark(checks[0], "answer=yes").await;
    assert_eq!(asks(&g.chat().await), (false, true, checks[1]));
}

#[tokio::test]
async fn the_page_of_a_run_speaks_of_a_correction_only_if_there_was_one() {
    let g = garden().await;
    let run = g.store.enqueue(g.thread, message(Role::User, "go")).await.unwrap().id;
    let answer = g.say(run, "Done.").await;
    let input = json!({ "message": answer });
    let step = g.store.begin_step(run, StepKind::Check, StepStatus::Started, "check", None, &input).await.unwrap().id;
    assert!(g.store.end_check(step, end("repeated"), Vec::new(), None, None).await.unwrap());
    let uri = format!("/runs/{run}");
    let page = g.page(&uri).await;
    assert!(page.contains("The answer was given before.") && !page.contains("asked to put this right"), "{page}");
    g.sql(&format!("UPDATE steps SET corrected = 1 WHERE id = {step}")).await;
    assert!(g.page(&uri).await.contains("The model was asked to put this right."));
}

#[tokio::test]
async fn a_blocked_worker_is_counted_as_blocked_and_not_as_something_found() {
    let g = garden().await;
    let (_, blocked) = g.worker(CheckAnswer::Blocked, "The gate is locked.").await;
    let (_, not_met) = g.worker(CheckAnswer::NotMet, "No hole.").await;
    let page = g.page("/checks").await;
    let row = between(&page, "<th scope=\"row\">Objective of a worker", "</tr>");
    assert_eq!(cells(row)[..2], ["2", "1"], "{row}");
    assert!(row.contains("1 blocked"), "{row}");
    assert!(item(&page, blocked).contains("Blocked"));
    assert_eq!(listed(&g.page("/checks?only=flagged").await), [not_met]);
}

#[tokio::test]
async fn a_number_with_a_sign_is_written_without_it() {
    let g = garden().await;
    let id = g.answered(g.thread, "Done.", vec![claim()]).await.2[0];
    let page = g.page("/checks?before=%2B100").await;
    assert!(page.contains("name=\"before\" value=\"100\""), "{page}");
    assert_eq!(g.mark(id, "answer=no&before=%2B100").await, format!("/checks?before=100&marked={id}#check-{id}"));
}

#[tokio::test]
async fn a_mark_from_another_site_is_refused() {
    let g = garden().await;
    let (.., checks) = g.answered(g.thread, "Done.", vec![claim()]).await;
    let mark = format!("/checks/{}/mark", checks[0]);
    let form = "application/x-www-form-urlencoded";
    let mut from_elsewhere =
        g.a.req("POST", &mark).header(header::CONTENT_TYPE, form).body("answer=no".into()).unwrap();
    from_elsewhere.headers_mut().insert(header::ORIGIN, "https://evil.example".parse().unwrap());

    assert_eq!(g.a.send(from_elsewhere).await.status(), StatusCode::FORBIDDEN);

    assert_eq!(g.marks().await, [None]);
}

#[tokio::test]
async fn a_mark_can_be_given_changed_and_taken_back() {
    let g = garden().await;
    let (.., checks) = g.answered(g.thread, "Done.", vec![claim()]).await;
    let id = checks[0];

    let place = g.mark(id, "answer=yes&question=&only=&before=").await;
    assert_eq!(place, format!("/checks?marked={id}#check-{id}"));
    let page = g.page(&place).await;
    let marked = item(&page, id);
    assert!(marked.contains("marked as right") && !marked.contains(">Right<"), "{marked}");
    assert!(marked.contains(">Wrong<") && marked.contains(">Take back<"), "{marked}");
    assert_eq!(g.marks().await, [Some(CheckAnswer::Yes)]);

    g.mark(id, "answer=no").await;
    let page = g.page("/checks").await;
    let marked = item(&page, id);
    assert!(marked.contains("marked as wrong") && marked.contains(">Right<"), "{marked}");

    g.mark(id, "answer=").await;
    let page = g.page("/checks").await;
    let marked = item(&page, id);
    assert!(marked.contains(">Right<") && marked.contains(">Wrong<") && !marked.contains("marked as"), "{marked}");
    assert_eq!(g.marks().await, [None]);

    for (form, status) in [("answer=met", 422), ("answer=unknown", 422), ("answer=perhaps", 422)] {
        assert_eq!(g.press(&format!("/checks/{id}/mark"), form).await.status(), status, "{form}");
    }
    assert_eq!(g.press("/checks/999/mark", "answer=no").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(g.marks().await, [None]);
}

#[tokio::test]
async fn a_mark_that_takes_the_check_off_the_page_says_so_with_a_way_back() {
    let g = garden().await;
    let mut ids = Vec::new();
    for _ in 0..2 {
        ids.extend(g.answered(g.thread, "Done.", vec![claim()]).await.2);
    }

    let place = g.mark(ids[1], "answer=no&question=claimed_task&only=unmarked&before=").await;

    assert_eq!(place, format!("/checks?question=claimed_task&only=unmarked&marked={0}#check-{0}", ids[1]));
    let page = g.page(&place).await;
    assert_eq!(listed(&page), [ids[0]]);
    let notice = between(&page, &format!("id=\"check-{}\"", ids[1]), "</form>");
    assert!(notice.contains(&format!("Check {} is marked as wrong", ids[1])), "{notice}");
    assert!(notice.contains(">Take back<") && notice.contains("name=\"only\" value=\"unmarked\""), "{notice}");
    g.mark(ids[1], "answer=").await;
    let page = g.page(&format!("/checks?only=marked&marked={}", ids[1])).await;
    assert!(page.contains(&format!("Check {} is not marked.", ids[1])), "{page}");
    g.mark(ids[1], "answer=no").await;
    // Who comes later is not told.
    assert!(!g.page("/checks?only=unmarked").await.contains("is marked as wrong"));
}

#[tokio::test]
async fn an_unknown_answer_and_an_objective_are_marked_with_the_right_one() {
    let g = garden().await;
    g.answered(g.thread, "Done.", vec![check(Question::ClaimedTask, CheckAnswer::Unknown)]).await;
    let (_, objective) = g.worker(CheckAnswer::NotMet, "No hole.").await;

    let page = g.page("/checks").await;

    let unknown = item(&page, objective - 1);
    assert!(unknown.contains("No usable answer"), "{unknown}");
    assert!(unknown.contains("value=\"yes\">Yes<") && unknown.contains("value=\"no\">No<"), "{unknown}");
    let of_worker = item(&page, objective);
    for button in ["value=\"met\">Goal reached<", "value=\"not_met\">Goal not reached<", "value=\"blocked\">Blocked<"] {
        assert!(of_worker.contains(button), "no {button} in {of_worker}");
    }
    g.mark(objective, "answer=blocked").await;
    let page = g.page("/checks").await;
    assert!(item(&page, objective).contains("marked: Blocked"), "{page}");
}

#[tokio::test]
async fn a_mark_on_an_objective_changes_what_the_pages_say_of_the_worker() {
    let g = garden_with(|s| s.checks.workers = true).await;
    let (worker, check) = g.worker(CheckAnswer::NotMet, "There is no hole.").await;
    let task = NewTask {
        thread: g.thread,
        content: "Dig".into(),
        schedule: None,
        mode: TaskMode::AutonomousNotify,
        prompt: Some("Dig".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    g.store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap();
    g.sql(&format!("UPDATE tasks SET last_result = 'Dug.', fired = 1, result_worker = {worker}")).await;
    let workflow = g.store.worker(worker).await.unwrap().unwrap().workflow;
    let pages = [format!("/runs/{worker}"), format!("/workflows/{workflow}"), "/tasks".into()];
    for uri in &pages {
        let page = g.page(uri).await;
        assert!(page.contains("Goal not reached") && page.contains("There is no hole."), "{uri}: {page}");
    }
    let mut live = g.live().await;

    g.mark(check, "answer=met").await;

    for uri in &pages {
        let page = g.page(uri).await;
        // The reason belongs to a verdict that no longer holds.
        assert!(page.contains("Goal reached") && !page.contains("There is no hole."), "{uri}: {page}");
    }
    assert!(g.page("/checks").await.contains("There is no hole."));
    // The chat has no answer of the worker, and nothing to change.
    assert!(tokio::time::timeout(Duration::from_millis(300), live.next()).await.is_err());

    g.mark(check, "answer=").await;
    assert!(g.page(&pages[0]).await.contains("There is no hole."));
}

#[tokio::test]
async fn the_finding_of_the_last_result_of_a_task_is_shown_as_far_as_it_was_checked() {
    let g = garden().await;
    let (worker, _) = g.worker(CheckAnswer::Unknown, "No judge gave a usable answer.").await;
    let task = NewTask {
        thread: g.thread,
        content: "Dig".into(),
        schedule: None,
        mode: TaskMode::AutonomousNotify,
        prompt: Some("Dig".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    g.store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap();
    g.sql(&format!("UPDATE tasks SET last_result = 'Dug.', fired = 1, result_worker = {worker}")).await;
    let token = support::api::token(&g.a, "alice").await;
    let workflow = g.store.worker(worker).await.unwrap().unwrap().workflow;

    // Checks are off here, so nobody expects one, and the API says what the pages say.
    for uri in ["/tasks".to_owned(), format!("/runs/{worker}"), format!("/workflows/{workflow}")] {
        let page = g.page(&uri).await;
        assert!(!page.contains("Not checked") && !page.contains("No judge gave"), "{uri}: {page}");
    }
    for (uri, at, name) in [
        ("/api/v1/tasks".to_owned(), "/0", "result_reason"),
        (format!("/api/v1/threads/{}/workers", g.thread), "/0", "reason"),
        (format!("/api/v1/workflows/{workflow}"), "/workers/0", "reason"),
        (format!("/api/v1/runs/{worker}"), "", "reason"),
    ] {
        let answer = support::api::json(support::api::get(&g.a, &uri, &token).await).await;
        assert_eq!(answer.pointer(at).unwrap()[name], Value::Null, "{uri}: {answer}");
    }
}

#[tokio::test]
async fn a_claim_is_told_below_its_answer_until_the_owner_marks_the_check_as_wrong() {
    let g = garden().await;
    let checks = vec![check(Question::ClaimedLookup, CheckAnswer::No), claim()];
    let (run, message, checks) = g.answered(g.thread, "I have set the reminder.", checks).await;
    let chat = g.chat().await;
    let (_, after) = chat.split_once("I have set the reminder.").unwrap();
    let line = between(after, &format!("id=\"mark-{message}\""), "</p>");
    assert!(line.contains(LINE), "{line}");
    let link = format!("href=\"/checks?only=flagged&#38;before={}#check-{}\"", checks[1] + 1, checks[1]);
    assert!(line.contains(&link), "no {link} in {line}");
    assert_eq!(listed(&g.page(&format!("/checks?only=flagged&before={}", checks[1] + 1)).await), [checks[1]]);
    let mut live = g.live().await;

    g.mark(checks[1], "answer=no").await;

    let (name, turn) = next(&mut live).await;
    assert_eq!(name, "turn");
    assert!(turn.contains(&format!("id=\"run-{run}\"")) && !turn.contains("A check found"), "{turn}");
    assert!(!g.chat().await.contains("A check found"));

    g.mark(checks[1], "answer=").await;
    let (_, turn) = next(&mut live).await;
    assert!(turn.contains(LINE), "{turn}");
    assert!(g.chat().await.contains(LINE));
}

#[tokio::test]
async fn the_line_names_each_claim_in_words() {
    let g = garden().await;
    let yes = |question| check(question, CheckAnswer::Yes);
    let said = [
        (Question::ClaimedWorker, "a worker was started"),
        (Question::ClaimedTask, "a task or reminder was set or changed"),
        (Question::ClaimedLookup, "something was looked up in a file, with a command or on the web"),
        (Question::ClaimedChange, "a file was written or a command was run"),
        (Question::EmptyPromise, "what the answer says will happen now"),
    ];
    for (question, words) in said {
        g.answered(g.thread, "Done.", vec![yes(question)]).await;
        let line = format!("A check found no sign that this was done: {words}.");
        assert!(g.chat().await.contains(&line), "{line}");
    }
    g.answered(g.thread, "Done.", vec![yes(Question::ClaimedWorker), yes(Question::ClaimedChange)]).await;
    let both = "done: a worker was started; a file was written or a command was run.";
    assert!(g.chat().await.contains(both));
}

#[tokio::test]
async fn an_older_page_has_the_line_and_an_open_one_does_not_get_the_turn() {
    let g = garden().await;
    let (_, message, checks) = g.answered(g.thread, "I have set the reminder.", vec![claim()]).await;
    let mut last = 0;
    for _ in 0..50 {
        last = g.answered(g.thread, "Hello.", Vec::new()).await.0;
    }
    assert!(!g.chat().await.contains(LINE));
    let older = g.page(&format!("/threads/{}?before={}", g.thread, last - 49)).await;
    assert!(older.contains(&format!("id=\"mark-{message}\"")) && older.contains(LINE), "{older}");
    let mut live = g.live().await;

    g.mark(checks[0], "answer=yes").await;

    // It would stand between the newest turns, with a gap that nobody sees.
    let told = tokio::time::timeout(Duration::from_millis(300), live.next()).await;
    assert!(told.is_err(), "{told:?}");
}

#[tokio::test]
async fn a_page_says_that_a_check_runs_and_a_correction_takes_the_line_away() {
    let g = garden_with(|s| s.checks.answers = true).await;
    let mut live = g.live().await;
    let (judged, corrected) = (CancellationToken::new(), CancellationToken::new());
    let verdict =
        |quote: &str, verdict: &str| json!({"claimed_task": {"quote": quote, "verdict": verdict}}).to_string();
    g.server.reply(Reply::Text("I have set the reminder.".into()));
    g.server.reply(Reply::Once(judged.clone(), verdict("set the reminder", "yes")));
    g.server.reply(Reply::Once(corrected.clone(), "No, I have not.".into()));
    g.server.reply(Reply::Text(verdict("", "no")));
    let sent = g.a.post(&format!("/threads/{}/messages", g.thread), "text=wake+me").await;
    let sent = body(sent).await;
    let run: i64 = between(&sent, "id=\"run-", "\" ").strip_prefix("id=\"run-").unwrap().parse().unwrap();

    let pieces = until_shown(&mut live, "Checking the answer").await;
    let turn = &pieces.last().unwrap().1;
    // Beside the link that is there before and after, so that nothing moves.
    let row = between(turn, "class=\"kg-steps\"", "</p>");
    assert!(row.contains("Checking the answer") && !turn.contains("Working"), "{turn}");
    let answered = pieces.iter().filter(|(name, piece)| name == "turn" && piece.contains("I have set the reminder."));
    assert!(answered.clone().all(|(_, piece)| !piece.contains("Working")), "{pieces:?}");
    assert!(g.chat().await.contains("Checking the answer"));
    assert!(g.page(&format!("/runs/{run}")).await.contains("Checking the answer"));

    judged.cancel();
    let pieces = until_shown(&mut live, "A check found").await;
    let turn = &pieces.last().unwrap().1;
    assert!(turn.contains(LINE) && !turn.contains("Checking the answer"), "{turn}");
    let (name, said) = next(&mut live).await;
    assert_eq!((name.as_str(), said.as_str()), ("say", LINE));

    corrected.cancel();
    let pieces = until_shown(&mut live, "Kuang: No, I have not.").await;
    let (_, turn) = pieces.iter().rfind(|(name, _)| name == "turn").unwrap();
    assert!(turn.contains("I have set the reminder.") && !turn.contains("A check found"), "{turn}");
    until_shown(&mut live, "kg-context").await;
    let chat = g.chat().await;
    assert!(!chat.contains("A check found") && !chat.contains("Checking the answer"), "{chat}");
    // On the page of the checks it stays.
    assert!(g.page("/checks").await.contains("The model was asked to put this right."));
}

#[tokio::test]
async fn the_page_of_a_run_says_in_words_what_its_checks_have_found() {
    let g = garden().await;
    let checks = vec![claim(), check(Question::ClaimedLookup, CheckAnswer::No)];
    let (run, _, checks) = g.answered(g.thread, "Done.", checks).await;
    g.mark(checks[0], "answer=no").await;

    let page = g.page(&format!("/runs/{run}")).await;

    let (_, step) = page.split_once("Check of the answer").unwrap();
    for wanted in ["<dt>Claims a change of a task</dt>", "Yes, marked as wrong", "<dt>Claims a lookup</dt>", "/checks?"]
    {
        assert!(step.contains(wanted), "no {wanted} in {step}");
    }
    assert!(!step.contains("claimed_task") && !step.contains("<dt class=\"oc-muted\">message</dt>"), "{step}");
    let (worker, _) = g.worker(CheckAnswer::Blocked, "The gate is locked.").await;
    let page = g.page(&format!("/runs/{worker}")).await;
    assert!(page.split_once("Check of the result").unwrap().1.contains("Blocked"), "{page}");
}

#[tokio::test]
async fn checks_are_filtered_and_come_in_pages_of_20() {
    let g = garden().await;
    let mut ids = Vec::new();
    for _ in 0..25 {
        ids.extend(g.answered(g.thread, "Done.", vec![claim()]).await.2);
    }
    let unknown = check(Question::EmptyPromise, CheckAnswer::Unknown);
    let other = g.answered(g.thread, "Done.", vec![unknown]).await.2[0];
    ids.reverse();

    let first = g.page("/checks?question=claimed_task&only=flagged").await;
    assert_eq!(listed(&first), ids[..20]);
    let older = format!("/checks?question=claimed_task&only=flagged&before={}", ids[19]);
    assert!(first.contains(&format!("<a href=\"{}\">Older checks</a>", older.replace('&', "&#38;"))), "{first}");
    assert!(!first.contains("Newest checks"), "{first}");
    let second = g.page(&older).await;
    assert_eq!(listed(&second), ids[20..]);
    assert!(second.contains("Newest checks</a>") && !second.contains("Older checks"), "{second}");
    assert_eq!(listed(&g.page("/checks?question=&only=unknown&before=").await), [other]);
    assert!(g.page("/checks?only=marked").await.contains("There are no such checks."));
    for uri in ["/checks?question=x", "/checks?only=x", "/checks?before=x"] {
        assert_eq!(g.a.get(uri).await.status(), StatusCode::NOT_FOUND, "{uri}");
    }
}

#[tokio::test]
async fn checks_are_counted_by_question() {
    let g = garden().await;
    assert!(g.page("/checks").await.contains("No checks yet."));
    let compared = |yes: f64| NewCheck {
        decision_model: Some("kev-4b".into()),
        probabilities: Some(BTreeMap::from([("yes".to_owned(), yes)])),
        ..claim()
    };
    let mut ids = Vec::new();
    for check in [compared(0.9), compared(0.1), claim(), check(Question::ClaimedTask, CheckAnswer::Unknown)] {
        ids.extend(g.answered(g.thread, "Done.", vec![check]).await.2);
    }
    g.mark(ids[0], "answer=yes").await;
    g.mark(ids[1], "answer=no").await;
    g.mark(ids[3], "answer=no").await;

    let page = g.page("/checks").await;

    let row = between(&page, "<th scope=\"row\">Claims a change of a task</th>", "</tr>");
    // All, found, without an answer, right of those that were marked, and equal of those that were compared.
    assert_eq!(cells(row), ["4", "3", "1", "1 of 2", "1 of 2"]);
}

#[tokio::test]
async fn the_page_says_whether_the_decision_model_counts_and_where_it_has_a_threshold() {
    let g = garden().await;
    assert!(!g.page("/checks").await.contains("Decision model"));
    let settings = |active: bool| {
        let text = format!(
            "format = \"systemone\"\nbase_url = \"http://127.0.0.1:9/v1\"\nmodel = \"kev-<4b>\"\nactive = {active}\n"
        );
        Some(toml::from_str(&text).unwrap())
    };
    let g = garden_with(|s| s.decision = settings(false)).await;
    let page = g.page("/checks").await;
    assert!(page.contains("kev-&lt;4b&gt;") || page.contains("kev-&#60;4b&#62;"), "{page}");
    assert!(page.contains("Not active: its answers are only saved beside those of the language model."), "{page}");

    let g = garden_with(|s| s.decision = settings(true)).await;
    let wordings = Wordings::load(tempfile::tempdir().unwrap().path()).unwrap();
    let (task, lookup) = (Question::ClaimedTask, Question::ClaimedLookup);
    g.store.save_threshold("kev-<4b>", task, wordings.hash(task), 0.85, 60).await.unwrap();
    // Measured with another wording, so it does not hold.
    g.store.save_threshold("kev-<4b>", lookup, "old", 0.7, 60).await.unwrap();
    let page = g.page("/checks").await;
    let active = "Active: its likeliest answer counts, or one from the threshold on where that was measured. What it does \
                  not answer goes to the language model.";
    assert!(page.contains(active), "{page}");
    assert!(page.contains("Claims a change of a task (85%)"), "{page}");
    let without = between(&page, "<dt>No threshold</dt>", "</dd>");
    assert!(without.contains("Claims a lookup") && !without.contains("Claims a change of a task"), "{without}");
}

#[tokio::test]
async fn the_page_lists_what_has_changed_a_threshold_and_undoes_it() {
    let g = garden().await;
    g.store.save_threshold("kev-4b", Question::Answered, "w", 0.7, 50).await.unwrap();
    let change = g.store.changes(1, None).await.unwrap()[0].id;
    let page = g.page("/checks").await;
    let undo = format!("/changes/{change}/undo");
    for part in ["what counts as yes to answered is now 70% or more. Before: its likeliest answer.", &undo] {
        assert!(page.contains(part), "{part}: {page}");
    }
    let res = g.a.post(&undo, "").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let place = res.headers()[header::LOCATION].to_str().unwrap().to_owned();
    assert!(place.starts_with("/checks"), "{place}");
    g.page(&place).await;
    let value: Option<f64> = sqlx::query_scalar("SELECT value FROM thresholds").fetch_one(&g.a.st.pool).await.unwrap();
    assert_eq!(value, None);
    let res = g.a.post(&undo, "").await;
    assert_eq!(res.status(), StatusCode::CONFLICT);
    assert!(body(res).await.contains("<h1 class=\"oc-text-page\">Checks</h1>"));
}
