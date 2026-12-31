//! What arrives from a messenger and what a chat is told, as far as the tables go.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::time::Duration;

use kuang::channels::{Arrived, Author, ChannelName, ChatKind, Media, MediaKind, Parcel, Quoted};
use kuang::store::{
    CheckAnswer, Collected, Due, Judged, NewCheck, NewFile, NewMessage, NewWorker, Origin, Outgoing, ParcelKind,
    Parent, Question, Role, Run, RunStatus, Spawned, StepEnd, StepKind, StepStatus, Store, ToolCall, Usage,
};
use serde_json::json;
use sqlx::SqlitePool;
use support::{TestStore, sent_file, store};
use time::OffsetDateTime;

const MATRIX: ChannelName = ChannelName::Matrix;
const HOLD: Option<Duration> = Some(Duration::from_secs(30));

struct Fixture {
    t: TestStore,
    store: Store,
}

async fn fixture() -> Fixture {
    let t = store().await;
    let store = t.store.clone().owned_by("Alice");
    Fixture { t, store }
}

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

fn seconds(seconds: i64) -> time::Duration {
    time::Duration::seconds(seconds)
}

fn arrived(event: &str, kind: ChatKind) -> Arrived {
    let (address, chat_name) = match kind {
        ChatKind::Owner => ("!own:example.org", "Alice"),
        ChatKind::Guest => ("!bob:example.org", "Bob"),
        ChatKind::Group => ("!all:example.org", "Garden"),
    };
    Arrived {
        event: event.into(),
        address: address.into(),
        chat_name: chat_name.into(),
        sender: "@someone:example.org".into(),
        kind,
        text: format!("text of {event}"),
        quoted: None,
        forwarded: false,
        media: Vec::new(),
        reaction: None,
        sent_at: now(),
    }
}

fn message(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

fn hidden(content: &str) -> NewMessage {
    NewMessage { hidden: true, ..message(Role::User, content) }
}

fn done() -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: "ok".into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: Duration::ZERO,
    }
}

fn flagged() -> NewCheck {
    NewCheck {
        question: Question::ClaimedTask,
        wording: "w".into(),
        evidence: "It is watered.".into(),
        answer: CheckAnswer::Yes,
        judge: Some(Judged::Language),
        backend: None,
        model: None,
        language_answer: Some(CheckAnswer::Yes),
        reason: None,
        decision_model: None,
        probabilities: None,
    }
}

async fn count(pool: &SqlitePool, table: &str) -> i64 {
    let sql = sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"));
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

async fn execute(pool: &SqlitePool, sql: &'static str) {
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}

impl Fixture {
    /// A chat of this kind with the run of its first message, under way.
    async fn chat(&self, kind: ChatKind) -> (i64, Run) {
        self.store.receive(MATRIX, &[arrived("first", kind)], None).await.unwrap();
        let chat = support::chats_with_received(&self.store, now()).await[0];
        (chat, self.accept(chat).await)
    }

    async fn accept(&self, chat: i64) -> Run {
        let received = self.store.next_received(chat, now()).await.unwrap().unwrap();
        let run = self.store.accept(received.id, message(Role::User, &received.arrived.text), Vec::new(), None).await;
        let run = run.unwrap().unwrap();
        self.store.set_status(run.id, RunStatus::Running).await.unwrap();
        run
    }

    async fn thread(&self, chat: i64) -> i64 {
        self.store.chat(chat).await.unwrap().thread
    }

    async fn say(&self, run: i64, messages: Vec<NewMessage>) -> Vec<i64> {
        let input = json!({});
        let step = self.store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &input).await.unwrap();
        self.store.end_step_with_ids(step.id, done(), messages).await.unwrap().unwrap()
    }

    async fn answer(&self, run: i64, text: &str) -> i64 {
        self.say(run, vec![message(Role::Assistant, text)]).await[0]
    }

    /// A call of a tool with some words before it, and its result.
    async fn call(&self, run: i64, tool: &str, input: serde_json::Value) -> i64 {
        let call = ToolCall { id: "c1".into(), name: tool.into(), arguments: input.to_string() };
        self.say(run, vec![NewMessage { tool_calls: vec![call], ..message(Role::Assistant, "Let me see.") }]).await;
        let step = self.store.begin_step(run, StepKind::Tool, StepStatus::Started, tool, Some("c1"), &input).await;
        let step = step.unwrap().id;
        let result = NewMessage { call_id: Some("c1".into()), ..message(Role::Tool, "Moss.") };
        assert!(self.store.end_step(step, done(), vec![result]).await.unwrap());
        step
    }

    /// The check of an answer has found something, and has led to a correction or not.
    async fn check(&self, run: i64, answer: i64, corrects: bool) {
        let input = json!({ "message": answer });
        let step = self.store.begin_step(run, StepKind::Check, StepStatus::Started, "check", None, &input).await;
        let correction = corrects.then(|| hidden("No tool did it."));
        assert!(self.store.end_check(step.unwrap().id, done(), vec![flagged()], None, correction).await.unwrap());
    }

    async fn end(&self, run: i64, status: RunStatus, error: Option<&str>) {
        assert!(self.store.end_run(run, status, error).await.unwrap());
    }

    async fn collect(&self) -> usize {
        self.store.collect(now(), None).await.unwrap().added
    }

    /// The kind, item, text and state of every entry of the chat.
    async fn outbox(&self, chat: i64) -> Vec<(ParcelKind, Option<i64>, String, String)> {
        let sql = "SELECT kind, item, COALESCE(json_extract(content, '$.text.markdown'), content), state
                   FROM outbox WHERE chat_id = ? ORDER BY id";
        sqlx::query_as(sql).bind(chat).fetch_all(&self.t.pool).await.unwrap()
    }

    async fn waiting(&self, chat: i64) -> Vec<(ParcelKind, String)> {
        let entries = self.outbox(chat).await.into_iter().filter(|(.., state)| state == "waiting");
        entries.map(|(kind, _, text, _)| (kind, text)).collect()
    }

    async fn next(&self, chat: i64) -> Outgoing {
        self.store.next_parcel(chat, now()).await.unwrap().unwrap()
    }

    async fn send_next(&self, chat: i64) -> Outgoing {
        let parcel = self.next(chat).await;
        assert!(self.store.begin_send(parcel.id).await.unwrap());
        assert!(self.store.sent_part(parcel.id, None).await.unwrap());
        assert!(self.store.sent(parcel.id).await.unwrap());
        parcel
    }

    async fn waiting_call(&self, run: i64, input: &serde_json::Value, why: Option<&str>) -> i64 {
        self.store.begin_question(run, "execute_shell", "c9", input, why, now()).await.unwrap().id
    }
}

fn text(kind: ParcelKind, text: &str) -> (ParcelKind, String) {
    (kind, text.to_owned())
}

