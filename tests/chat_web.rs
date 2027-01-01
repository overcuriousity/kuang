#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use axum::Extension;
use axum::http::{StatusCode, header};
use kuang::config::{Permission, Settings};
use kuang::store::{Origin, RunStatus, Store, Verdict, VerdictSource};
use kuang::streams::Recheck;
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use serde_json::json;
use support::api::Stream;
use support::engine::{calls, until};
use support::model_server::{ModelServer, Reply};
use support::{App, app_with, body, worker_run};

/// A signed-in owner with an empty thread, whose model is a stand-in server.
async fn chat() -> (App, ModelServer, i64) {
    chat_with(|_| {}).await
}

async fn chat_with(change: impl FnOnce(&mut Settings)) -> (App, ModelServer, i64) {
    let server = ModelServer::start().await;
    let url = server.url();
    let mut a = app_with(OcConfig::default(), |s| {
        s.backends[0].base_url = Some(url);
        s.tools.insert("execute_shell".into(), Permission::Ask);
        change(s);
    })
    .await;
    a.sign_in("alice").await;
    let thread = thread(&a, "alice").await;
    (a, server, thread)
}

async fn a_user(a: &App, name: &str) -> users::User {
    users::by_username(&a.st.pool, name).await.unwrap().unwrap()
}

async fn thread(a: &App, user: &str) -> i64 {
    let user = a_user(a, user).await;
    a.st.service.open_thread(&user, Some("garden"), Origin::Web).await.unwrap().id
}

async fn live(a: &App, thread: i64) -> Stream {
    let mut stream = Stream::read(a.get(&format!("/threads/{thread}/live")).await);
    assert_eq!(stream.next().await.unwrap().0, "thread");
    stream
}

async fn send(a: &App, thread: i64, text: &str) -> String {
    let res = a.post(&format!("/threads/{thread}/messages"), &format!("text={}", encoded(text))).await;
    assert_eq!(res.status(), StatusCode::OK);
    body(res).await
}

fn encoded(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

/// What follows `before` in the page, up to `after`.
fn between<'a>(page: &'a str, before: &str, after: &str) -> &'a str {
    let rest = page.split_once(before).unwrap_or_else(|| panic!("no {before} in {page}")).1;
    rest.split_once(after).unwrap().0
}

fn run_in(html: &str) -> i64 {
    between(html, "id=\"run-", "\"").parse().unwrap()
}

async fn page(a: &App, thread: i64) -> String {
    body(a.get(&format!("/threads/{thread}")).await).await
}

async fn ended(a: &App, run: i64) -> RunStatus {
    reached(a, run, RunStatus::has_ended).await
}