#[tokio::test]
async fn the_same_event_twice_gives_one_row() {
    let f = fixture().await;
    let (one, two) = (arrived("1", ChatKind::Owner), arrived("2", ChatKind::Owner));
    assert_eq!(f.store.receive(MATRIX, &[one.clone(), one.clone()], Some("a")).await.unwrap(), 1);
    assert_eq!(f.store.receive(MATRIX, &[one.clone(), two], Some("b")).await.unwrap(), 1);
    assert_eq!((count(&f.t.pool, "received").await, count(&f.t.pool, "chats").await), (2, 1));
    assert_eq!(f.store.position(MATRIX).await.unwrap().as_deref(), Some("b"));
    // The ids of one messenger say nothing about those of another.
    assert_eq!(f.store.receive(ChannelName::Signal, &[one], None).await.unwrap(), 1);
    assert_eq!(f.store.position(ChannelName::Signal).await.unwrap(), None);
}

#[tokio::test]
async fn an_event_that_comes_again_after_its_answer_is_skipped_and_makes_no_chat() {
    let f = fixture().await;
    f.chat(ChatKind::Owner).await;
    // The room has another member by now.
    assert_eq!(f.store.receive(MATRIX, &[arrived("first", ChatKind::Group)], None).await.unwrap(), 0);
    assert_eq!(count(&f.t.pool, "chats").await, 1);
    assert_eq!(support::chats_with_received(&f.store, now()).await, [0; 0]);
}