async fn reached(a: &App, run: i64, wanted: impl Fn(RunStatus) -> bool) -> RunStatus {
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    for _ in 0..400 {
        let status = a.st.service.turn(&user, run).await.unwrap().run.status;
        if wanted(status) {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("it did not happen");
}

/// The pieces up to and with the one that shows `wanted`.
async fn until_shown(stream: &mut Stream, wanted: &str) -> Vec<(String, String)> {
    let mut pieces = Vec::new();
    let shown = async {
        while pieces.last().is_none_or(|(_, piece): &(String, String)| !piece.contains(wanted)) {
            pieces.push(stream.next().await.expect("the stream ended first"));
        }
    };
    let shown = tokio::time::timeout(Duration::from_secs(10), shown).await;
    assert!(shown.is_ok(), "no {wanted} in {pieces:#?}");
    pieces
}

/// The text that these pieces add to the draft of the run.
fn written(pieces: &[(String, String)], run: i64) -> String {
    let deltas = pieces.iter().filter(|(name, _)| name == "delta");
    deltas.map(|(_, data)| data.strip_prefix(&format!("{run} ")).unwrap_or_else(|| panic!("{data}"))).collect()
}

/// The step that waits in this piece of the page.
fn waiting(html: &str) -> i64 {
    between(html, "id=\"allow-", "\"").parse().unwrap()
}

#[tokio::test]
async fn a_sent_message_appears_and_its_reply_streams() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    server.reply(Reply::Text("Two **things** are <due>.".into()));

    let sent = send(&a, thread, "what is due?").await;
    assert!(sent.contains("<p class=\"kg-text\">what is due?</p>"), "{sent}");
    let run = run_in(&sent);

    let pieces = until_shown(&mut stream, "Kuang: Two").await;
    assert!(!sent.contains("kg-stop"), "{sent}");
    let draft = written(&pieces, run);
    assert_eq!(draft, "Two **things** are &lt;due&gt;.");
    let [.., (name, turn), said] = pieces.as_slice() else { panic!("{pieces:?}") };
    assert_eq!(name, "turn");
    assert_eq!(run_in(turn), run);
    assert!(turn.contains("Two <strong>things</strong> are &lt;due&gt;.") && !turn.contains("kg-draft"), "{turn}");
    assert_eq!(turn.matches("id=\"message-").count(), 2, "{turn}");
    assert_eq!(*said, ("say".into(), "Kuang: Two **things** are <due>.".into()));

    let (_, last) = until_shown(&mut stream, "kg-context").await.pop().unwrap();
    assert!(!last.contains("Stop</button>") && !last.contains("Working"), "{last}");
}

#[tokio::test]
async fn a_reload_after_a_lost_connection_shows_the_reply_once() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    // Sends "ok" and is then silent for a while.
    server.reply(Reply::Stall(Duration::from_millis(700)));
    let run = run_in(&send(&a, thread, "hello").await);
    until_shown(&mut stream, "ok").await;
    drop(stream);

    // In the middle of the answer: what was written before is not lost, and it is no message yet.
    let mut again = Stream::read(a.get(&format!("/threads/{thread}/live")).await);
    let (name, whole) = again.next().await.unwrap();
    assert_eq!(name, "thread");
    assert!(whole.contains(&format!("id=\"kg-draft-{run}\">ok</p>")), "{whole}");
    assert_eq!(whole.matches("id=\"message-").count(), 1);
    let (_, turn) = until_shown(&mut again, "<p>ok</p>").await.pop().unwrap();
    assert!(!turn.contains("kg-draft"));

    assert_eq!(ended(&a, run).await, RunStatus::Done);
    let whole = Stream::read(a.get(&format!("/threads/{thread}/live")).await).next().await.unwrap().1;
    for html in [page(&a, thread).await, whole] {
        assert_eq!(html.matches("<p>ok</p>").count(), 1, "{html}");
        assert_eq!(html.matches("id=\"message-").count(), 2);
        assert!(!html.contains("kg-draft"));
    }
}

#[tokio::test]
async fn a_reply_between_the_page_and_its_stream_is_not_missed() {
    let (a, server, thread) = chat().await;
    assert!(!page(&a, thread).await.contains("id=\"message-"));
    server.reply(Reply::Text("Done.".into()));
    let run = run_in(&send(&a, thread, "hello").await);
    ended(&a, run).await;

    let first = Stream::read(a.get(&format!("/threads/{thread}/live")).await).next().await.unwrap();

    assert_eq!(first.0, "thread");
    assert_eq!(first.1.matches("<p>Done.</p>").count(), 1, "{}", first.1);
}

#[tokio::test]
async fn a_page_that_falls_behind_gets_the_whole_thread_again() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    server.reply(Reply::Text("word ".repeat(2000)));
    let run = run_in(&send(&a, thread, "go").await);
    ended(&a, run).await;

    let (name, whole) = stream.next().await.unwrap();

    assert_eq!(name, "thread");
    assert_eq!(whole.matches("class=\"oc-prose kg-reply\"").count(), 1);
}

#[tokio::test]
async fn a_message_sent_elsewhere_is_shown_before_its_run_starts() {
    let (a, server, thread) = chat().await;
    server.reply(Reply::Hold(Duration::from_secs(20)));
    let first = run_in(&send(&a, thread, "one").await);
    until(|| !server.requests().is_empty()).await;
    let mut stream = live(&a, thread).await;

    let second = run_in(&send(&a, thread, "two").await);

    let (name, turn) = until_shown(&mut stream, "two</p>").await.pop().unwrap();
    assert_eq!((name.as_str(), run_in(&turn)), ("turn", second));
    assert!(turn.contains("Waiting to start") && turn.contains(&format!("/runs/{first}/cancel")), "{turn}");
}