#[tokio::test]
async fn a_position_is_not_saved_without_its_rows() {
    let f = fixture().await;
    f.store.receive(MATRIX, &[], Some("a")).await.unwrap();
    execute(
        &f.t.pool,
        "CREATE TRIGGER no BEFORE INSERT ON received WHEN NEW.event = '2' BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .await;
    let both = [arrived("1", ChatKind::Owner), arrived("2", ChatKind::Owner)];
    f.store.receive(MATRIX, &both, Some("b")).await.unwrap_err();
    assert_eq!(f.store.position(MATRIX).await.unwrap().as_deref(), Some("a"));
    for table in ["received", "chats", "threads"] {
        assert_eq!(count(&f.t.pool, table).await, 0, "{table}");
    }

    execute(&f.t.pool, "DROP TRIGGER no").await;
    execute(&f.t.pool, "CREATE TRIGGER nor BEFORE UPDATE ON channel_state BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    f.store.receive(MATRIX, &both, Some("b")).await.unwrap_err();
    assert_eq!(count(&f.t.pool, "received").await, 0);
}

#[tokio::test]
async fn what_has_arrived_comes_back_as_it_was() {
    let f = fixture().await;
    let source = json!({"url": "mxc://example.org/a", "key": [1, 2]});
    let media = Media {
        kind: MediaKind::Voice,
        name: "a.ogg".into(),
        mime: "audio/ogg".into(),
        bytes: 9,
        seconds: Some(3),
        source,
    };
    let sent = Arrived {
        quoted: Some(Quoted { text: "Hm?".into(), by: Author::Kuang }),
        media: vec![media],
        ..arrived("1", ChatKind::Owner)
    };
    f.store.receive(MATRIX, std::slice::from_ref(&sent), None).await.unwrap();
    let chat = support::chats_with_received(&f.store, now()).await[0];
    assert_eq!(f.store.next_received(chat, now()).await.unwrap().unwrap().arrived, sent);
}

#[tokio::test]
async fn each_chat_has_a_thread_of_its_own_in_the_account_it_belongs_to() {
    let f = fixture().await;
    f.store.thread(f.t.user, Some("Matrix: Alice"), Origin::Web).await.unwrap();
    let nameless =
        Arrived { address: "!x:example.org".into(), chat_name: "\u{202e}\n ".into(), ..arrived("4", ChatKind::Guest) };
    let long =
        Arrived { address: "!y:example.org".into(), chat_name: "ab\n".repeat(90), ..arrived("5", ChatKind::Guest) };
    let all = [
        arrived("1", ChatKind::Owner),
        arrived("2", ChatKind::Guest),
        arrived("3", ChatKind::Group),
        nameless,
        long,
        // The same room, once it is the owner's alone.
        Arrived { kind: ChatKind::Owner, ..arrived("6", ChatKind::Group) },
    ];
    assert_eq!(f.store.receive(MATRIX, &all, None).await.unwrap(), 6);
    let guests = f.store.guests_account().await.unwrap();
    assert_ne!(guests, f.t.user);
    let threads: Vec<(i64, String, String, bool)> = sqlx::query_as(
        "SELECT t.user_id, t.name, t.origin, t.alone FROM chats c JOIN threads t ON t.id = c.thread_id ORDER BY c.id",
    )
    .fetch_all(&f.t.pool)
    .await
    .unwrap();
    let thread = |user: i64, name: &str, alone: bool| (user, name.to_owned(), "matrix".to_owned(), alone);
    let expected = [
        thread(f.t.user, "Matrix: Alice (2)", false),
        thread(guests, "Matrix: Bob", false),
        thread(guests, "Matrix: Garden", true),
        thread(guests, "Matrix: !x:example.org", false),
        thread(guests, &format!("Matrix: {}", &"ab ".repeat(90)[..80]), false),
        thread(f.t.user, "Matrix: Garden", false),
    ];
    assert_eq!(threads, expected);
}

#[tokio::test]
async fn without_an_account_of_the_owner_nothing_is_lost() {
    let f = fixture().await;
    let store = f.t.store.clone().owned_by("carol");
    let error = store.receive(MATRIX, &[arrived("1", ChatKind::Owner)], Some("a")).await.unwrap_err();
    assert_eq!(error.to_string(), "There is no account for app.owner; create it with `kuang user add carol --admin`.");
    assert_eq!(store.position(MATRIX).await.unwrap(), None);
}

#[tokio::test]
async fn nobody_can_sign_in_as_the_guests() {
    let f = fixture().await;
    let guests = f.store.guests_account().await.unwrap();
    assert_eq!(f.store.guests_account().await.unwrap(), guests);
    let user = oc_kit::identity::users::by_username(&f.t.pool, "(guests)").await.unwrap().unwrap();
    assert_eq!((user.id, user.is_admin), (guests, false));
    for password in ["", "(guests)", "Guests"] {
        let found = oc_kit::identity::users::verify_password(&f.t.pool, "(guests)", password).await.unwrap();
        assert_eq!(found, None);
    }
}

#[tokio::test]
async fn an_account_that_somebody_uses_does_not_become_that_of_the_guests() {
    for way in ["password", "oidc"] {
        let f = fixture().await;
        match way {
            "password" => {
                let users =
                    oc_kit::identity::users::create(&f.t.pool, "(Guests)", "G", false, Some("pw-12345678"), now());
                users.await.unwrap();
            }
            _ => {
                let issuer = "https://id.example.org";
                let user = oc_kit::identity::users::find_or_provision_oidc(
                    &f.t.pool,
                    issuer,
                    "1",
                    "G",
                    Some("(guests)"),
                    true,
                    now(),
                );
                user.await.unwrap().unwrap();
            }
        }
        let error = f.store.guests_account().await.unwrap_err();
        assert!(error.to_string().starts_with("Somebody can sign in to the account (guests)"), "{way}: {error}");
        f.store.receive(MATRIX, &[arrived("1", ChatKind::Guest)], None).await.unwrap_err();
    }
}

#[tokio::test]
async fn messages_of_a_chat_stay_in_order_while_the_first_waits_for_another_try() {
    let f = fixture().await;
    let all = [arrived("1", ChatKind::Owner), arrived("2", ChatKind::Owner), arrived("3", ChatKind::Guest)];
    f.store.receive(MATRIX, &all, None).await.unwrap();
    let chats = support::chats_with_received(&f.store, now()).await;
    assert_eq!(chats.len(), 2);
    let soon = now() + seconds(10);
    sqlx::query("UPDATE received SET tries = 1, next_at = ? WHERE event = '1'")
        .bind(soon)
        .execute(&f.t.pool)
        .await
        .unwrap();
    assert_eq!(support::chats_with_received(&f.store, now()).await, chats[1..]);
    assert_eq!(f.store.next_received(chats[0], now()).await.unwrap(), None);
    assert_eq!(support::chats_with_received(&f.store, soon).await, chats);
    let first = f.store.next_received(chats[0], soon).await.unwrap().unwrap();
    assert_eq!((first.arrived.event.as_str(), first.tries), ("1", 1));
}

fn file() -> NewFile {
    NewFile {
        name: "moss.jpg".into(),
        mime: "image/jpeg".into(),
        bytes: 1234,
        sha256: "ab".repeat(32),
        workspace_path: Some("inbox/2026-12-30-moss.jpg".into()),
    }
}

#[tokio::test]
async fn an_accepted_message_is_a_run_with_its_files() {
    let f = fixture().await;
    f.store.receive(MATRIX, &[arrived("1", ChatKind::Owner)], None).await.unwrap();
    let chat = support::chats_with_received(&f.store, now()).await[0];
    let received = f.store.next_received(chat, now()).await.unwrap().unwrap();
    let run =
        f.store.accept(received.id, message(Role::User, "Look."), vec![file(), file()], None).await.unwrap().unwrap();
    assert_eq!((run.thread_id, run.status), (f.thread(chat).await, RunStatus::Queued));
    let messages = f.store.run_messages(&run).await.unwrap();
    let saved: Vec<(i64, i64, String, i64, String)> =
        sqlx::query_as("SELECT thread_id, message_id, name, bytes, workspace_path FROM files")
            .fetch_all(&f.t.pool)
            .await
            .unwrap();
    let expected = (run.thread_id, messages[0].id, "moss.jpg".into(), 1234, "inbox/2026-12-30-moss.jpg".into());
    assert_eq!(saved, [expected.clone(), expected]);
    let row: (String, i64) =
        sqlx::query_as("SELECT state, message_id FROM received").fetch_one(&f.t.pool).await.unwrap();
    assert_eq!(row, ("done".to_owned(), messages[0].id));

    assert!(f.store.accept(received.id, message(Role::User, "Look."), Vec::new(), None).await.unwrap().is_none());
    assert!(!f.store.decline(received.id, Some("No.")).await.unwrap());
    assert!(!f.store.answer_command(received.id, "No.").await.unwrap());
    assert_eq!((count(&f.t.pool, "runs").await, count(&f.t.pool, "outbox").await), (1, 0));
}

#[tokio::test]
async fn an_interrupted_accept_leaves_nothing_half() {
    let f = fixture().await;
    f.store.receive(MATRIX, &[arrived("1", ChatKind::Owner)], None).await.unwrap();
    let chat = support::chats_with_received(&f.store, now()).await[0];
    let received = f.store.next_received(chat, now()).await.unwrap().unwrap();
    // Each with its own name, because a connection can still know one that another has dropped.
    for (trigger, drop) in [
        ("CREATE TRIGGER a BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT, 'no'); END", "DROP TRIGGER a"),
        ("CREATE TRIGGER b BEFORE INSERT ON files BEGIN SELECT RAISE(ABORT, 'no'); END", "DROP TRIGGER b"),
        ("CREATE TRIGGER c BEFORE UPDATE ON received BEGIN SELECT RAISE(ABORT, 'no'); END", "DROP TRIGGER c"),
    ] {
        execute(&f.t.pool, trigger).await;
        f.store.accept(received.id, message(Role::User, "Look."), vec![file()], None).await.unwrap_err();
        for table in ["runs", "messages", "files"] {
            assert_eq!(count(&f.t.pool, table).await, 0, "{table}: {trigger}");
        }
        assert_eq!(f.store.next_received(chat, now()).await.unwrap(), Some(received.clone()));
        execute(&f.t.pool, drop).await;
    }
    f.accept(chat).await;
}

#[tokio::test]
async fn a_command_and_a_declined_message_start_no_run() {
    let f = fixture().await;
    let all = ["1", "2", "3"].map(|event| arrived(event, ChatKind::Owner));
    f.store.receive(MATRIX, &all, None).await.unwrap();
    let chat = support::chats_with_received(&f.store, now()).await[0];
    let next = async || f.store.next_received(chat, now()).await.unwrap().unwrap().id;
    assert!(f.store.answer_command(next().await, "Two tasks.").await.unwrap());
    assert!(f.store.decline(next().await, Some("Too long.")).await.unwrap());
    assert!(f.store.decline(next().await, None).await.unwrap());
    assert_eq!(f.store.next_received(chat, now()).await.unwrap(), None);
    let states: Vec<String> =
        sqlx::query_scalar("SELECT state FROM received ORDER BY id").fetch_all(&f.t.pool).await.unwrap();
    assert_eq!(states, ["done", "declined", "declined"]);
    assert_eq!(f.waiting(chat).await, [text(ParcelKind::Reply, "Two tasks."), text(ParcelKind::Reply, "Too long.")]);
    assert_eq!(count(&f.t.pool, "runs").await, 0);
}

#[tokio::test]
async fn an_answer_is_collected_once() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    assert_eq!(f.collect().await, 0);
    let answer = f.answer(run.id, "Moss.").await;
    assert_eq!(f.collect().await, 1);
    assert_eq!(f.collect().await, 0);
    f.end(run.id, RunStatus::Done, None).await;
    assert_eq!((f.collect().await, f.collect().await), (0, 0));
    assert_eq!(f.outbox(chat).await, [(ParcelKind::Answer, Some(answer), "Moss.".into(), "waiting".into())]);
    let told: (i64, i64) =
        sqlx::query_as("SELECT told_message, told_run FROM chats").fetch_one(&f.t.pool).await.unwrap();
    assert_eq!(told, (answer, run.id));
}

#[tokio::test]
async fn an_interrupted_collect_leaves_nothing_half() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.answer(run.id, "Moss.").await;
    f.end(run.id, RunStatus::Done, None).await;
    execute(&f.t.pool, "CREATE TRIGGER no BEFORE UPDATE ON chats BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    f.store.collect(now(), None).await.unwrap_err();
    assert_eq!(f.outbox(chat).await, []);
    execute(&f.t.pool, "DROP TRIGGER no").await;
    assert_eq!(f.collect().await, 1);
}

#[tokio::test]
async fn one_chat_that_cannot_be_told_is_not_in_the_way_of_another() {
    let f = fixture().await;
    let (_, run) = f.chat(ChatKind::Owner).await;
    f.answer(run.id, "Moss.").await;
    let (guest, run) = f.chat_of_guest().await;
    f.answer(run.id, "Fern.").await;
    execute(
        &f.t.pool,
        "CREATE TRIGGER no BEFORE UPDATE ON chats WHEN NEW.kind = 'owner' BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .await;
    let collected = f.store.collect(now(), None).await.unwrap();
    assert_eq!(collected, Collected { added: 1, unfinished: true, again_at: None });
    assert_eq!(f.waiting(guest).await, [text(ParcelKind::Answer, "Fern.")]);
    f.store.collect(now(), None).await.unwrap_err();
    execute(&f.t.pool, "DROP TRIGGER no").await;
    assert_eq!(f.store.collect(now(), None).await.unwrap(), Collected { added: 1, unfinished: false, again_at: None });
}

impl Fixture {
    async fn chat_of_guest(&self) -> (i64, Run) {
        self.store.receive(MATRIX, &[arrived("guest", ChatKind::Guest)], None).await.unwrap();
        let chat = support::chats_with_received(&self.store, now()).await[0];
        (chat, self.accept(chat).await)
    }
}

#[tokio::test]
async fn what_is_said_before_a_tool_call_is_not_collected() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.call(run.id, "fetch_url", json!({"url": "x"})).await;
    assert_eq!(f.collect().await, 0);
    f.answer(run.id, "Moss grows.").await;
    f.end(run.id, RunStatus::Done, None).await;
    f.collect().await;
    assert_eq!(f.waiting(chat).await, [text(ParcelKind::Answer, "Moss grows.")]);
}

#[tokio::test]
async fn a_hidden_answer_is_not_collected() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.say(run.id, vec![NewMessage { hidden: true, ..message(Role::Assistant, "secret") }]).await;
    assert_eq!(f.collect().await, 0);
    f.end(run.id, RunStatus::Done, None).await;
    f.collect().await;
    assert_eq!(f.outbox(chat).await, []);
}