#[tokio::test]
async fn a_draft_outlives_the_end_of_another_run() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    server.reply(Reply::Stall(Duration::from_secs(5)));
    let first = run_in(&send(&a, thread, "one").await);
    until_shown(&mut stream, "ok").await;
    let second = run_in(&send(&a, thread, "two").await);

    a.post(&format!("/runs/{second}/cancel"), "").await;

    until_shown(&mut stream, "You stopped this answer.").await;
    let whole = Stream::read(a.get(&format!("/threads/{thread}/live")).await).next().await.unwrap().1;
    assert!(whole.contains(&format!("id=\"kg-draft-{first}\">ok</p>")), "{whole}");
}

#[tokio::test]
async fn a_draft_is_dropped_when_the_backend_changes() {
    let (a, server, thread) = chat_with(|s| {
        let second = kuang::config::BackendConfig { name: "second".into(), ..s.backends[0].clone() };
        s.backends.push(second);
        s.roles.base.push("second".into());
    })
    .await;
    let mut stream = live(&a, thread).await;
    server.reply(Reply::Cut(700));
    // Slow enough that its draft is seen before its reply is saved.
    server.reply(Reply::Stall(Duration::from_millis(700)));
    let run = run_in(&send(&a, thread, "hello").await);

    let pieces = until_shown(&mut stream, "<p>ok</p>").await;

    let first = pieces.iter().position(|(name, _)| name == "delta").unwrap();
    let dropped = first + pieces[first..].iter().position(|(name, _)| name == "turn").unwrap();
    assert!(dropped + 1 < pieces.len());
    assert!(pieces[dropped].1.contains(&format!("id=\"kg-draft-{run}\"></p>")), "{}", pieces[dropped].1);
    assert_eq!(written(&pieces[dropped..], run), "ok");
}

#[tokio::test]
async fn approving_a_call_continues_the_run() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    let command = "echo '<b>hi</b>' # \u{202e}\u{200b}\u{a0}end";
    server.reply(calls(&[("execute_shell", json!({"command": command, "timeout": 5}))]));
    server.reply(Reply::Text("It said hi.".into()));
    let run = run_in(&send(&a, thread, "say hi").await);

    let (_, turn) = until_shown(&mut stream, "id=\"allow-").await.pop().unwrap();
    let shown = "echo '&lt;b&gt;hi&lt;/b&gt;' # <mark class=\"kg-unseen\">U+202E</mark>\
                 <mark class=\"kg-unseen\">U+200B</mark><mark class=\"kg-unseen\">U+00A0</mark>end</pre>";
    assert!(turn.contains(shown), "{turn}");
    assert!(turn.contains(">timeout</dt>"), "{turn}");
    assert!(turn.find("U+202E").unwrap() < turn.find(">Allow<").unwrap());
    assert!(turn.contains("Stop</button>"));
    assert_eq!(page(&a, thread).await.matches("id=\"allow-").count(), 1);

    let uri = format!("/steps/{}/decision", waiting(&turn));
    let form = format!("allow=true&thread={thread}");
    assert_eq!(a.post(&uri, &form).await.status(), StatusCode::NO_CONTENT);

    let (_, turn) = until_shown(&mut stream, "<p>It said hi.</p>").await.pop().unwrap();
    assert!(turn.contains("oc-status--success") && !turn.contains("id=\"allow-"), "{turn}");
    assert_eq!(ended(&a, run).await, RunStatus::Done);
    assert_eq!(a.post(&uri, &form).await.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn declining_a_call_tells_the_model() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    server.reply(calls(&[("execute_shell", json!({"command": "echo hi"}))]));
    server.reply(Reply::Text("Then not.".into()));
    send(&a, thread, "say hi").await;
    let (_, turn) = until_shown(&mut stream, "id=\"decline-").await.pop().unwrap();

    let form = format!("allow=false&thread={thread}");
    a.post(&format!("/steps/{}/decision", waiting(&turn)), &form).await;

    let (_, turn) = until_shown(&mut stream, "<p>Then not.</p>").await.pop().unwrap();
    assert!(turn.contains("oc-status--danger"), "{turn}");
    assert!(server.requests()[1].to_string().contains("The owner declined this call."));
}

#[tokio::test]
async fn a_run_page_says_whose_word_the_verdict_is() {
    let (a, server, thread) = chat().await;
    server.reply(Reply::Text("At ten.".into()));
    let run = run_in(&send(&a, thread, "When does it open?").await);
    ended(&a, run).await;
    let page = async || body(a.get(&format!("/runs/{run}")).await).await;
    let store = Store::new(a.st.pool.clone());
    assert!(!page().await.contains("Verdict"));
    for (source, verdict, words) in [
        (VerdictSource::Model, Verdict::NotMet, "Did not go well, by a judge"),
        (VerdictSource::FollowUp, Verdict::Met, "Went well, by your next message"),
        (VerdictSource::Code, Verdict::NotMet, "Did not go well, by a comparison"),
        (VerdictSource::Owner, Verdict::Met, "Went well, by your own rating"),
    ] {
        let now = time::OffsetDateTime::now_utc();
        store.judge_run(run, source, Some(verdict), None, None, now).await.unwrap();
        let html = page().await;
        assert!(html.contains("Verdict") && html.contains(words), "no {words} in {html}");
    }
}

#[tokio::test]
async fn a_run_page_lists_its_steps_in_order() {
    let (a, server, thread) = chat().await;
    server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "one <i>\n"}))]));
    server.reply(calls(&[("read_file", json!({"path": "a.txt"}))]));
    server.reply(Reply::Text("Written.".into()));
    let run = run_in(&send(&a, thread, "write a file").await);
    ended(&a, run).await;

    let html = body(a.get(&format!("/runs/{run}")).await).await;

    let names: Vec<&str> = html.split("kg-step__name\">").skip(1).map(|rest| rest.split('<').next().unwrap()).collect();
    assert_eq!(names, ["model", "write_file", "model", "read_file", "model"]);
    assert!(html.contains("one &lt;i&gt;") && html.contains(">local</span>"), "{html}");
    // One for each step, and one for the run.
    assert_eq!(html.matches(" ms</span>").count() + html.matches(" s</span>").count(), 6);
    assert!(html.contains(&format!("href=\"/threads/{thread}#run-{run}\"")));

    a.st.service.open_thread(&add_user(&a, "eve").await, None, Origin::Web).await.unwrap();
    let mut a = a;
    a.sign_in("eve").await;
    assert_eq!(a.get(&format!("/runs/{run}")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(a.get(&format!("/threads/{thread}")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(a.get(&format!("/threads/{thread}/live")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(a.post(&format!("/runs/{run}/cancel"), "").await.status(), StatusCode::NOT_FOUND);
    assert_eq!(a.post(&format!("/threads/{thread}/messages"), "text=x").await.status(), StatusCode::NOT_FOUND);
}

async fn add_user(a: &App, name: &str) -> users::User {
    let password = format!("pw-{name}-12345");
    let now = time::OffsetDateTime::now_utc();
    users::create(&a.st.pool, name, name, false, Some(&password), now).await.unwrap()
}

#[tokio::test]
async fn only_the_owner_gets_buttons_to_decide_with() {
    let (mut a, server, _) = chat().await;
    add_user(&a, "eve").await;
    a.sign_in("eve").await;
    let hers = thread(&a, "eve").await;
    server.reply(Reply::Text("Hello.".into()));
    let run = run_in(&send(&a, hers, "hello").await);
    let answered = async {
        while !body(a.get(&format!("/runs/{run}")).await).await.contains("Answered") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), answered).await.unwrap();
    // Such a call is never left to wait in the thread of someone else, but its user can stop being the owner.
    sqlx::query("UPDATE runs SET status = 'waiting' WHERE id = ?").bind(run).execute(&a.st.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, started_at)
         VALUES (?, 99, 'tool', 'waiting', 'execute_shell', 'c', '{\"command\":\"ls\"}', '2026-12-26T12:00:00Z')",
    )
    .bind(run)
    .execute(&a.st.pool)
    .await
    .unwrap();

    // The step is saved before the run is, and the page can be made in between.
    for status in ["running", "waiting"] {
        sqlx::query("UPDATE runs SET status = ? WHERE id = ?")
            .bind(status)
            .bind(run)
            .execute(&a.st.pool)
            .await
            .unwrap();
        assert!(!page(&a, hers).await.contains("Working"), "{status}");
        let run = body(a.get(&format!("/runs/{run}")).await).await;
        assert!(run.contains("Waits for approval in the thread"), "{status}: {run}");
    }

    let html = page(&a, hers).await;

    assert!(html.contains("Only the owner can allow this.") && !html.contains("/decision"), "{html}");
}

#[tokio::test]
async fn a_message_is_sent_once_however_often_the_button_is_pressed() {
    let (a, server, thread) = chat().await;
    let key = between(&page(&a, thread).await, "id=\"kg-key\" value=\"", "\"").to_owned();
    let uri = format!("/threads/{thread}/messages");
    let form = format!("text=hello&key={key}");
    server.reply(Reply::Text("Hello.".into()));

    let first = a.post(&uri, &form).await;
    let again = a.post(&uri, &form).await;

    assert_eq!(again.headers()["hx-refresh"], "true");
    let first = body(first).await;
    assert!(!first.contains(&key) && first.contains("id=\"kg-key\""), "{first}");
    ended(&a, run_in(&first)).await;
    assert_eq!(page(&a, thread).await.matches("<p class=\"kg-text\">hello</p>").count(), 1);
}

#[tokio::test]
async fn an_edited_message_is_sent_with_a_key_that_was_used() {
    let (a, server, garden) = chat().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let other = a.st.service.open_thread(&user, Some("other"), Origin::Web).await.unwrap().id;
    for _ in 0..3 {
        server.reply(Reply::Text("Yes.".into()));
    }
    for (thread, text) in [(garden, "hello"), (garden, "hello again"), (other, "hello")] {
        let sent = a.post(&format!("/threads/{thread}/messages"), &format!("text={text}&key=k")).await;
        assert!(sent.headers().get("hx-refresh").is_none(), "{text}");
        assert!(body(sent).await.contains(&format!("<p class=\"kg-text\">{text}</p>")));
    }
    let again = a.post(&format!("/threads/{garden}/messages"), "text=hello again&key=k").await;
    assert_eq!(again.headers()["hx-refresh"], "true");
}

#[tokio::test]
async fn a_message_whose_response_was_lost_is_there_once() {
    let (a, server, thread) = chat().await;
    server.reply(Reply::Text("Yes.".into()));
    let uri = format!("/threads/{thread}/messages");
    let busy = a.st.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let lost = tokio::time::timeout(Duration::from_millis(300), a.post(&uri, "text=hello&key=k")).await;
    assert!(lost.is_err());
    busy.rollback().await.unwrap();

    let again = a.post(&uri, "text=hello&key=k").await;

    assert_eq!(again.headers()["hx-refresh"], "true");
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    for _ in 0..100 {
        if !a.st.service.turns(&user, thread, i64::MAX).await.unwrap().0.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(page(&a, thread).await.matches("<p class=\"kg-text\">hello</p>").count(), 1);
}

#[tokio::test]
async fn a_message_sent_after_the_session_ended_is_kept() {
    let (mut a, _server, thread) = chat().await;
    let sign_in = format!("href=\"/auth/sign-in?next=/threads/{thread}\" target=\"_blank\"");
    let html = page(&a, thread).await;
    assert!(html.contains(&sign_in), "{html}");
    a.cookie.clear();
    let r = a
        .req("POST", &format!("/threads/{thread}/messages"))
        .header(header::ACCEPT, "text/html")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");

    let res = a.send(r.body("text=a+%3Cb%3E%0D%0Along+one&key=k".to_owned().into()).unwrap()).await;

    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    let html = body(res).await;
    assert!(html.contains("name=\"text\"") && html.contains("a &#60;b&#62;\nlong one</textarea>"), "{html}");
    assert!(html.contains(&sign_in) && html.contains(&format!("action=\"/threads/{thread}/messages\"")), "{html}");
    assert!(html.contains("Your session has ended.") && !html.contains("garden"), "{html}");
}

#[tokio::test]
async fn signing_in_after_a_button_leads_to_a_page() {
    let (mut a, _server, _) = chat().await;
    a.cookie.clear();
    let press = a.req("POST", "/runs/1/cancel").header(header::ACCEPT, "text/html").body("".into()).unwrap();
    assert_eq!(a.send(press).await.headers()[header::LOCATION], "/auth/sign-in?next=%2F");
}

#[tokio::test]
async fn a_message_that_was_refused_can_be_sent_again() {
    let (a, server, thread) = chat().await;
    let uri = format!("/threads/{thread}/messages");
    let refused = a.post(&uri, "text=%20&key=k").await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body(refused).await, "Write a message first.");

    server.reply(Reply::Text("Hello.".into()));
    let sent = a.post(&uri, "text=hello&key=k").await;
    assert!(sent.headers().get("hx-refresh").is_none());
    assert!(body(sent).await.contains("id=\"run-"));
}

#[tokio::test]
async fn a_browser_without_javascript_can_read_and_send() {
    let (a, server, thread) = chat().await;
    let submit = async |uri: &str, form: &str| {
        let r = a
            .req("POST", uri)
            .header(header::ACCEPT, "text/html")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        a.send(r.body(form.to_owned().into()).unwrap()).await
    };
    let uri = format!("/threads/{thread}/messages");
    server.reply(calls(&[("execute_shell", json!({"command": "echo hi"}))]));
    server.reply(Reply::Text("Hello.".into()));

    let res = submit(&uri, "text=one%0D%0Atwo").await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let to = res.headers()[header::LOCATION].to_str().unwrap().to_owned();
    let run: i64 = to.strip_prefix(&format!("/threads/{thread}#run-")).unwrap().parse().unwrap();
    reached(&a, run, |status| status == RunStatus::Waiting).await;
    let html = page(&a, thread).await;
    assert!(html.contains("one\ntwo</p>"), "{html}");
    let res = submit(&format!("/steps/{}/decision", waiting(&html)), &format!("allow=true&thread={thread}")).await;
    assert_eq!(res.headers()[header::LOCATION], format!("/threads/{thread}"));
    ended(&a, run).await;
    assert!(page(&a, thread).await.contains("<p>Hello.</p>"));

    // The answer to a command is on the page, and so is what was wrong with a message, beside its text.
    assert!(body(submit(&uri, "text=/good").await).await.contains("Noted: the last answer was right."));
    let res = submit(&uri, "text=%20").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(res).await.contains("Write a message first.</span>"));
    let res = submit("/threads", "").await;
    assert!(res.headers()[header::LOCATION].to_str().unwrap().starts_with("/threads/"));
}

#[tokio::test]
async fn an_address_that_cannot_be_read_is_no_page() {
    let (a, _server, thread) = chat().await;
    for uri in ["/threads/abc", "/runs/abc", "/threads/99999999999999999999", &format!("/threads/{thread}?before=abc")]
    {
        let res = a.get(uri).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        assert!(body(res).await.contains("Page not found."), "{uri}");
    }
    for uri in ["/threads/abc/messages", "/runs/abc/cancel", "/steps/abc/decision", "/threads/abc/live"] {
        let res =
            if uri.ends_with("live") { a.get(uri).await } else { a.post(uri, "text=a&allow=true&thread=1").await };
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        assert!(!body(res).await.contains("parse"), "{uri}");
    }
    let res = a.post("/steps/1/decision", "allow=perhaps").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body(res).await, "The request could not be read; check the address and the body.");
}

#[tokio::test]
async fn a_command_is_answered_beside_the_conversation() {
    let (a, _server, thread) = chat().await;
    let answer = send(&a, thread, "/good").await;
    assert!(answer.contains("id=\"kg-note\">There is no finished answer to rate yet.</p>"), "{answer}");
    assert!(!answer.contains("id=\"run-"));
}

#[tokio::test]
async fn stopping_a_run_leaves_a_note_and_takes_the_button_away() {
    let (a, server, thread) = chat().await;
    let mut stream = live(&a, thread).await;
    server.reply(Reply::Hold(Duration::from_secs(20)));
    let run = run_in(&send(&a, thread, "hello").await);
    until(|| !server.requests().is_empty()).await;
    assert!(page(&a, thread).await.contains(&format!("hx-post=\"/runs/{run}/cancel\"")));

    assert_eq!(a.post(&format!("/runs/{run}/cancel"), "").await.status(), StatusCode::NO_CONTENT);

    let (_, turn) = until_shown(&mut stream, "You stopped this answer.").await.pop().unwrap();
    assert!(!turn.contains("/cancel") && !turn.contains("kg-draft"), "{turn}");
    until_shown(&mut stream, "The answer was stopped.").await;
    assert!(!page(&a, thread).await.contains("/cancel"));
}

#[tokio::test]
async fn a_failed_run_says_why_in_the_thread() {
    let (a, server, thread) = chat().await;
    server.reply(Reply::Status(401, "{\"error\":\"<b>no</b>\"}".into()));
    let run = run_in(&send(&a, thread, "hello").await);
    assert_eq!(ended(&a, run).await, RunStatus::Failed);

    let html = page(&a, thread).await;

    let why = between(&html, "oc-notice--danger\">", "</p>");
    assert!(why.contains("refused the key for backend local"), "{why}");
    assert!(!html.contains("<b>no</b>"));
}

#[tokio::test]
async fn an_answer_that_was_cut_off_and_continued_is_one_text() {
    let (a, server, thread) = chat().await;
    server.reply(Reply::Truncated("```\none\n".into()));
    server.reply(Reply::Text("two\n```".into()));
    let run = run_in(&send(&a, thread, "count").await);
    ended(&a, run).await;
    assert!(page(&a, thread).await.contains("<code>one\ntwo\n</code>"));
}

#[tokio::test]
async fn a_line_marks_where_a_new_conversation_starts() {
    let (a, server, thread) = chat().await;
    server.reply(Reply::Text("One.".into()));
    ended(&a, run_in(&send(&a, thread, "first").await)).await;
    server.reply(Reply::Text("Welcome.".into()));
    let run = run_in(&send(&a, thread, "/new").await);
    ended(&a, run).await;

    let html = page(&a, thread).await;

    assert!(html.contains("<p>One.</p>"));
    assert_eq!(html.matches("kg-divider").count(), 1);
    let turn = between(&html, &format!("id=\"run-{run}\""), "</section>");
    assert!(turn.contains("New conversation") && turn.contains("<p>Welcome.</p>"), "{turn}");
    // What the model was asked is not from the user.
    assert!(!turn.contains(">You<"), "{turn}");
}

#[tokio::test]
async fn a_line_says_that_earlier_messages_are_summarised() {
    let (a, server, thread) = chat_with(|s| s.context.keep_recent = 2).await;
    for _ in 0..2 {
        server.reply(Reply::Text("Noted.".into()));
        ended(&a, run_in(&send(&a, thread, &"ab ".repeat(400)).await)).await;
    }
    server.reply(Reply::Text("They said ab.".into()));
    assert!(send(&a, thread, "/compact").await.contains("Shortened the context"));

    let html = page(&a, thread).await;

    assert_eq!(html.matches("Earlier messages are summarised").count(), 1);
    assert_eq!(html.matches("<p>Noted.</p>").count(), 2);
    assert!(html.find("<p>Noted.</p>").unwrap() < html.find("Earlier messages are").unwrap());
}

#[tokio::test]
async fn a_long_thread_shows_its_newest_turns_and_a_way_to_the_others() {
    let (a, _server, thread) = chat().await;
    for n in 1..=60 {
        sqlx::query("INSERT INTO runs (id, thread_id, kind, status, created_at) VALUES (?, ?, 'chat', 'done', ?)")
            .bind(n)
            .bind(thread)
            .bind(time::OffsetDateTime::now_utc())
            .execute(&a.st.pool)
            .await
            .unwrap();
    }
    let html = page(&a, thread).await;
    assert_eq!(html.matches("<section class=\"kg-turn\"").count(), 50);
    assert!(html.contains(&format!("href=\"/threads/{thread}?before=11\"")) && !html.contains("id=\"run-10\""));

    let older = body(a.get(&format!("/threads/{thread}?before=11")).await).await;
    assert_eq!(older.matches("<section class=\"kg-turn\"").count(), 10);
    assert!(!older.contains("Earlier messages") && !older.contains("sse-connect") && older.contains("Newest messages"));
}

#[tokio::test]
async fn attached_text_is_told_apart_and_folded() {
    let (a, server, thread) = chat().await;
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    server.reply(Reply::Text("ok".into()));
    a.st.service.send(&user, thread, "read this", Some("<script>x</script>")).await.unwrap();
    let html = page(&a, thread).await;
    assert!(html.contains("<p class=\"kg-text\">read this</p>"), "{html}");
    let folded = between(&html, "<details>", "</details>");
    assert!(folded.contains("Attachment, 18 characters") && !folded.contains("<script"), "{folded}");
}

#[tokio::test]
async fn a_live_page_ends_with_its_session_and_shares_the_limit_on_streams() {
    let (mut a, _server, thread) = chat().await;
    a.router = a.router.layer(Extension(Recheck(Duration::from_millis(50))));
    let mut open = Vec::new();
    for _ in 0..16 {
        open.push(live(&a, thread).await);
    }
    let refused = a.get(&format!("/threads/{thread}/live")).await;
    assert_eq!(
        (refused.status(), &refused.headers()[header::RETRY_AFTER]),
        (StatusCode::TOO_MANY_REQUESTS, &"10".parse().unwrap())
    );

    assert_eq!(a.post("/auth/sign-out", "").await.status(), StatusCode::SEE_OTHER);

    for mut stream in open {
        assert_eq!(stream.next().await, None);
    }
}

#[tokio::test]
async fn a_message_that_is_too_long_is_refused_with_a_sentence() {
    let (a, _server, thread) = chat().await;
    let res = a.post(&format!("/threads/{thread}/messages"), &format!("text={}", "a".repeat(2 << 20))).await;
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body(res).await, "The request is too large; send at most 1 MiB.");
}