const CUT_OFF: &str = "Your previous response was cut off (output token limit reached). Continue where it stopped. If \
it was a tool call, make the whole call again and split very large content into smaller parts using multiple \
sequential tool calls.";

#[tokio::test]
async fn an_answer_that_was_cut_off_is_collected_once_it_is_whole() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.say(run.id, vec![message(Role::Assistant, "Moss gr"), hidden(CUT_OFF)]).await;
    assert_eq!(f.collect().await, 0);
    f.answer(run.id, "ows.").await;
    f.collect().await;
    assert_eq!(f.waiting(chat).await, [text(ParcelKind::Answer, "Moss grows.")]);
}

#[tokio::test]
async fn a_correction_drops_an_answer_that_was_not_sent() {
    for (failed, collected) in [(false, false), (false, true), (true, true)] {
        let f = fixture().await;
        let (chat, run) = f.chat(ChatKind::Owner).await;
        let first = f.answer(run.id, "It is watered.").await;
        if collected {
            f.collect().await;
        }
        if failed {
            assert!(f.store.fail(f.next(chat).await.id, "The room is gone.").await.unwrap());
        }
        f.check(run.id, first, true).await;
        assert_eq!(f.collect().await, 0, "it is being corrected");
        f.answer(run.id, "It is not watered.").await;
        f.end(run.id, RunStatus::Done, None).await;
        assert_eq!(f.collect().await, 1);
        assert_eq!(f.waiting(chat).await, [text(ParcelKind::Answer, "It is not watered.")]);
        let states: Vec<String> = f.outbox(chat).await.into_iter().map(|(.., state)| state).collect();
        assert_eq!(states, if collected { vec!["discarded", "waiting"] } else { vec!["waiting"] });
    }
}

#[tokio::test]
async fn a_correction_of_a_sent_answer_says_that_it_is_one() {
    // Also when only a part has gone, or nobody knows because it was being sent.
    for sent in ["all", "part", "sending"] {
        let f = fixture().await;
        let (chat, run) = f.chat(ChatKind::Owner).await;
        let first = f.answer(run.id, "It is watered.").await;
        f.collect().await;
        if sent == "all" {
            f.send_next(chat).await;
        } else {
            let parcel = f.next(chat).await.id;
            f.store.begin_send(parcel).await.unwrap();
            if sent == "part" {
                f.store.sent_part(parcel, None).await.unwrap();
                f.store.send_later(parcel, now(), "It is busy.").await.unwrap();
            }
        }
        f.check(run.id, first, true).await;
        let second = f.answer(run.id, "It is not watered.").await;
        assert_eq!(f.collect().await, 1);
        f.end(run.id, RunStatus::Done, None).await;
        assert_eq!(f.collect().await, 0);
        let outbox = f.outbox(chat).await;
        let expected =
            (ParcelKind::Correction, Some(second), "Correction:\n\nIt is not watered.".into(), "waiting".into());
        assert_eq!(outbox[1..], [expected], "{sent}");
        assert_eq!(
            outbox[0].3,
            ["sent", "discarded", "sending"][["all", "part", "sending"].iter().position(|s| *s == sent).unwrap()]
        );
    }
}

#[tokio::test]
async fn an_answer_that_stands_after_a_failed_correction_is_told_with_its_doubt() {
    for collected in [false, true] {
        let f = fixture().await;
        let (chat, run) = f.chat(ChatKind::Owner).await;
        let first = f.answer(run.id, "It is watered.").await;
        if collected {
            f.collect().await;
        }
        f.check(run.id, first, true).await;
        f.collect().await;
        f.end(run.id, RunStatus::Done, None).await;
        f.collect().await;
        let doubt = "A check found no sign that this was done: a task or reminder was set or changed.";
        let expected = [text(ParcelKind::Answer, "It is watered."), text(ParcelKind::Doubt, doubt)];
        assert_eq!(f.waiting(chat).await, expected, "{collected}");
        assert_eq!(f.collect().await, 0);
    }
}

#[tokio::test]
async fn an_answer_waits_for_its_check_with_hold() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let answer = f.answer(run.id, "It is watered.").await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 0);
    f.check(run.id, answer, false).await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 1);
    f.end(run.id, RunStatus::Done, None).await;
    // The doubt comes after it.
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 1);
    let kinds: Vec<ParcelKind> = f.waiting(chat).await.into_iter().map(|(kind, _)| kind).collect();
    assert_eq!(kinds, [ParcelKind::Answer, ParcelKind::Doubt]);
}

#[tokio::test]
async fn an_answer_goes_after_thirty_seconds_without_its_check() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let answer = f.answer(run.id, "It is watered.").await;
    let at: OffsetDateTime = sqlx::query_scalar("SELECT created_at FROM messages WHERE id = ?")
        .bind(answer)
        .fetch_one(&f.t.pool)
        .await
        .unwrap();
    let held = f.store.collect(at + seconds(29), HOLD).await.unwrap();
    assert_eq!((held.added, held.again_at), (0, Some(at + seconds(30))));
    assert_eq!(f.store.collect(at + seconds(30), HOLD).await.unwrap().added, 1);
    assert_eq!(f.waiting(chat).await, [text(ParcelKind::Answer, "It is watered.")]);
}

#[tokio::test]
async fn an_answer_that_is_not_checked_does_not_wait_with_hold() {
    let f = fixture().await;
    let (_, run) = f.chat(ChatKind::Owner).await;
    f.answer(run.id, "Moss.").await;
    f.end(run.id, RunStatus::Done, None).await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 1);
}

/// A reminder, as a task that fires leaves it behind.
async fn remind(f: &Fixture, thread: i64, content: &str) {
    let run: i64 = sqlx::query_scalar(
        "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?1, 'notice', 'done', ?2, ?2)
         RETURNING id",
    )
    .bind(thread)
    .bind(now())
    .fetch_one(&f.t.pool)
    .await
    .unwrap();
    for (role, content, hidden) in
        [("user", "[TASK 1] The system tells the user:", true), ("assistant", content, false)]
    {
        sqlx::query(
            "INSERT INTO messages (thread_id, run_id, role, content, hidden, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(thread)
        .bind(run)
        .bind(role)
        .bind(content)
        .bind(hidden)
        .bind(now())
        .execute(&f.t.pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_reminder_is_told_while_a_run_is_under_way_and_the_answer_is_not_lost() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.call(run.id, "fetch_url", json!({"url": "x"})).await;
    remind(&f, f.thread(chat).await, "Reminder: water it").await;
    assert_eq!((f.collect().await, f.collect().await), (1, 0));
    f.answer(run.id, "Moss.").await;
    f.end(run.id, RunStatus::Done, None).await;
    assert_eq!((f.collect().await, f.collect().await), (1, 0));
    let expected = [text(ParcelKind::Answer, "Reminder: water it"), text(ParcelKind::Answer, "Moss.")];
    assert_eq!(f.waiting(chat).await, expected);
}

#[tokio::test]
async fn what_is_found_at_once_is_told_in_the_order_it_was_written() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    // Its run is the later one, but the answer comes after it.
    remind(&f, f.thread(chat).await, "Reminder: water it").await;
    f.answer(run.id, "Moss.").await;
    assert_eq!(f.collect().await, 2);
    let expected = [text(ParcelKind::Answer, "Reminder: water it"), text(ParcelKind::Answer, "Moss.")];
    assert_eq!(f.waiting(chat).await, expected);
}

#[tokio::test]
async fn nothing_overtakes_an_answer_that_waits_for_its_check() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let answer = f.answer(run.id, "It is watered.").await;
    remind(&f, f.thread(chat).await, "Reminder: water it").await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 0);
    f.check(run.id, answer, false).await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 2);
    let expected = [text(ParcelKind::Answer, "It is watered."), text(ParcelKind::Answer, "Reminder: water it")];
    assert_eq!(f.waiting(chat).await, expected);
}

#[tokio::test]
async fn a_correction_that_takes_long_holds_up_no_reminder() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let first = f.answer(run.id, "It is watered.").await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 0);
    f.check(run.id, first, true).await;
    remind(&f, f.thread(chat).await, "Reminder: water it").await;
    assert_eq!(f.store.collect(now(), HOLD).await.unwrap().added, 1);
    // Without another answer the first one stands, although a later message has been told.
    f.end(run.id, RunStatus::Done, None).await;
    f.store.collect(now(), HOLD).await.unwrap();
    let texts: Vec<String> = f.waiting(chat).await.into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts[..2], ["Reminder: water it", "It is watered."]);
}

#[tokio::test]
async fn a_failed_run_without_an_answer_is_told_in_the_words_of_the_web() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.call(run.id, "fetch_url", json!({"url": "x"})).await;
    f.end(run.id, RunStatus::Failed, Some("The model returned nothing.")).await;
    assert_eq!((f.collect().await, f.collect().await), (1, 0));
    let expected = (ParcelKind::Failure, Some(run.id), "The model returned nothing.".into(), "waiting".into());
    assert_eq!(f.outbox(chat).await, [expected]);
}

#[tokio::test]
async fn an_answer_that_a_later_call_has_outdated_is_not_sent_before_the_failure() {
    for (sent, status) in [(false, RunStatus::Failed), (true, RunStatus::Failed), (false, RunStatus::Cancelled)] {
        let f = fixture().await;
        let (chat, run) = f.chat(ChatKind::Owner).await;
        let first = f.answer(run.id, "It is not watered.").await;
        f.collect().await;
        if sent {
            f.send_next(chat).await;
        }
        f.check(run.id, first, true).await;
        f.call(run.id, "execute_shell", json!({"command": "water"})).await;
        f.end(run.id, status, (status == RunStatus::Failed).then_some("It broke.")).await;
        f.collect().await;
        let failure = (status == RunStatus::Failed).then(|| text(ParcelKind::Failure, "It broke."));
        assert_eq!(f.waiting(chat).await, failure.into_iter().collect::<Vec<_>>());
        assert_eq!(f.outbox(chat).await[0].3, if sent { "sent" } else { "discarded" });
    }
}

#[tokio::test]
async fn half_an_answer_is_a_failure_and_a_stop_is_told_by_nobody() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.say(run.id, vec![message(Role::Assistant, "Moss gr"), hidden(CUT_OFF)]).await;
    f.end(run.id, RunStatus::Failed, Some("It is away.")).await;
    f.collect().await;
    assert_eq!(f.waiting(chat).await, [text(ParcelKind::Failure, "It is away.")]);

    f.store.receive(MATRIX, &[arrived("2", ChatKind::Owner)], None).await.unwrap();
    let run = f.accept(chat).await;
    f.end(run.id, RunStatus::Cancelled, None).await;
    assert_eq!(f.collect().await, 0);
}

#[tokio::test]
async fn what_was_archived_before_it_was_told_is_told_all_the_same() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.answer(run.id, "Moss.").await;
    f.end(run.id, RunStatus::Done, None).await;
    let new = f.store.start_over(f.thread(chat).await, hidden("Begin.")).await.unwrap().unwrap();
    f.answer(new.id, "Hello.").await;
    f.end(new.id, RunStatus::Done, None).await;
    f.collect().await;
    assert_eq!(f.waiting(chat).await, [text(ParcelKind::Answer, "Moss."), text(ParcelKind::Answer, "Hello.")]);
}