#[tokio::test]
async fn a_message_with_an_endless_key_is_refused() {
    let (a, server, thread) = chat().await;
    let uri = format!("/threads/{thread}/messages");

    let refused = a.post(&uri, &format!("text=hello&key={}", "k".repeat(65))).await;
    assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(server.requests().is_empty());

    server.reply(Reply::Text("Hi.".into()));
    let sent = a.post(&uri, &format!("text=hello&key={}", "k".repeat(64))).await;
    assert_eq!(sent.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_page_of_a_worker_run_does_not_lead_to_its_hidden_thread() {
    let (mut a, _, _) = chat().await;
    let alice = a_user(&a, "alice").await.id;
    let run = worker_run(&a.st.pool, alice, "dig", "held").await;
    let hidden = a.st.service.run(&a_user(&a, "alice").await, run).await.unwrap().run.thread_id;
    let uri = format!("/runs/{run}");

    let html = body(a.get(&uri).await).await;
    assert!(html.contains("Not released yet") && !html.contains("/threads/"), "{html}");
    let place = format!("/threads/{hidden}");
    assert_eq!(a.get(&place).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(a.get(&format!("{place}/live")).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(a.post(&format!("{place}/messages"), "text=hello").await.status(), StatusCode::NOT_FOUND);

    // Without JavaScript.
    let press = a.req("POST", &format!("{uri}/cancel")).header(header::ACCEPT, "text/html").body("".into()).unwrap();
    let stopped = a.send(press).await;
    assert_eq!(stopped.headers()[header::LOCATION], uri);
    assert!(body(a.get(&uri).await).await.contains("Stopped"));

    add_user(&a, "eve").await;
    a.sign_in("eve").await;
    assert_eq!(a.get(&uri).await.status(), StatusCode::NOT_FOUND);
}