#[tokio::test]
async fn an_answer_to_a_question_from_the_web_begins_with_it() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.answer(run.id, "One.").await;
    f.end(run.id, RunStatus::Done, None).await;
    let asked = "What grows\nthere?\n\n<outside source=\"attachment\">A long text.</outside>";
    let run = f.store.enqueue(f.thread(chat).await, message(Role::User, asked)).await.unwrap();
    f.answer(run.id, "Moss.").await;
    f.end(run.id, RunStatus::Done, None).await;
    f.collect().await;
    let expected = [text(ParcelKind::Answer, "One."), text(ParcelKind::Answer, "> What grows there?\n\nMoss.")];
    assert_eq!(f.waiting(chat).await, expected);
}

#[tokio::test]
async fn the_owner_is_asked_about_calls_of_the_chat_and_of_its_workers() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let input = json!({"command": "echo '```'\nrm\u{202e} -r moss"});
    let own = f.waiting_call(run.id, &input, Some("It follows text from elsewhere.")).await;
    assert_eq!((f.collect().await, f.collect().await), (1, 0));
    let expected = format!(
        "Kuang asks for approval. It follows text from elsewhere.\n\n````\nexecute_shell\ncommand: echo '```'\n\
         rm\\u{{202e}} -r moss\n````\n\nAnswer with `/allow {own}` or `/deny {own}`."
    );
    let first = f.outbox(chat).await.remove(0);
    assert_eq!(first, (ParcelKind::Approval, Some(own), expected, "waiting".into()));

    f.store.decline_step(own, "No.").await.unwrap();
    let worker = NewWorker {
        parent: Parent::Call { run: run.id, message: 1, call: "c".into() },
        objective: "Count the moss.".into(),
        context: None,
        profile: "full_worker".into(),
        seconds: 300,
        needs: Vec::new(),
        not_before: None,
        run_if_failed: false,
        outside: false,
    };
    let Spawned::New(worker) = f.store.spawn(worker).await.unwrap() else { panic!("it is new") };
    f.end(run.id, RunStatus::Cancelled, None).await;
    f.collect().await;
    sqlx::query("UPDATE runs SET status = 'running' WHERE id = ?").bind(worker).execute(&f.t.pool).await.unwrap();
    let step = f.waiting_call(worker, &json!({"command": "ls"}), None).await;
    assert_eq!((f.collect().await, f.collect().await), (1, 0));
    let entry = f.outbox(chat).await.remove(1);
    assert_eq!((entry.0, entry.1), (ParcelKind::Approval, Some(step)));
    assert!(entry.2.starts_with(&format!("Worker {worker} asks for approval.\n\n```\nexecute_shell\ncommand: ls\n")));
}

#[tokio::test]
async fn an_approval_that_was_decided_elsewhere_is_discarded_and_holds_up_nothing() {
    for allowed in [true, false] {
        let f = fixture().await;
        let (chat, run) = f.chat(ChatKind::Owner).await;
        let step = f.waiting_call(run.id, &json!({"command": "ls"}), None).await;
        f.collect().await;
        let asked = f.next(chat).await;
        assert_eq!(asked.kind, ParcelKind::Approval);
        f.store.send_later(asked.id, now() + seconds(600), "It is away.").await.unwrap();
        remind(&f, f.thread(chat).await, "Reminder: water it").await;
        f.collect().await;
        assert_eq!(f.store.next_parcel(chat, now()).await.unwrap(), None, "it still waits for an answer");
        if allowed {
            assert!(f.store.approve_step(step).await.unwrap());
        } else {
            f.store.decline_step(step, "No.").await.unwrap();
        }
        assert_eq!(f.next(chat).await.parcel, Parcel::Text { markdown: "Reminder: water it".into() });
        let states: Vec<String> = f.outbox(chat).await.into_iter().map(|(.., state)| state).collect();
        assert_eq!(states, ["discarded", "waiting"]);
    }
}

#[tokio::test]
async fn others_are_told_of_no_approval_and_no_doubt() {
    for kind in [ChatKind::Guest, ChatKind::Group] {
        let f = fixture().await;
        let (chat, run) = f.chat(kind).await;
        let step = f.waiting_call(run.id, &json!({"command": "ls"}), None).await;
        assert_eq!(f.collect().await, 0);
        f.store.decline_step(step, "No.").await.unwrap();
        let answer = f.answer(run.id, "It is watered.").await;
        f.check(run.id, answer, false).await;
        f.end(run.id, RunStatus::Done, None).await;
        f.collect().await;
        assert_eq!(f.waiting(chat).await, [text(ParcelKind::Answer, "It is watered.")]);
    }
}

#[tokio::test]
async fn a_file_that_a_call_has_sent_is_told_before_the_answer_after_it() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    // Some servers give every call the same id.
    let first = sent_file(&f.store, run.id, "c", "Moss", NewFile { workspace_path: None, ..file() }).await;
    let second = sent_file(&f.store, run.id, "c", "", NewFile { name: "fern.jpg".into(), ..file() }).await;
    f.answer(run.id, "Here they are.").await;
    f.end(run.id, RunStatus::Done, None).await;
    assert_eq!((f.collect().await, f.collect().await), (3, 0));
    assert_eq!(f.outbox(chat).await[0].1, Some(first));
    assert_eq!(f.send_next(chat).await.parcel, Parcel::File { file: first, caption: "Moss".into() });
    assert_eq!(f.send_next(chat).await.parcel, Parcel::File { file: second, caption: String::new() });
    assert_eq!(f.next(chat).await.parcel, Parcel::Text { markdown: "Here they are.".into() });
}

#[tokio::test]
async fn a_file_is_told_while_the_run_is_still_under_way_and_only_to_the_owner() {
    for (kind, told) in [(ChatKind::Owner, 1), (ChatKind::Guest, 0)] {
        let f = fixture().await;
        let (_, run) = f.chat(kind).await;
        sent_file(&f.store, run.id, "c", "Moss", file()).await;
        assert_eq!((f.collect().await, f.collect().await), (told, 0), "{kind:?}");
    }
}

#[tokio::test]
async fn a_file_goes_into_the_table_only_with_the_end_of_its_step() {
    let f = fixture().await;
    let (_, run) = f.chat(ChatKind::Owner).await;
    let input = json!({"path": "moss.jpg"});
    let begin = || f.store.begin_step(run.id, StepKind::Tool, StepStatus::Started, "send_file", Some("c"), &input);
    let step = begin().await.unwrap().id;
    let failed = StepEnd { status: StepStatus::Failed, ..done() };
    f.store.end_step_with_file(step, failed, Vec::new(), &file()).await.unwrap_err();
    assert_eq!(count(&f.t.pool, "files").await, 0);
    assert!(f.store.end_step_with_file(step, done(), Vec::new(), &file()).await.unwrap());
    // One whose step has ended already gives no second file.
    assert!(!f.store.end_step_with_file(step, done(), Vec::new(), &file()).await.unwrap());
    let step = begin().await.unwrap().id;
    f.end(run.id, RunStatus::Cancelled, None).await;
    assert!(!f.store.end_step_with_file(step, done(), Vec::new(), &file()).await.unwrap());
    assert_eq!(count(&f.t.pool, "files").await, 1);
}

#[tokio::test]
async fn threads_of_the_web_are_not_collected() {
    let f = fixture().await;
    let thread = f.store.thread(f.t.user, Some("a"), Origin::Web).await.unwrap().id;
    let run = f.store.enqueue(thread, message(Role::User, "go")).await.unwrap();
    f.waiting_call(run.id, &json!({"command": "ls"}), None).await;
    f.answer(run.id, "Moss.").await;
    assert_eq!(f.collect().await, 0);
}

#[tokio::test]
async fn the_order_is_kept_while_an_earlier_entry_waits() {
    let f = fixture().await;
    let all = ["1", "2"].map(|event| arrived(event, ChatKind::Owner));
    f.store.receive(MATRIX, &all, None).await.unwrap();
    let chat = support::chats_with_received(&f.store, now()).await[0];
    for reply in ["one", "two"] {
        let received = f.store.next_received(chat, now()).await.unwrap().unwrap().id;
        f.store.answer_command(received, reply).await.unwrap();
    }
    let first = f.next(chat).await;
    assert_eq!((first.kind, first.part, first.tries), (ParcelKind::Reply, 0, 0));
    f.store.begin_send(first.id).await.unwrap();
    assert!(f.store.sent_part(first.id, None).await.unwrap());
    let soon = now() + seconds(5);
    assert!(f.store.send_later(first.id, soon, "It is busy.").await.unwrap());
    assert_eq!(f.store.next_parcel(chat, now()).await.unwrap(), None);
    let again = f.store.next_parcel(chat, soon).await.unwrap().unwrap();
    assert_eq!((again.id, again.part, again.tries), (first.id, 1, 1));

    // One that was being sent when the server stopped comes again.
    f.store.begin_send(first.id).await.unwrap();
    assert_eq!(f.next(chat).await.id, first.id);
    assert!(f.store.sent(first.id).await.unwrap());
    assert_eq!(f.next(chat).await.parcel, Parcel::Text { markdown: "two".into() });
}

#[tokio::test]
async fn a_failed_entry_lets_the_next_one_go_and_can_be_sent_again_or_discarded() {
    let f = fixture().await;
    let all = ["1", "2"].map(|event| arrived(event, ChatKind::Owner));
    f.store.receive(MATRIX, &all, None).await.unwrap();
    let chat = support::chats_with_received(&f.store, now()).await[0];
    for reply in ["one", "two"] {
        let received = f.store.next_received(chat, now()).await.unwrap().unwrap().id;
        f.store.answer_command(received, reply).await.unwrap();
    }
    let first = f.next(chat).await;
    assert!(!f.store.retry(first.id).await.unwrap() && !f.store.discard(first.id).await.unwrap());
    f.store.begin_send(first.id).await.unwrap();
    assert!(f.store.fail(first.id, "The room is gone.").await.unwrap());
    let second = f.next(chat).await;
    assert_ne!(second.id, first.id);
    // Whoever was still sending it changes nothing.
    assert!(!f.store.sent(first.id).await.unwrap() && !f.store.sent_part(first.id, None).await.unwrap());
    assert!(!f.store.begin_send(first.id).await.unwrap());

    assert!(f.store.retry(first.id).await.unwrap());
    let again = f.next(chat).await;
    assert_eq!((again.id, again.tries), (first.id, 0));
    assert!(again.created_at > first.created_at, "it is given up by its age");
    f.store.fail(first.id, "The room is gone.").await.unwrap();
    assert!(f.store.discard(first.id).await.unwrap());
    assert!(!f.store.retry(first.id).await.unwrap());
    assert_eq!(f.next(chat).await.id, second.id);
}

#[tokio::test]
async fn each_run_of_a_group_sees_only_its_own_messages() {
    for (kind, seen) in
        [(ChatKind::Group, vec!["text of 2"]), (ChatKind::Guest, vec!["text of first", "Moss.", "text of 2"])]
    {
        let f = fixture().await;
        let (chat, run) = f.chat(kind).await;
        f.answer(run.id, "Moss.").await;
        f.end(run.id, RunStatus::Done, None).await;
        let summary = "INSERT INTO summaries (thread_id, content, outside, created_at) VALUES (?, 'Earlier.', 0, ?)";
        sqlx::query(summary).bind(run.thread_id).bind(now()).execute(&f.t.pool).await.unwrap();
        f.store.receive(MATRIX, &[arrived("2", kind)], None).await.unwrap();
        let run = f.accept(chat).await;
        let context = f.store.context(&run).await.unwrap();
        let contents: Vec<&str> = context.messages.iter().map(|message| message.content.as_str()).collect();
        assert_eq!(contents, seen);
        assert_eq!(context.summary.is_some(), kind == ChatKind::Guest);
    }
}

#[tokio::test]
async fn an_approval_that_is_decided_just_before_it_is_sent_is_not_sent() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let step = f.waiting_call(run.id, &json!({"command": "ls"}), None).await;
    f.collect().await;
    let asked = f.next(chat).await;
    assert!(f.store.approve_step(step).await.unwrap());
    assert!(!f.store.begin_send(asked.id).await.unwrap());
    assert_eq!(f.outbox(chat).await[0].3, "discarded");
}

#[tokio::test]
async fn an_answer_that_is_outdated_by_now_is_not_sent() {
    // Another answer is there, or a call has made it untrue and the run has failed since.
    for fails in [false, true] {
        let f = fixture().await;
        let (chat, run) = f.chat(ChatKind::Owner).await;
        let first = f.answer(run.id, "It is not watered.").await;
        f.collect().await;
        let parcel = f.next(chat).await.id;
        f.check(run.id, first, true).await;
        if fails {
            f.call(run.id, "execute_shell", json!({"command": "water"})).await;
            f.end(run.id, RunStatus::Failed, Some("It broke.")).await;
        } else {
            f.answer(run.id, "It is watered.").await;
        }
        assert!(!f.store.begin_send(parcel).await.unwrap());
        assert_eq!(f.outbox(chat).await[0].3, "discarded");
        f.collect().await;
        let expected = match fails {
            true => text(ParcelKind::Failure, "It broke."),
            false => text(ParcelKind::Answer, "It is watered."),
        };
        assert_eq!(f.waiting(chat).await, [expected]);
    }
}

#[tokio::test]
async fn an_answer_that_stands_or_is_only_being_corrected_is_sent() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let first = f.answer(run.id, "It is watered.").await;
    f.collect().await;
    let parcel = f.next(chat).await.id;
    f.check(run.id, first, true).await;
    assert!(f.store.begin_send(parcel).await.unwrap());
    f.end(run.id, RunStatus::Done, None).await;
    assert!(f.store.begin_send(parcel).await.unwrap(), "the first answer stands");
}

#[tokio::test]
async fn an_outdated_answer_that_is_put_back_does_not_go_after_its_correction() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    let first = f.answer(run.id, "It is watered.").await;
    f.collect().await;
    let parcel = f.next(chat).await.id;
    assert!(f.store.begin_send(parcel).await.unwrap());
    f.check(run.id, first, true).await;
    f.answer(run.id, "It is not watered.").await;
    f.collect().await;
    assert!(f.store.send_later(parcel, now(), "It is away.").await.unwrap());
    assert!(!f.store.begin_send(f.next(chat).await.id).await.unwrap());
    let next = f.next(chat).await;
    assert_eq!(next.parcel, Parcel::Text { markdown: "Correction:\n\nIt is not watered.".into() });
    assert!(f.store.begin_send(next.id).await.unwrap());
}

#[tokio::test]
async fn the_chats_with_something_to_send_are_listed_with_their_times() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    assert_eq!(f.store.chats_to_send().await.unwrap(), []);
    let step = f.waiting_call(run.id, &json!({"command": "ls"}), None).await;
    f.collect().await;
    let due = |at| Due { chat, channel: MATRIX, kind: ChatKind::Owner, at };
    assert_eq!(f.store.chats_to_send().await.unwrap(), [due(None)]);
    let soon = now() + seconds(60);
    f.store.send_later(f.next(chat).await.id, soon, "It is away.").await.unwrap();
    remind(&f, f.thread(chat).await, "Reminder: water it").await;
    f.collect().await;
    assert_eq!(f.store.chats_to_send().await.unwrap(), [due(Some(soon))]);
    // Then nobody has to be asked any more, and what comes after it can go at once.
    f.store.decline_step(step, "No.").await.unwrap();
    assert_eq!(f.store.chats_to_send().await.unwrap(), [due(None)]);
}

#[tokio::test]
async fn a_message_can_be_put_off() {
    let f = fixture().await;
    f.store.receive(MATRIX, &[arrived("1", ChatKind::Owner)], None).await.unwrap();
    let chat = f.store.chats_to_answer().await.unwrap().remove(0);
    assert_eq!((chat.channel, chat.at), (MATRIX, None));
    let received = f.store.next_received(chat.chat, now()).await.unwrap().unwrap();
    let soon = now() + seconds(10);
    assert!(f.store.answer_later(received.id, soon).await.unwrap());
    assert_eq!(f.store.chats_to_answer().await.unwrap()[0].at, Some(soon));
    assert_eq!(f.store.next_received(chat.chat, soon).await.unwrap().unwrap().tries, 1);
    f.store.decline(received.id, None).await.unwrap();
    assert!(!f.store.answer_later(received.id, soon).await.unwrap());
}

#[tokio::test]
async fn a_new_conversation_and_the_end_of_its_message_are_saved_together() {
    let f = fixture().await;
    let (chat, run) = f.chat(ChatKind::Owner).await;
    f.store.receive(MATRIX, &[arrived("2", ChatKind::Owner)], None).await.unwrap();
    let received = f.store.next_received(chat, now()).await.unwrap().unwrap().id;
    let begin = async || f.store.start_over_for(received, hidden("Begin.")).await;
    assert!(begin().await.unwrap().is_none(), "a run is still open");
    f.end(run.id, RunStatus::Done, None).await;
    execute(&f.t.pool, "CREATE TRIGGER no BEFORE UPDATE ON received BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    begin().await.unwrap_err();
    assert_eq!(count(&f.t.pool, "runs").await, 1);
    execute(&f.t.pool, "DROP TRIGGER no").await;
    assert!(begin().await.unwrap().is_some());
    assert_eq!(f.store.next_received(chat, now()).await.unwrap(), None);
    // As after a kill in the middle, when it is found once more.
    begin().await.unwrap_err();
}

/// The loops look every minute at least, also when nothing has happened for years.
#[tokio::test]
async fn no_query_of_an_idle_round_reads_all_of_a_table_that_grows() {
    let queries = [
        ("chats_to_answer", "SELECT MIN(id) FROM received"),
        ("chats_to_send", "SELECT MIN(id) FROM outbox"),
        ("chats_at_work", "AS chat, r.id = (SELECT"),
        ("new_received", "FROM received WHERE id = ? AND state = 'new'"),
        ("overtaking", "json_array_length"),
        ("first_received", "SELECT id AS \"id!\" FROM received INDEXED BY received_new"),
        ("first_parcel", "SELECT id AS \"id!\" FROM outbox WHERE chat_id = ? AND state IN"),
        ("told_last", "r.ended_at IS NOT NULL AND r.id > c.told_run"),
        ("decision", "FROM chats c CROSS JOIN outbox o"),
        ("questions", "o.kind = 'approval' AND o.item = s.id"),
        ("runs", "FROM messages m WHERE m.run_id = r.id AND m.id > ?3"),
        ("next_parcel", "AS \"is_settled!: bool\""),
        ("is_told", "kind IN ('answer','correction')"),
        ("files", "files f ON f.step_id = s.id WHERE s.run_id"),
        ("asked_elsewhere", "FROM received WHERE message_id = ? LIMIT 1"),
        ("last_sender", "SELECT sender FROM received"),
        ("drop_unsent", "ended_at = ?\n         WHERE chat_id = ? AND kind = 'answer'"),
        ("was_sent", "OR part > 0"),
        ("given_thumb", "OR EXISTS (SELECT 1 FROM outbox o WHERE o.chat_id = c.id"),
        ("known_reaction", "'$.reaction') IS NOT NULL"),
        ("undone", "AND event = ?2 AND chat_id = ?1 AND sender = ?3"),
        ("undone_thumb", "DELETE FROM thumbs WHERE received_id ="),
        ("taken_thumb", "DELETE FROM thumbs WHERE event ="),
        ("newest_thumb", "AS \"up: bool\" FROM thumbs WHERE run_id"),
        ("is_unfinished", "AS \"is_unfinished!: bool\""),
        ("early_reactions", "FROM early_reactions e"),
    ];
    let f = fixture().await;
    let mut found = Vec::new();
    for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.sqlx")).unwrap() {
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(file.unwrap().path()).unwrap()).unwrap();
        let query = saved["query"].as_str().unwrap();
        let Some((name, _)) = queries.iter().find(|(_, part)| query.contains(part)) else { continue };
        found.push(*name);
        let plan = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}"));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(plan).fetch_all(&f.t.pool).await.unwrap();
        for (.., step) in plan {
            // There are as many chats as people, and these indexes have only what is open.
            let few = format!("{step} ").starts_with("SCAN c ")
                || step == "SCAN CONSTANT ROW"
                || ["INDEX received_new", "INDEX outbox_open", "INDEX runs_open"].iter().any(|i| step.contains(i));
            assert!(!step.starts_with("SCAN") || few, "{name}: {step}");
            // From some number on, which is most of the table when the chat has been quiet for long.
            assert!(!step.contains("rowid>"), "{name}: {step}");
            // All that has ever come there, of which only the last is looked at.
            assert!(!step.contains("received_chat") || name == &"last_sender", "{name}: {step}");
        }
    }
    found.sort_unstable();
    let mut wanted = queries.map(|(name, _)| name);
    wanted.sort_unstable();
    assert_eq!(found, wanted);
}
