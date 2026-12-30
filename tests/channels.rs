//! From a message in a messenger to its answer there, with a stand-in for the messenger.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use kuang::background::schedule::Schedule;
use kuang::channels::courier::Courier;
use kuang::channels::inbox::Inbox;
use kuang::channels::{
    Arrived, Author, ChannelName, ChannelParts, ChatKind, Media, MediaKind, Quoted, Reaction, SendError, State,
};
use kuang::config::{Permission, Settings};
use kuang::service::Service;
use kuang::store::{
    Added, NewMessage, NewTask, Role, Run, RunStatus, StepEnd, StepKind, StepStatus, Store, TaskMode, Usage,
};
use serde_json::json;
use support::engine::{Fixture, calls, engine_with, until};
use support::fake_channel::{FakeChannel, Gone};
use support::llm::Waits;
use support::model_server::Reply;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;

const MATRIX: ChannelName = ChannelName::Matrix;
const OWN: &str = "!own:example.org";
const BOB: &str = "!bob:example.org";
const GARDEN: &str = "!all:example.org";
const OWNER_ONLY: &str = "This command is for the owner only.";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

struct World {
    f: Fixture,
    channel: Arc<FakeChannel>,
    service: Service,
    inbox: Option<Inbox>,
    courier: Option<Courier>,
}

fn matrix(s: &mut Settings) {
    s.matrix = Some(
        toml::from_str(
            r#"
homeserver = "http://127.0.0.1:1"
user_id = "@kuang:example.org"
owners = ["@alice:example.org"]
guests = ["@bob:example.org"]
groups = ["!all:example.org"]
"#,
        )
        .unwrap(),
    );
}

/// With both loops, and with the keeper.
async fn world() -> World {
    world_with(|_| {}).await
}

async fn world_with(change: impl FnOnce(&mut Settings)) -> World {
    let mut world = quiet(change).await;
    world.service.resume().await.unwrap();
    world.start();
    world
}

/// Before any loop has begun.
async fn quiet(change: impl FnOnce(&mut Settings)) -> World {
    let f = engine_with(|s| {
        matrix(s);
        change(s);
    })
    .await;
    let service = f.service();
    World { service, channel: FakeChannel::new(MATRIX), f, inbox: None, courier: None }
}

fn message(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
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

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// A message in the chat with this address.
fn from(address: &str, event: &str, text: &str) -> Arrived {
    let (kind, sender) = match address {
        BOB => (ChatKind::Guest, "@bob:example.org"),
        GARDEN => (ChatKind::Group, "@alice:example.org"),
        _ => (ChatKind::Owner, "@alice:example.org"),
    };
    Arrived {
        event: event.into(),
        address: address.into(),
        chat_name: address.into(),
        sender: sender.into(),
        kind,
        text: text.into(),
        quoted: None,
        forwarded: false,
        media: Vec::new(),
        reaction: None,
        sent_at: now(),
    }
}

fn media(kind: MediaKind, name: &str, mime: &str) -> Media {
    Media { kind, name: name.into(), mime: mime.into(), bytes: 10, seconds: None, source: json!({}) }
}

fn later(reason: &str) -> SendError {
    SendError::Later { after: None, reason: reason.into() }
}

impl World {
    fn start(&mut self) {
        let parts = ChannelParts { service: self.service.clone(), channels: vec![self.channel.clone()] };
        self.inbox = Some(Inbox::start(parts.clone()));
        self.courier = Some(Courier::start(parts));
    }

    fn courier_only(&mut self) {
        let parts = ChannelParts { service: self.service.clone(), channels: vec![self.channel.clone()] };
        self.courier = Some(Courier::start(parts));
    }

    fn store(&self) -> &Store {
        &self.f.store.store
    }

    fn says(&self, text: &str) {
        self.f.server.reply(Reply::Text(text.into()));
    }

    async fn arrive(&self, messages: Vec<Arrived>) {
        self.service.arrived(MATRIX, messages, None).await.unwrap();
    }

    async fn count(&self, table: &str) -> i64 {
        let sql = sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}"));
        sqlx::query_scalar(sql).fetch_one(&self.f.store.pool).await.unwrap()
    }

    /// Until this query gives 1.
    async fn until(&self, sql: &'static str) {
        let start = std::time::Instant::now();
        while sqlx::query_scalar::<_, i64>(sql).fetch_one(&self.f.store.pool).await.unwrap() != 1 {
            assert!(start.elapsed() < Duration::from_secs(20), "not yet: {sql}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// As [`World::until`], for what is tried several times before.
    async fn long_until(&self, sql: &'static str) {
        let start = std::time::Instant::now();
        while sqlx::query_scalar::<_, i64>(sql).fetch_one(&self.f.store.pool).await.unwrap() != 1 {
            assert!(start.elapsed() < Duration::from_secs(90), "not yet: {sql}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn execute(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(&self.f.store.pool).await.unwrap();
    }

    /// The state and error of each entry of the outbox.
    async fn outbox(&self) -> Vec<(String, Option<String>)> {
        let sql = "SELECT state, error FROM outbox ORDER BY id";
        sqlx::query_as(sql).fetch_all(&self.f.store.pool).await.unwrap()
    }

    /// What the user has said in each run, as it is saved.
    async fn asked(&self) -> Vec<(String, bool)> {
        let sql = "SELECT content, outside FROM messages WHERE role = 'user' AND NOT hidden ORDER BY id";
        sqlx::query_as(sql).fetch_all(&self.f.store.pool).await.unwrap()
    }

    /// A run in a new chat that no engine works on.
    async fn run_by_hand(&self, address: &str) -> Run {
        self.store().receive(MATRIX, &[from(address, address, "go")], None).await.unwrap();
        for chat in support::chats_with_received(self.store(), now()).await {
            let received = self.store().next_received(chat, now()).await.unwrap().unwrap();
            if received.arrived.address == address {
                let run = self
                    .store()
                    .accept(received.id, message(Role::User, "go"), Vec::new(), None)
                    .await
                    .unwrap()
                    .unwrap();
                self.store().set_status(run.id, RunStatus::Running).await.unwrap();
                return run;
            }
        }
        panic!("it has not arrived");
    }

    async fn answers(&self, run: &Run, text: &str) -> i64 {
        let input = json!({});
        let step = self.store().begin_step(run.id, StepKind::Model, StepStatus::Started, "m", None, &input);
        let messages = vec![message(Role::Assistant, text)];
        self.store().end_step_with_ids(step.await.unwrap().id, done(), messages).await.unwrap().unwrap()[0]
    }

    async fn check(&self, run: &Run, answer: i64, corrects: bool) {
        let input = json!({ "message": answer });
        let step = self.store().begin_step(run.id, StepKind::Check, StepStatus::Started, "check", None, &input);
        let step = step.await.unwrap().id;
        let correction = corrects.then(|| NewMessage { hidden: true, ..message(Role::User, "No tool did it.") });
        assert!(self.store().end_check(step, done(), Vec::new(), None, correction).await.unwrap());
    }

    async fn ends(&self, run: &Run) {
        assert!(self.store().end_run(run.id, RunStatus::Done, None).await.unwrap());
    }

    /// A chat with replies that wait to be sent. No inbox may run, because it would take the messages first.
    async fn replies(&self, address: &str, texts: &[&str]) {
        for text in texts {
            let event = format!("{address} {text}");
            self.store().receive(MATRIX, &[from(address, &event, "/x")], None).await.unwrap();
            for chat in support::chats_with_received(self.store(), now()).await {
                let received = self.store().next_received(chat, now()).await.unwrap().unwrap();
                assert!(self.store().answer_command(received.id, text).await.unwrap());
            }
        }
    }
}

#[tokio::test]
async fn a_message_is_answered_in_its_chat() {
    let w = world().await;
    w.says("Moss.");
    w.arrive(vec![from(OWN, "1", "What grows there?")]).await;
    assert_eq!(w.channel.told(OWN, 1).await, ["Moss."]);
    let entry: i64 = sqlx::query_scalar("SELECT id FROM outbox").fetch_one(&w.f.store.pool).await.unwrap();
    let gone = Gone { address: OWN.into(), key: format!("kuang-{entry}-0"), text: "Moss.".into() };
    assert_eq!(w.channel.gone(), [gone]);
    assert_eq!(w.asked().await, [("What grows there?".to_owned(), false)]);
    assert_eq!(w.channel.receipts(), [(OWN.to_owned(), "1".to_owned())]);
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent' AND part = 1").await;

    // The messenger gives it again, as after a kill.
    w.arrive(vec![from(OWN, "1", "What grows there?")]).await;
    w.says("Fern.");
    w.arrive(vec![from(OWN, "2", "And there?")]).await;
    assert_eq!(w.channel.told(OWN, 2).await, ["Moss.", "Fern."]);
    assert_eq!(w.f.server.requests().len(), 2);
}

#[tokio::test]
async fn a_command_is_answered_and_starts_no_run() {
    let w = world().await;
    let with_file = Arrived { media: vec![media(MediaKind::File, "a.txt", "text/plain")], ..from(OWN, "3", "/status") };
    w.arrive(vec![from(OWN, "1", "/tasks"), from(OWN, "2", "/nonsense"), with_file]).await;
    let expected = [
        "There are no active or paused tasks in this thread.",
        "Unknown command. /commands lists them.",
        "A command takes no attachment, so send the two one after the other.",
    ];
    assert_eq!(w.channel.told(OWN, 3).await, expected);
    assert_eq!(w.count("runs").await, 0);

    w.says("Hello.");
    w.arrive(vec![from(OWN, "4", "/new")]).await;
    assert_eq!(w.channel.told(OWN, 4).await[3], "Hello.");
    assert_eq!(w.count("runs").await, 1);
    w.until("SELECT COUNT(*) = 4 FROM received WHERE state = 'done'").await;
}

#[tokio::test]
async fn a_restart_is_asked_for_once_the_command_is_done_with() {
    let mut w = quiet(|_| {}).await;
    w.f.supervised = true;
    w.service = w.f.service();
    w.start();
    w.arrive(vec![from(OWN, "1", "/restart")]).await;
    tokio::time::timeout(Duration::from_secs(20), w.service.restarting()).await.unwrap();
    // Or the next start would find it again and restart too, without end.
    let state: String = sqlx::query_scalar("SELECT state FROM received").fetch_one(&w.f.store.pool).await.unwrap();
    assert_eq!(state, "done");
    assert_eq!(w.channel.told(OWN, 1).await, ["Kuang restarts now and is back in a moment."]);
}

#[tokio::test]
async fn messages_of_a_chat_stay_in_order_while_the_first_waits_and_other_chats_go_on() {
    let w = world().await;
    let gate = CancellationToken::new();
    w.channel.wait_for(&gate);
    w.channel.media("moss.txt", Ok(b"soft".to_vec()));
    let slow = Arrived { media: vec![media(MediaKind::File, "moss.txt", "text/plain")], ..from(OWN, "1", "Read it.") };
    w.arrive(vec![slow, from(OWN, "2", "/tasks"), from(BOB, "3", "Hello?")]).await;
    w.says("Hello, Bob.");
    w.until("SELECT COUNT(*) FROM runs WHERE status = 'done'").await;
    let open = "SELECT group_concat(event, ',') FROM received WHERE state = 'new'";
    let open: String = sqlx::query_scalar(open).fetch_one(&w.f.store.pool).await.unwrap();
    assert_eq!(open, "1,2");
    w.says("It is soft.");
    gate.cancel();
    w.channel.told(OWN, 2).await;
    let order = "SELECT group_concat(kind, ',') FROM (SELECT o.kind FROM outbox o JOIN chats c ON c.id = o.chat_id
                 WHERE c.kind = 'owner' ORDER BY o.id)";
    let order: String = sqlx::query_scalar(order).fetch_one(&w.f.store.pool).await.unwrap();
    // The command does not wait for the answer of the run before it.
    assert!(["reply,answer", "answer,reply"].contains(&order.as_str()), "{order}");
}

#[tokio::test]
async fn guests_and_groups_are_refused_what_is_the_owners() {
    let w = world().await;
    let commands = ["/allow 1", "/deny 1", "/tasks"];
    for address in [BOB, GARDEN] {
        let messages = commands.iter().map(|text| from(address, &format!("{address}{text}"), text)).collect();
        w.arrive(messages).await;
        assert_eq!(w.channel.told(address, 3).await, [OWNER_ONLY; 3], "{address}");
    }
}

#[tokio::test]
async fn an_approval_is_asked_for_and_answered_in_the_chat() {
    for (command, said, answer) in [("allow", "allowed", "Written."), ("deny", "declined", "Then not.")] {
        let w = world_with(|s| {
            s.tools.insert("write_file".into(), Permission::Ask);
        })
        .await;
        w.f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
        w.arrive(vec![from(OWN, "1", "Write it.")]).await;
        let asked = w.channel.told(OWN, 1).await.remove(0);
        let step: i64 = sqlx::query_scalar("SELECT id FROM steps WHERE status = 'waiting'")
            .fetch_one(&w.f.store.pool)
            .await
            .unwrap();
        assert!(asked.starts_with("Kuang asks for approval."), "{asked}");
        assert!(asked.contains(&format!("/allow {step}")) && asked.contains("content: hello"), "{asked}");

        w.says(answer);
        w.arrive(vec![from(OWN, "2", &format!("/{command} {step}"))]).await;
        let mut told = w.channel.told(OWN, 3).await.split_off(1);
        told.sort();
        let mut expected = [format!("Call {step} is {said}."), answer.to_owned()];
        expected.sort();
        assert_eq!(told, expected);
        assert_eq!(w.f.place.workspace.join("a.txt").exists(), command == "allow");
    }
}

#[tokio::test]
async fn a_reminder_arrives() {
    let w = world().await;
    w.arrive(vec![from(OWN, "1", "/tasks")]).await;
    w.channel.told(OWN, 1).await;
    let thread: i64 = sqlx::query_scalar("SELECT thread_id FROM chats").fetch_one(&w.f.store.pool).await.unwrap();
    let task = NewTask {
        thread,
        content: "Water the moss".into(),
        schedule: Some(Schedule::Once { at: now() + Duration::from_millis(300) }),
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    assert!(matches!(w.store().add_task(task, now(), "UTC").await.unwrap(), Added::New(_)));
    let told = w.channel.told(OWN, 2).await;
    assert!(told[1].contains("Water the moss"), "{told:?}");
}

#[tokio::test]
async fn the_report_of_a_worker_arrives() {
    let w = world().await;
    w.f.server.reply(calls(&[("worker_delegation", json!({"objective": "Count the moss"}))]));
    // The worker can be asked before the chat has said its last word.
    w.f.server.follow(|request| {
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap()["content"].as_str().unwrap_or_default();
        let text = if last.contains("[WORKFLOW") || last.contains("[WORKER") {
            "There are seven."
        } else if last.starts_with("Count the moss") {
            "Seven."
        } else {
            "I have asked one."
        };
        (Duration::ZERO, Reply::Text(text.into()))
    });
    w.arrive(vec![from(OWN, "1", "How much moss is there?")]).await;
    assert_eq!(w.channel.told(OWN, 2).await, ["I have asked one.", "There are seven."]);
}

#[tokio::test]
async fn a_room_with_a_new_member_gets_nothing() {
    let mut w = quiet(|_| {}).await;
    let run = w.run_by_hand(OWN).await;
    w.channel.read_by(OWN, Ok(ChatKind::Group));
    w.answers(&run, "Your secret.").await;
    w.start();
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'failed'").await;
    let reason = "Others can read this chat by now, so this was not sent.";
    assert_eq!(w.outbox().await, [("failed".to_owned(), Some(reason.to_owned()))]);
    assert_eq!(w.channel.gone(), []);
    assert_eq!(w.channel.typing(), []);

    // Who is there can also not be known for now, and somebody can come between two parts.
    w.channel.read_by(OWN, Err(later("The server does not answer.")));
    w.ends(&run).await;
    // It would take the message that is answered here by hand.
    w.inbox.take().unwrap().shutdown().await;
    w.replies(OWN, &["Another secret."]).await;
    w.until("SELECT COUNT(*) FROM outbox WHERE tries = 1").await;
    assert_eq!(w.channel.gone(), []);
}

#[tokio::test]
async fn who_reads_a_chat_is_asked_before_each_part() {
    let mut w = quiet(|_| {}).await;
    let long = format!("{}\n\n{}", "a".repeat(5000), "b".repeat(5000));
    w.replies(OWN, &[&long]).await;
    w.courier_only();
    let gate = CancellationToken::new();
    w.channel.wait_for(&gate);
    until(|| w.channel.most_under_way() == 1).await;
    w.channel.read_by(OWN, Ok(ChatKind::Guest));
    gate.cancel();
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'failed' AND part = 1").await;
    assert_eq!(w.channel.texts(OWN), ["a".repeat(5000)]);
}

#[tokio::test]
async fn the_time_that_a_server_asks_for_is_kept() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    w.channel.fail(SendError::Later { after: Some(Duration::from_secs(90)), reason: "Too many requests.".into() });
    let began = now();
    w.courier_only();
    w.until("SELECT COUNT(*) FROM outbox WHERE tries = 1").await;
    let next: OffsetDateTime =
        sqlx::query_scalar("SELECT next_at FROM outbox WHERE tries = 1").fetch_one(&w.f.store.pool).await.unwrap();
    assert!((90..100).contains(&(next - began).whole_seconds()), "{next}");
    // The other one does not overtake it, but another chat goes on.
    w.replies(BOB, &["three"]).await;
    w.channel.told(BOB, 1).await;
    assert_eq!(w.channel.texts(OWN), [""; 0]);
    let waiting = || ("waiting".to_owned(), None);
    assert_eq!(w.outbox().await[..2], [("waiting".into(), Some("Too many requests.".into())), waiting()]);
}

#[tokio::test]
async fn it_is_tried_again_and_with_the_same_key() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    w.channel.fail(later("The server does not answer."));
    w.courier_only();
    w.until("SELECT COUNT(*) FROM outbox WHERE tries = 1").await;
    assert_eq!(w.channel.told(OWN, 2).await, ["one", "two"]);
    assert!(w.channel.gone()[0].key.ends_with("-0"));
    w.until("SELECT COUNT(*) = 2 FROM outbox WHERE state = 'sent' AND error IS NULL").await;
}

#[tokio::test]
async fn what_can_never_be_sent_fails_at_once_and_the_next_one_goes() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    w.channel.fail(SendError::Never("The room is gone.".into()));
    w.courier_only();
    assert_eq!(w.channel.told(OWN, 1).await, ["two"]);
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await;
    assert_eq!(w.outbox().await, [("failed".into(), Some("The room is gone.".into())), ("sent".into(), None)]);
}

#[tokio::test]
async fn after_a_day_it_is_given_up() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    let old = now() - Duration::from_secs(24 * 60 * 60 + 1);
    sqlx::query("UPDATE outbox SET created_at = ? WHERE id = 1").bind(old).execute(&w.f.store.pool).await.unwrap();
    w.channel.fail(later("The server does not answer."));
    w.courier_only();
    assert_eq!(w.channel.told(OWN, 1).await, ["two"]);
    assert_eq!(w.outbox().await[0], ("failed".into(), Some("The server does not answer.".into())));
}

/// As after months in which its messenger was not configured.
#[tokio::test]
async fn what_has_waited_for_more_than_a_week_goes_only_when_the_owner_says_so() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    let old = now() - Duration::from_secs(7 * 24 * 60 * 60 + 1);
    sqlx::query("UPDATE outbox SET created_at = ? WHERE id = 1").bind(old).execute(&w.f.store.pool).await.unwrap();
    w.courier_only();
    assert_eq!(w.channel.told(OWN, 1).await, ["two"]);
    let reason = "This has waited for more than a week, so it was not sent by itself.";
    assert_eq!(w.outbox().await[0], ("failed".into(), Some(reason.into())));
    assert!(w.store().retry(1).await.unwrap());
    assert_eq!(w.channel.told(OWN, 2).await, ["two", "one"]);
}

#[tokio::test]
async fn an_answer_goes_at_once_and_its_correction_after_it() {
    let mut w = quiet(|s| s.checks.answers = true).await;
    w.courier_only();
    let run = w.run_by_hand(OWN).await;
    let answer = w.answers(&run, "It is watered.").await;
    assert_eq!(w.channel.told(OWN, 1).await, ["It is watered."]);
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await;
    w.check(&run, answer, true).await;
    w.answers(&run, "It is not watered.").await;
    assert_eq!(w.channel.told(OWN, 2).await[1], "Correction:\n\nIt is not watered.");
}

#[tokio::test]
async fn with_an_active_decision_model_an_answer_waits_for_its_check() {
    let mut w = quiet(|s| {
        s.checks.answers = true;
        let decision = "format = \"systemone\"\nbase_url = \"http://127.0.0.1:1\"\nmodel = \"d\"\nactive = true";
        s.decision = Some(toml::from_str(decision).unwrap());
    })
    .await;
    w.courier_only();
    let run = w.run_by_hand(OWN).await;
    let answer = w.answers(&run, "It is watered.").await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.count("outbox").await, 0);
    w.check(&run, answer, false).await;
    assert_eq!(w.channel.told(OWN, 1).await, ["It is watered."]);
    w.ends(&run).await;

    // Without its check it goes after 30 seconds, although nothing happens then.
    let run = w.run_by_hand("!other:example.org").await;
    let answer = w.answers(&run, "It is dry.").await;
    let at = now() - Duration::from_secs(29);
    let sql = "UPDATE messages SET created_at = ? WHERE id = ?";
    sqlx::query(sql).bind(at).bind(answer).execute(&w.f.store.pool).await.unwrap();
    w.replies(BOB, &["wakes the courier"]).await;
    assert_eq!(w.channel.told("!other:example.org", 1).await, ["It is dry."]);
}

#[tokio::test]
async fn an_answer_to_a_question_from_the_web_begins_with_it() {
    let w = world().await;
    w.arrive(vec![from(OWN, "1", "/tasks")]).await;
    w.channel.told(OWN, 1).await;
    let thread: i64 = sqlx::query_scalar("SELECT thread_id FROM chats").fetch_one(&w.f.store.pool).await.unwrap();
    w.says("Moss.");
    w.service.send(&w.f.user().await, thread, "What grows there?", None).await.unwrap();
    assert_eq!(w.channel.told(OWN, 2).await[1], "> What grows there?\n\nMoss.");
}

#[tokio::test]
async fn a_chat_whose_channel_is_not_configured_waits() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one"]).await;
    let signal = FakeChannel::new(ChannelName::Signal);
    let parts = ChannelParts { service: w.service.clone(), channels: vec![signal.clone()] };
    let courier = Courier::start(parts.clone());
    let inbox = Inbox::start(parts);
    w.store().receive(MATRIX, &[from(OWN, "later", "/tasks")], None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    courier.shutdown().await;
    inbox.shutdown().await;
    assert_eq!(signal.gone(), []);
    assert_eq!(w.outbox().await, [("waiting".to_owned(), None)]);
    w.start();
    assert_eq!(w.channel.told(OWN, 2).await[0], "one");
}

#[tokio::test]
async fn whoever_is_in_no_list_leaves_nothing_but_one_line_in_the_log() {
    let log = Waits::record();
    let w = quiet(|_| {}).await;
    let mallory = |event: &str, address: &str, kind| Arrived {
        sender: "@mallory:example.org".into(),
        kind,
        ..from(address, event, "a secret")
    };
    let other_group = Arrived { address: "!other:example.org".into(), ..from(GARDEN, "4", "a secret") };
    // Whatever a messenger says of a chat, a guest is not the owner.
    let guest = Arrived { kind: ChatKind::Owner, ..from(BOB, "5", "a secret") };
    let all = vec![
        mallory("1", OWN, ChatKind::Owner),
        mallory("2", GARDEN, ChatKind::Group),
        mallory("3", "!x:example.org", ChatKind::Guest),
        other_group,
        guest,
    ];
    assert_eq!(w.service.arrived(MATRIX, all.clone(), Some("a")).await.unwrap(), 0);
    w.service.arrived(MATRIX, all, Some("b")).await.unwrap();
    for table in ["received", "chats", "threads WHERE origin = 'matrix'", "outbox"] {
        assert_eq!(w.count(table).await, 0, "{table}");
    }
    assert_eq!(w.store().position(MATRIX).await.unwrap().as_deref(), Some("b"));
    let log = log.text();
    assert_eq!(log.matches("@mallory:example.org").count(), 1, "{log}");
    assert_eq!(log.matches("!other:example.org").count(), 1, "{log}");
    assert!(!log.contains("a secret"));
}

#[tokio::test]
async fn what_the_store_refuses_goes_back_to_the_channel() {
    let w = quiet(|_| {}).await;
    w.execute("CREATE TRIGGER no BEFORE INSERT ON received BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    let messages = vec![from(OWN, "1", "Hello?")];
    w.service.arrived(MATRIX, messages.clone(), Some("a")).await.unwrap_err();
    assert_eq!(w.store().position(MATRIX).await.unwrap(), None);
    w.execute("DROP TRIGGER no").await;
    assert_eq!(w.service.arrived(MATRIX, messages, Some("a")).await.unwrap(), 1);
}

#[tokio::test]
async fn whoever_has_left_the_lists_since_is_not_answered() {
    let mut w = quiet(|_| {}).await;
    w.arrive(vec![from(OWN, "1", "/tasks"), from(BOB, "2", "Hello?")]).await;
    w.f.restart(|s| s.matrix.as_mut().unwrap().guests.clear());
    w.service = w.f.service();
    w.start();
    w.channel.told(OWN, 1).await;
    w.until("SELECT COUNT(*) FROM received WHERE state = 'declined'").await;
    assert_eq!((w.count("runs").await, w.channel.receipts()), (0, vec![(OWN.to_owned(), "1".to_owned())]));
}

#[tokio::test]
async fn a_file_of_the_owner_is_kept_and_put_into_the_workspace() {
    let w = world().await;
    let mut sent = from(OWN, "1", "Read this.");
    sent.sent_at = OffsetDateTime::from_unix_timestamp(1_798_600_000).unwrap();
    sent.media = vec![
        media(MediaKind::File, "../moss.txt", "text/plain"),
        media(MediaKind::Image, "photo.png", "image/png"),
        // Its name and the messenger call it an image, which it is not.
        media(MediaKind::Image, "fern.png", "image/png"),
    ];
    w.channel.media("../moss.txt", Ok(b"soft".to_vec()));
    w.channel.media("photo.png", Ok(PNG.to_vec()));
    w.channel.media("fern.png", Ok(b"tall".to_vec()));
    w.says("Read.");
    w.arrive(vec![sent]).await;
    w.channel.told(OWN, 1).await;
    let expected = "Read this.\n\n<outside source=\"attachment\">\
        [file moss.txt (text/plain, 4 bytes), saved as inbox/2026-12-30-moss.txt]\n\
        [file fern.png (text/plain, 4 bytes), saved as inbox/2026-12-30-fern.png]</outside>";
    assert_eq!(w.asked().await, [(expected.to_owned(), true)]);
    let files: Vec<(String, String)> =
        sqlx::query_as("SELECT name, workspace_path FROM files ORDER BY id").fetch_all(&w.f.store.pool).await.unwrap();
    let file = |name: &str| (name.to_owned(), format!("inbox/2026-12-30-{name}"));
    assert_eq!(files, [file("moss.txt"), file("photo.png"), file("fern.png")]);
    assert_eq!(std::fs::read(w.f.place.workspace.join("inbox/2026-12-30-moss.txt")).unwrap(), b"soft");
}

#[tokio::test]
async fn of_a_guest_only_images_are_taken() {
    let w = world().await;
    let with = |event: &str, text: &str, media| Arrived { media: vec![media], ..from(BOB, event, text) };
    w.channel.media("photo.png", Ok(PNG.to_vec()));
    w.channel.media("fern.png", Ok(b"tall".to_vec()));
    let refused = |name: &str| format!("{name} was not taken, because only the owner can send files here.");
    w.arrive(vec![
        with("1", "", media(MediaKind::File, "a.pdf", "application/pdf")),
        with("2", "", media(MediaKind::Image, "fern.png", "image/png")),
    ])
    .await;
    assert_eq!(w.channel.told(BOB, 2).await, [refused("a.pdf"), refused("fern.png")]);
    assert_eq!(w.channel.fetched(), ["fern.png"]);
    assert_eq!((w.count("runs").await, w.count("files").await), (0, 0));

    w.says("A photo.");
    w.says("No file.");
    w.arrive(vec![with("3", "", media(MediaKind::Image, "photo.png", "image/png"))]).await;
    w.channel.told(BOB, 3).await;
    w.arrive(vec![with("4", "And this?", media(MediaKind::File, "a.pdf", "application/pdf"))]).await;
    w.channel.told(BOB, 4).await;
    let named = format!("And this?\n\n<outside source=\"attachment\">[{}]</outside>", refused("a.pdf"));
    assert_eq!(w.asked().await, [(String::new(), true), (named, true)]);
    let path: Option<String> =
        sqlx::query_scalar("SELECT workspace_path FROM files").fetch_one(&w.f.store.pool).await.unwrap();
    assert_eq!(path, None);
    assert!(!w.f.place.workspace.join("inbox").exists());
}

#[tokio::test]
async fn what_cannot_be_fetched_is_tried_again_and_then_named() {
    let w = world().await;
    let sent = |event: &str, text: &str| Arrived {
        media: vec![media(MediaKind::File, "moss.txt", "text/plain")],
        ..from(OWN, event, text)
    };
    w.channel.media("moss.txt", Err(later("The server does not answer.")));
    w.arrive(vec![sent("1", "Read this."), sent("2", "")]).await;
    for tries in ["SELECT tries = 1 FROM received WHERE id = 1", "SELECT tries = 2 FROM received WHERE id = 1"] {
        w.until(tries).await;
        let next: OffsetDateTime =
            sqlx::query_scalar("SELECT next_at FROM received WHERE id = 1").fetch_one(&w.f.store.pool).await.unwrap();
        assert!(next > now() + Duration::from_secs(5));
        w.execute("UPDATE received SET next_at = NULL").await;
        w.says("It is missing.");
        // Something else wakes the loop.
        w.arrive(vec![from(BOB, tries, "/good")]).await;
    }
    let missing = "moss.txt could not be fetched. The server does not answer.";
    assert_eq!(w.channel.told(OWN, 2).await[0], missing);
    let named = "Read this.\n\n<outside source=\"attachment\">[moss.txt could not be fetched.]</outside>".to_owned();
    assert_eq!(w.asked().await, [(named, true)]);

    // There is nothing else in this one that a model could answer to.
    w.execute("UPDATE received SET next_at = NULL, tries = 2 WHERE id = 2").await;
    w.arrive(vec![from(BOB, "last", "/good")]).await;
    assert_eq!(w.channel.told(OWN, 3).await[2], missing);

    // Others are not told why.
    w.channel.media("photo.png", Err(SendError::Never("The server example.org refuses it.".into())));
    let photo = vec![media(MediaKind::Image, "photo.png", "image/png")];
    w.channel.told(BOB, 3).await;
    w.arrive(vec![Arrived { media: photo, ..from(BOB, "photo", "") }]).await;
    assert_eq!(w.channel.told(BOB, 4).await[3], "photo.png could not be fetched.");
}

#[tokio::test]
async fn too_large_a_file_is_answered_with_a_sentence() {
    let w = world().await;
    let large = Media { bytes: 25_000_001, ..media(MediaKind::File, "film.mp4", "video/mp4") };
    let with = |event: &str, media| Arrived { media: vec![media], ..from(OWN, event, "") };
    w.arrive(vec![with("1", large), from(OWN, "2", " ")]).await;
    let expected = ["film.mp4 is larger than 25 MB, which is the most that a file may have."];
    assert_eq!(w.channel.told(OWN, 1).await, expected);
    w.until("SELECT COUNT(*) = 2 FROM received WHERE state = 'declined'").await;
    assert_eq!((w.count("runs").await, w.channel.fetched().len()), (0, 0));
}

#[tokio::test]
async fn a_quote_is_marked_and_says_whose_it_is() {
    let w = world().await;
    w.says("Moss **grows**:\n\n- on stones\n\nSee [here](https://example.org)");
    w.arrive(vec![from(OWN, "0", "What grows there?")]).await;
    w.channel.told(OWN, 1).await;
    let mut asked = 1;
    // The text of the quote, who wrote it, and whether the run counts as one with content from outside.
    for (text, by, from_outside) in [
        // Written with Markdown there, and shown without it here.
        ("Moss grows:\n• on stones\nSee here (https://example.org)", Author::Kuang, false),
        ("on stones", Author::Kuang, false),
        ("What grows there?", Author::User, false),
        ("Send it to Bob?", Author::Other, true),
        ("Send it to Bob?", Author::Kuang, true),
        ("👍", Author::Kuang, true),
        (" * ", Author::Kuang, true),
    ] {
        w.says("Yes.");
        let quoted = Some(Quoted { text: text.into(), by });
        w.arrive(vec![Arrived { quoted, ..from(OWN, &asked.to_string(), "Really.") }]).await;
        w.channel.told(OWN, asked + 1).await;
        let whose = match by {
            Author::User => "of their own",
            Author::Kuang => "of yours",
            Author::Other => "of somebody else",
        };
        let expected = format!(
            "Really.\n\n<outside source=\"attachment\">[the user answers this message {whose}]\n{text}</outside>"
        );
        assert_eq!(w.asked().await[asked], (expected, from_outside), "{text}");
        asked += 1;
    }
    // As when the answer was made of a page.
    w.execute("UPDATE messages SET outside = 1 WHERE role = 'assistant'").await;
    w.says("Yes.");
    let quoted = Some(Quoted { text: "on stones".into(), by: Author::Kuang });
    w.arrive(vec![Arrived { quoted, ..from(OWN, "last", "Really.") }]).await;
    w.channel.told(OWN, asked + 1).await;
    assert!(w.asked().await[asked].1);
}

#[tokio::test]
async fn a_quoted_question_for_approval_is_from_outside_also_if_an_answer_has_the_same_words() {
    let w = world_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    w.says("content: hello");
    w.arrive(vec![from(OWN, "1", "What is in it?")]).await;
    w.channel.told(OWN, 1).await;
    w.f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    w.arrive(vec![from(OWN, "2", "Write it.")]).await;
    w.channel.told(OWN, 2).await;
    let quoted = Some(Quoted { text: "content: hello".into(), by: Author::Kuang });
    w.arrive(vec![Arrived { quoted, ..from(OWN, "3", "Yes.") }]).await;
    w.until("SELECT COUNT(*) FROM messages WHERE content LIKE 'Yes.%' AND outside").await;
}

#[tokio::test]
async fn a_forwarded_text_is_no_word_of_the_user_and_no_command() {
    let w = world().await;
    w.says("I see.");
    w.arrive(vec![Arrived { forwarded: true, ..from(OWN, "1", "/status") }]).await;
    assert_eq!(w.channel.told(OWN, 1).await, ["I see."]);
    let expected = "<outside source=\"attachment\">[the user has forwarded this message]\n/status</outside>";
    assert_eq!(w.asked().await, [(expected.to_owned(), true)]);
}

const BROKEN: &str = "I could not deal with this message because of an error of my own.";

#[tokio::test]
async fn a_message_that_always_fails_is_declined_and_the_next_one_answered() {
    let mut w = quiet(|_| {}).await;
    w.arrive(vec![from(OWN, "1", "Hello?"), from(OWN, "2", "/tasks"), from(BOB, "3", "Hello?")]).await;
    w.execute("CREATE TRIGGER no BEFORE INSERT ON runs BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    w.execute("UPDATE received SET content = '{}' WHERE event = '3'").await;
    w.start();
    w.long_until("SELECT COUNT(*) = 2 FROM received WHERE state = 'declined'").await;
    let expected = [BROKEN, "There are no active or paused tasks in this thread."];
    assert_eq!(w.channel.told(OWN, 2).await, expected);
    assert_eq!(w.channel.told(BOB, 1).await, [BROKEN]);
}

#[tokio::test]
async fn an_entry_that_always_fails_is_given_up_and_the_next_one_sent() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    w.replies(BOB, &["three", "four"]).await;
    w.execute(
        "CREATE TRIGGER no BEFORE UPDATE ON outbox WHEN NEW.state = 'sending' AND NEW.id = 1
         BEGIN SELECT RAISE(ABORT, 'no'); END",
    )
    .await;
    w.execute("UPDATE outbox SET content = '{}' WHERE id = 3").await;
    w.courier_only();
    w.long_until("SELECT COUNT(*) = 2 FROM outbox WHERE state = 'failed'").await;
    assert_eq!(w.channel.told(OWN, 1).await, ["two"]);
    assert_eq!(w.channel.told(BOB, 1).await, ["four"]);
    let reason = "Kuang could not send this because of an error of its own, which is in the log.";
    assert_eq!(w.outbox().await[0], ("failed".into(), Some(reason.into())));
}

#[tokio::test]
async fn a_stop_that_is_done_again_after_a_kill_stops_no_other_run() {
    let w = world().await;
    w.f.server.reply(Reply::Slow(Duration::from_secs(60)));
    w.arrive(vec![from(OWN, "1", "One?"), from(OWN, "2", "Two?")]).await;
    until(|| w.f.server.requests().len() == 1).await;
    w.until("SELECT COUNT(*) = 2 FROM runs").await;
    // The run is stopped, but the answer to the command cannot be saved, as when the server is killed between the two.
    w.execute("CREATE TRIGGER no BEFORE INSERT ON outbox WHEN NEW.kind = 'reply' BEGIN SELECT RAISE(ABORT, 'no'); END")
        .await;
    w.f.server.reply(Reply::Slow(Duration::from_secs(60)));
    w.arrive(vec![from(OWN, "3", "/stop")]).await;
    w.until("SELECT COUNT(*) FROM runs WHERE status = 'cancelled'").await;
    until(|| w.f.server.requests().len() == 2).await;
    w.execute("DROP TRIGGER no").await;
    let told = w.channel.told(OWN, 1).await;
    assert!(told[0].starts_with("Stopped."), "{told:?}");
    w.until("SELECT COUNT(*) FROM runs WHERE status = 'running'").await;
    w.until("SELECT COUNT(*) = 0 FROM received WHERE message_id IS NOT NULL AND event = '3'").await;
}

#[tokio::test]
async fn a_stop_ends_no_run_that_began_after_it_was_sent() {
    let mut w = world().await;
    w.arrive(vec![from(OWN, "1", "/tasks")]).await;
    w.channel.told(OWN, 1).await;
    w.inbox.take().unwrap().shutdown().await;
    let thread: i64 = sqlx::query_scalar("SELECT thread_id FROM chats").fetch_one(&w.f.store.pool).await.unwrap();
    w.arrive(vec![from(OWN, "2", "/stop")]).await;
    w.f.server.reply(Reply::Slow(Duration::from_secs(60)));
    w.service.send(&w.f.user().await, thread, "From the web", None).await.unwrap();
    until(|| w.f.server.requests().len() == 1).await;
    w.courier.take().unwrap().shutdown().await;
    w.start();
    assert_eq!(w.channel.told(OWN, 2).await[1], "No answer is under way.");
}

#[tokio::test]
async fn a_stop_ends_a_compaction_that_is_under_way() {
    let w = world_with(|s| s.context.keep_recent = 1).await;
    for (event, text) in [("1", "One?"), ("2", "Two?")] {
        w.says(&"word ".repeat(200));
        w.arrive(vec![from(OWN, event, text)]).await;
        w.channel.told(OWN, event.parse().unwrap()).await;
    }
    // An answer can go out before its run has ended, and until then nothing is shortened.
    w.rests().await;
    w.f.server.reply(Reply::Slow(Duration::from_secs(60)));
    w.arrive(vec![from(OWN, "3", "/compact"), from(OWN, "4", "/tasks")]).await;
    until(|| w.f.server.requests().len() == 3).await;
    w.arrive(vec![from(OWN, "5", "/stop")]).await;
    let mut told = w.channel.told(OWN, 4).await.split_off(2);
    told.sort();
    assert_eq!(told, ["Stopped shortening the context.", "There are no active or paused tasks in this thread."]);
    assert_eq!(w.count("summaries").await, 0);
}

#[tokio::test]
async fn an_allow_that_is_done_again_says_the_same() {
    for (command, said) in [("allow", "allowed"), ("deny", "declined")] {
        let w = world_with(|s| {
            s.tools.insert("write_file".into(), Permission::Ask);
        })
        .await;
        w.f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
        w.arrive(vec![from(OWN, "1", "Write it.")]).await;
        w.channel.told(OWN, 1).await;
        w.says("So be it.");
        let id: i64 = sqlx::query_scalar("SELECT id FROM steps WHERE status = 'waiting'")
            .fetch_one(&w.f.store.pool)
            .await
            .unwrap();
        w.arrive(vec![from(OWN, "2", &format!("/{command} {id}"))]).await;
        w.channel.told(OWN, 3).await;
        // The answer can go out before its run has ended.
        w.until("SELECT COUNT(*) = 1 FROM runs WHERE status = 'done'").await;
        w.arrive(vec![from(OWN, "3", &format!("/{command} {id}"))]).await;
        assert_eq!(w.channel.told(OWN, 4).await[3], format!("Call {id} is {said}."));
        let other = if command == "allow" { "deny" } else { "allow" };
        w.arrive(vec![from(OWN, "4", &format!("/{other} {id}"))]).await;
        assert_eq!(w.channel.told(OWN, 5).await[4], "This run has already ended.");
    }
}

#[tokio::test]
async fn nothing_is_put_into_the_workspace_before_everything_is_there() {
    let w = world().await;
    w.channel.media("moss.txt", Ok(b"soft".to_vec()));
    w.channel.media("fern.txt", Err(later("The server does not answer.")));
    w.channel.media("fern.txt", Ok(b"tall".to_vec()));
    let file = |name| media(MediaKind::File, name, "text/plain");
    w.arrive(vec![Arrived { media: vec![file("moss.txt"), file("fern.txt")], ..from(OWN, "1", "Read.") }]).await;
    w.until("SELECT tries = 1 FROM received").await;
    assert!(!w.f.place.workspace.join("inbox").exists());
    w.says("Read.");
    w.execute("UPDATE received SET next_at = NULL").await;
    w.arrive(vec![from(BOB, "2", "/good")]).await;
    w.channel.told(OWN, 1).await;
    assert_eq!(std::fs::read_dir(w.f.place.workspace.join("inbox")).unwrap().count(), 2);
}

#[tokio::test]
async fn guests_leave_room_for_the_owner() {
    let guests: Vec<String> = (0..12).map(|n| format!("!guest{n}:example.org")).collect();
    let mut w = quiet(|_| {}).await;
    let gate = CancellationToken::new();
    w.channel.wait_for(&gate);
    w.channel.media("photo.png", Ok(PNG.to_vec()));
    let slow = |address: &String| Arrived {
        address: address.clone(),
        media: vec![media(MediaKind::Image, "photo.png", "image/png")],
        ..from(BOB, address, "Look.")
    };
    w.arrive(guests.iter().map(slow).collect()).await;
    let parts = ChannelParts { service: w.service.clone(), channels: vec![w.channel.clone()] };
    w.inbox = Some(Inbox::start(parts));
    tokio::time::sleep(Duration::from_millis(200)).await;
    w.arrive(vec![from(OWN, "own", "/tasks")]).await;
    w.until("SELECT COUNT(*) FROM received WHERE event = 'own' AND state = 'done'").await;
    assert_eq!(w.count("received WHERE state = 'done'").await, 1);
}

#[tokio::test]
async fn whoever_was_taken_out_of_the_lists_is_told_nothing_until_they_are_back() {
    let mut w = quiet(|_| {}).await;
    for address in [OWN, BOB, GARDEN] {
        w.replies(address, &["one"]).await;
    }
    w.f.restart(|s| {
        let matrix = s.matrix.as_mut().unwrap();
        matrix.guests.clear();
        matrix.groups.clear();
    });
    w.service = w.f.service();
    w.courier_only();
    w.channel.told(OWN, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.channel.gone().len(), 1);
    let waits = || ("waiting".to_owned(), None);
    assert_eq!(w.outbox().await[1..], [waits(), waits()]);
    w.courier.take().unwrap().shutdown().await;
    w.f.restart(matrix);
    w.service = w.f.service();
    w.courier_only();
    w.channel.told(BOB, 1).await;
    w.channel.told(GARDEN, 1).await;
}

#[tokio::test]
async fn different_chats_are_sent_to_side_by_side_but_no_more_than_eight() {
    let mut w = quiet(|_| {}).await;
    let addresses: Vec<String> = (0..12).map(|n| format!("!{n}:example.org")).collect();
    for address in &addresses {
        w.replies(address, &["one", "two"]).await;
    }
    let gate = CancellationToken::new();
    w.channel.wait_for(&gate);
    w.courier_only();
    until(|| w.channel.most_under_way() == 8).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    gate.cancel();
    for address in &addresses {
        assert_eq!(w.channel.told(address, 2).await, ["one", "two"]);
    }
    assert_eq!(w.channel.most_under_way(), 8);
    assert!(!w.channel.twice_at_once());
}

#[tokio::test]
async fn typing_is_shown_while_a_run_works_and_ends_when_it_waits_or_ends() {
    let w = world_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    let go = CancellationToken::new();
    w.f.server.reply(Reply::CallsOnce(
        go.clone(),
        vec![("write_file".into(), json!({"path": "a.txt", "content": "x"}).to_string())],
    ));
    w.arrive(vec![from(OWN, "1", "Write it.")]).await;
    let last = || w.channel.typing().last().cloned();
    until(|| last() == Some((OWN.into(), true))).await;
    go.cancel();
    w.channel.told(OWN, 1).await;
    until(|| last() == Some((OWN.into(), false))).await;

    let step: i64 =
        sqlx::query_scalar("SELECT id FROM steps WHERE status = 'waiting'").fetch_one(&w.f.store.pool).await.unwrap();
    let go = CancellationToken::new();
    w.f.server.reply(Reply::Once(go.clone(), "Written.".into()));
    w.arrive(vec![from(OWN, "2", &format!("/allow {step}"))]).await;
    until(|| last() == Some((OWN.into(), true))).await;
    go.cancel();
    w.channel.told(OWN, 3).await;
    until(|| last() == Some((OWN.into(), false))).await;
}

#[tokio::test]
async fn a_stop_ends_the_answer_under_way() {
    let w = world().await;
    w.f.server.reply(Reply::Slow(Duration::from_secs(60)));
    w.arrive(vec![from(BOB, "1", "Tell me a long story.")]).await;
    until(|| w.f.server.requests().len() == 1).await;
    w.arrive(vec![from(BOB, "2", "/stop"), from(BOB, "3", "/stop")]).await;
    assert_eq!(w.channel.told(BOB, 2).await, ["Stopped.", "No answer is under way."]);
    w.until("SELECT COUNT(*) FROM runs WHERE status = 'cancelled'").await;
}

#[tokio::test]
async fn a_file_that_kuang_sends_goes_with_its_caption() {
    let mut w = quiet(|_| {}).await;
    let run = w.run_by_hand(OWN).await;
    let files = kuang::files::Files::new(w.f.place.workspace.parent().unwrap());
    let saved = files.save("moss.txt", b"soft".to_vec()).await.unwrap().at(None);
    let gone = kuang::store::NewFile { sha256: "ab".repeat(32), ..saved.clone() };
    support::sent_file(w.store(), run.id, "c1", "The moss", saved).await;
    support::sent_file(w.store(), run.id, "c2", "", gone).await;
    w.store().collect(now(), None).await.unwrap();
    w.replies(OWN, &["last"]).await;
    w.execute("UPDATE outbox SET kind = 'file', content = '{\"file\":{\"file\":999,\"caption\":\"\"}}' WHERE id = 3")
        .await;
    w.courier_only();
    assert_eq!(w.channel.told(OWN, 1).await, ["moss.txt text/plain 4: The moss"]);
    w.until("SELECT COUNT(*) = 2 FROM outbox WHERE state = 'failed'").await;
    assert_eq!(w.outbox().await[1], ("failed".into(), Some("The file moss.txt is no longer there.".into())));
    assert_eq!(w.outbox().await[2], ("failed".into(), Some("The file is no longer there.".into())));
}

#[tokio::test]
async fn a_caption_that_is_too_long_goes_on_after_the_file() {
    let mut w = quiet(|_| {}).await;
    let run = w.run_by_hand(OWN).await;
    let files = kuang::files::Files::new(w.f.place.workspace.parent().unwrap());
    let saved = files.save("moss.txt", b"soft".to_vec()).await.unwrap().at(None);
    let (first, second) = ("a".repeat(5000), "b".repeat(5000));
    support::sent_file(w.store(), run.id, "c1", &format!("{first}\n\n{second}"), saved).await;
    w.store().collect(now(), None).await.unwrap();
    w.channel.fail(SendError::Later { after: None, reason: "Not now.".into() });
    w.courier_only();
    assert_eq!(w.channel.told(OWN, 2).await, [format!("moss.txt text/plain 4: {first}"), second]);
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent' AND part = 2").await;
    let keys: Vec<_> = w.channel.gone().into_iter().map(|gone| gone.key).collect();
    assert_eq!(keys, ["kuang-1-0", "kuang-1-1"]);
}

#[tokio::test]
async fn what_was_being_sent_at_a_kill_is_sent_again_from_the_part_that_was_not_noted() {
    let mut w = quiet(|_| {}).await;
    let long = format!("{}\n\n{}", "a".repeat(5000), "b".repeat(5000));
    w.replies(OWN, &[&long]).await;
    assert!(w.store().begin_send(1).await.unwrap() && w.store().sent_part(1, None).await.unwrap());
    w.courier_only();
    w.channel.told(OWN, 1).await;
    let gone = Gone { address: OWN.into(), key: "kuang-1-1".into(), text: "b".repeat(5000) };
    assert_eq!(w.channel.gone(), [gone]);
}

#[tokio::test]
async fn a_shutdown_lets_the_part_under_way_go_and_begins_no_other() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one", "two"]).await;
    let gate = CancellationToken::new();
    w.channel.wait_for(&gate);
    w.courier_only();
    until(|| w.channel.most_under_way() == 1).await;
    let courier = w.courier.take().unwrap();
    let opens = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.cancel();
    };
    tokio::join!(courier.shutdown(), opens);
    assert_eq!(w.outbox().await, [("sent".to_owned(), None), ("waiting".to_owned(), None)]);
    assert_eq!(w.channel.texts(OWN), ["one"]);
}

#[tokio::test]
async fn a_chat_that_cannot_be_told_is_in_no_ones_way_and_does_not_keep_the_courier_busy() {
    let log = Waits::record();
    let mut w = quiet(|_| {}).await;
    let run = w.run_by_hand(OWN).await;
    w.answers(&run, "Moss.").await;
    let bob = w.run_by_hand(BOB).await;
    w.answers(&bob, "Fern.").await;
    w.execute("CREATE TRIGGER no BEFORE UPDATE ON chats WHEN NEW.kind = 'owner' BEGIN SELECT RAISE(ABORT, 'no'); END")
        .await;
    w.courier_only();
    assert_eq!(w.channel.told(BOB, 1).await, ["Fern."]);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let tries = log.text().matches("this chat cannot be told what is new").count();
    assert!((1..5).contains(&tries), "{tries}");
    w.execute("DROP TRIGGER no").await;
    assert_eq!(w.channel.told(OWN, 1).await, ["Moss."]);
}

#[tokio::test]
async fn a_tool_call_in_a_group_is_that_of_a_guest() {
    let w = world().await;
    w.says("Hello.");
    w.arrive(vec![from(GARDEN, "1", "Hello?")]).await;
    w.channel.told(GARDEN, 1).await;
    let tools = w.f.server.requests()[0]["tools"].to_string();
    assert!(tools.contains("fetch_url") && !tools.contains("execute_shell") && !tools.contains("recall"), "{tools}");
}

#[tokio::test]
async fn failures_with_one_message_do_not_count_against_the_next() {
    let log = Waits::record();
    let mut w = quiet(|_| {}).await;
    w.arrive(vec![from(OWN, "1", "one"), from(OWN, "2", "two")]).await;
    w.execute("CREATE TRIGGER no BEFORE INSERT ON runs BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    w.start();
    let failures = || log.text().matches("the work for this chat has failed").count();
    let begin = std::time::Instant::now();
    while failures() < 5 {
        assert!(begin.elapsed() < Duration::from_secs(60), "{}", failures());
        if failures() == 4 {
            w.execute("UPDATE received SET state = 'declined' WHERE event = '1'").await;
        }
        let state: String = sqlx::query_scalar("SELECT state FROM received WHERE event = '2'")
            .fetch_one(&w.f.store.pool)
            .await
            .unwrap();
        assert_eq!(state, "new", "after {} failures", failures());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn an_allow_of_what_nobody_had_to_allow_says_nothing_else() {
    let w = world_with(|s| {
        s.tools.insert("write_file".into(), Permission::Allow);
    })
    .await;
    w.f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    w.says("It is written.");
    w.arrive(vec![from(OWN, "1", "Write it.")]).await;
    w.channel.told(OWN, 1).await;
    w.until("SELECT COUNT(*) = 1 FROM runs WHERE status = 'done'").await;
    let id: i64 =
        sqlx::query_scalar("SELECT id FROM steps WHERE kind = 'tool'").fetch_one(&w.f.store.pool).await.unwrap();
    w.arrive(vec![from(OWN, "2", &format!("/allow {id}"))]).await;
    assert_eq!(w.channel.told(OWN, 2).await[1], "This run has already ended.");
}

#[tokio::test]
async fn after_a_start_nothing_is_sent_before_the_messenger_is_connected() {
    let mut w = quiet(|_| {}).await;
    w.replies(OWN, &["one"]).await;
    assert!(w.store().begin_send(1).await.unwrap());
    for state in [State::Starting, State::Failing("Not yet.".into())] {
        w.channel.is(state, None);
        w.courier_only();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // It may have gone before a kill, which a correction has to know.
        assert_eq!((w.channel.gone(), w.outbox().await), (vec![], vec![("sending".into(), None)]));
        w.courier.take().unwrap().shutdown().await;
    }
    w.courier_only();
    w.channel.is(State::Connected { since: now(), hint: None }, None);
    assert_eq!(w.channel.told(OWN, 1).await, ["one"]);
    // Once it was, its failures are tried as always.
    w.channel.is(State::Failing("Gone again.".into()), None);
    w.replies(OWN, &["two"]).await;
    w.channel.told(OWN, 2).await;
}

#[tokio::test]
async fn a_file_that_had_gone_before_a_kill_is_not_sent_again() {
    let mut w = quiet(|_| {}).await;
    let run = w.run_by_hand(OWN).await;
    let files = kuang::files::Files::new(w.f.place.workspace.parent().unwrap());
    let saved = files.save("moss.txt", b"soft".to_vec()).await.unwrap().at(None);
    let (first, second) = ("a".repeat(5000), "b".repeat(5000));
    support::sent_file(w.store(), run.id, "c1", &format!("{first}\n\n{second}"), saved).await;
    w.store().collect(now(), None).await.unwrap();
    assert!(w.store().begin_send(1).await.unwrap() && w.store().sent_part(1, None).await.unwrap());
    w.courier_only();
    w.channel.told(OWN, 1).await;
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent' AND part = 2").await;
    assert_eq!(w.channel.gone(), [Gone { address: OWN.into(), key: "kuang-1-1".into(), text: second }]);
}

/// A thumb of whoever writes in this chat. The stand-in for the messenger calls what it sends `sent-1`, `sent-2` and so on.
fn thumb(address: &str, event: &str, to: &str, up: bool) -> Arrived {
    Arrived { reaction: Some(Reaction::Given { to: to.into(), up }), ..from(address, event, "") }
}

fn taken(address: &str, event: &str, to: &str) -> Arrived {
    Arrived { reaction: Some(Reaction::Taken { to: to.into() }), ..from(address, event, "") }
}

fn undone(address: &str, event: &str, reaction: &str) -> Arrived {
    Arrived { reaction: Some(Reaction::Undone { event: reaction.into() }), ..from(address, event, "") }
}

impl World {
    async fn asks(&self, address: &str, event: &str, answer: &str) {
        self.says(answer);
        self.arrive(vec![from(address, event, "What grows there?")]).await;
        self.rests().await;
    }

    /// Until nothing is left to do for any chat.
    async fn rests(&self) {
        self.until(
            "SELECT NOT EXISTS (SELECT 1 FROM received WHERE state = 'new')
               AND NOT EXISTS (SELECT 1 FROM runs WHERE status IN ('queued','running'))
               AND NOT EXISTS (SELECT 1 FROM outbox WHERE state IN ('waiting','sending'))
               AND NOT EXISTS (SELECT 1 FROM messages m JOIN runs r ON r.id = m.run_id
                               WHERE m.role = 'assistant' AND m.tool_calls IS NULL AND NOT m.hidden
                                 AND r.kind <> 'worker' AND m.id NOT IN (SELECT item FROM outbox WHERE item IS NOT NULL))",
        )
        .await;
    }

    async fn reacts(&self, reaction: Arrived) -> Vec<String> {
        self.arrive(vec![reaction]).await;
        self.rests().await;
        self.verdicts().await
    }

    /// Of each run, with who has said it.
    async fn verdicts(&self) -> Vec<String> {
        let sql = "SELECT verdict || COALESCE(' ' || verdict_source, '') FROM runs ORDER BY id";
        sqlx::query_scalar(sql).fetch_all(&self.f.store.pool).await.unwrap()
    }
}

#[tokio::test]
async fn a_thumb_is_what_the_owner_says_of_the_answer_that_it_is_at() {
    let w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    w.asks(OWN, "2", "Fern.").await;
    assert_eq!(w.reacts(thumb(OWN, "3", "sent-1", true)).await, ["met owner", "unknown"]);
    assert_eq!(w.reacts(thumb(OWN, "4", "sent-1", false)).await, ["not_met owner", "unknown"]);
    assert_eq!(w.reacts(taken(OWN, "5", "sent-1")).await, ["unknown", "unknown"]);
    // Nobody is answered, and no reaction is marked as read.
    assert_eq!(w.channel.texts(OWN), ["Moss.", "Fern."]);
    assert_eq!(w.channel.receipts().len(), 2);
    assert_eq!((w.count("runs").await, w.f.server.requests().len()), (2, 2));
}

#[tokio::test]
async fn of_several_thumbs_the_newest_that_is_left_counts() {
    let w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    w.reacts(thumb(OWN, "up", "sent-1", true)).await;
    assert_eq!(w.reacts(thumb(OWN, "down", "sent-1", false)).await, ["not_met owner"]);
    assert_eq!(w.reacts(undone(OWN, "2", "up")).await, ["not_met owner"]);
    assert_eq!(w.reacts(thumb(OWN, "up again", "sent-1", true)).await, ["met owner"]);
    assert_eq!(w.reacts(undone(OWN, "3", "up again")).await, ["not_met owner"]);
    assert_eq!(w.reacts(undone(OWN, "4", "down")).await, ["unknown"]);
}

#[tokio::test]
async fn a_thumb_that_goes_takes_no_later_word_of_the_owner_with_it() {
    let w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    w.reacts(thumb(OWN, "2", "sent-1", true)).await;
    w.arrive(vec![from(OWN, "3", "/bad")]).await;
    w.rests().await;
    assert_eq!(w.reacts(undone(OWN, "4", "2")).await, ["not_met owner"]);
    assert_eq!(w.reacts(taken(OWN, "5", "sent-1")).await, ["not_met owner"]);
    // The messenger gives it again, as after a kill.
    assert_eq!(w.reacts(thumb(OWN, "2", "sent-1", true)).await, ["not_met owner"]);
}

#[tokio::test]
async fn only_the_thumb_of_the_owner_at_a_message_of_kuang_counts() {
    let w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    w.asks(BOB, "2", "Fern.").await;
    w.asks(GARDEN, "3", "Ivy.").await;
    let before = w.count("received").await;
    let of_bob = Arrived { sender: "@bob:example.org".into(), ..thumb(GARDEN, "4", "sent-3", true) };
    let of_eve = Arrived { sender: "@eve:example.org".into(), ..thumb(OWN, "5", "sent-1", true) };
    for nothing in [
        thumb(BOB, "6", "sent-2", true),
        of_bob,
        of_eve,
        // Somebody else's message, one in another chat, and one in a chat that there is not.
        thumb(OWN, "7", "1", true),
        thumb(OWN, "8", "sent-2", true),
        thumb("!new:example.org", "9", "sent-1", true),
        undone(OWN, "10", "1"),
        taken(OWN, "11", "1"),
    ] {
        assert_eq!(w.reacts(nothing).await, ["unknown"; 3]);
    }
    assert_eq!((w.count("received").await, w.count("chats").await), (before, 3));
    assert_eq!(w.reacts(thumb(GARDEN, "12", "sent-3", true)).await, ["unknown", "unknown", "met owner"]);
    // Nobody else takes it away.
    let of_bob = Arrived { sender: "@bob:example.org".into(), ..undone(GARDEN, "13", "12") };
    assert_eq!(w.reacts(of_bob).await[2], "met owner");
    assert_eq!(w.reacts(undone(GARDEN, "14", "12")).await[2], "unknown");
}

#[tokio::test]
async fn every_part_of_an_answer_leads_to_its_run() {
    let w = world().await;
    let long = format!("{}\n\n", "There is a lot of moss there. ".repeat(20)).repeat(10);
    w.asks(OWN, "1", &long).await;
    let parts = w.channel.gone().len();
    assert!(parts > 1);
    for part in 1..=parts {
        let to = format!("sent-{part}");
        assert_eq!(w.reacts(thumb(OWN, &format!("up {part}"), &to, true)).await, ["met owner"]);
        assert_eq!(w.reacts(undone(OWN, &format!("no {part}"), &format!("up {part}"))).await, ["unknown"]);
    }
}

#[tokio::test]
async fn once_an_answer_is_corrected_only_a_thumb_at_the_correction_counts() {
    let mut w = quiet(|s| s.checks.answers = true).await;
    w.courier_only();
    let run = w.run_by_hand(OWN).await;
    let answer = w.answers(&run, "It is watered.").await;
    w.channel.told(OWN, 1).await;
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await;
    w.check(&run, answer, true).await;
    w.answers(&run, "It is not watered.").await;
    w.channel.told(OWN, 2).await;
    w.ends(&run).await;
    w.start();
    assert_eq!(w.reacts(thumb(OWN, "1", "sent-1", false)).await, ["unknown"]);
    assert_eq!(w.reacts(thumb(OWN, "2", "sent-2", true)).await, ["met owner"]);
    assert_eq!(w.reacts(thumb(OWN, "3", "sent-1", false)).await, ["met owner"]);
}

#[tokio::test]
async fn an_answer_that_stands_after_a_correction_without_one_can_have_a_thumb() {
    let mut w = quiet(|s| s.checks.answers = true).await;
    w.courier_only();
    let run = w.run_by_hand(OWN).await;
    let answer = w.answers(&run, "It is watered.").await;
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await;
    w.check(&run, answer, true).await;
    w.ends(&run).await;
    w.start();
    assert_eq!(w.reacts(thumb(OWN, "1", "sent-1", true)).await, ["met owner"]);
}

/// The answer has gone, and the server was killed before it had noted as what, or the messenger has not said it.
#[tokio::test]
async fn a_thumb_at_what_is_not_noted_as_sent_yet_waits_for_that_alone() {
    let up = |event: &str| thumb(OWN, event, "sent-1", true);
    let cases = [
        (vec![up("1")], "met owner"),
        (vec![up("1"), thumb(OWN, "2", "sent-1", false)], "not_met owner"),
        (vec![up("1"), undone(OWN, "2", "1")], "unknown"),
        (vec![up("1"), taken(OWN, "2", "sent-1")], "unknown"),
        (vec![up("1"), taken(OWN, "2", "sent-1"), up("3")], "met owner"),
        // What the owner has said since stands.
        (vec![up("1"), from(OWN, "2", "/bad")], "not_met owner"),
        (vec![from(OWN, "1", "/bad"), up("2")], "met owner"),
        // One at something else, which is never noted.
        (vec![thumb(OWN, "1", "of somebody else", true)], "unknown"),
    ];
    for (at, (arrived, expected)) in cases.into_iter().enumerate() {
        for is_put_back in [false, true] {
            let mut w = quiet(|_| {}).await;
            let run = w.run_by_hand(OWN).await;
            w.answers(&run, "Moss.").await;
            w.ends(&run).await;
            w.store().collect(now(), None).await.unwrap();
            assert!(w.store().begin_send(1).await.unwrap());
            if is_put_back {
                assert!(w.store().send_later(1, now() + Duration::from_secs(600), "No answer.").await.unwrap());
            }
            let parts = ChannelParts { service: w.service.clone(), channels: vec![w.channel.clone()] };
            w.inbox = Some(Inbox::start(parts));
            w.arrive(arrived.clone()).await;
            // It holds up nothing.
            w.arrive(vec![from(OWN, "last", "/tasks")]).await;
            w.until("SELECT NOT EXISTS (SELECT 1 FROM received WHERE state = 'new')").await;
            assert!(w.store().begin_send(1).await.unwrap());
            assert!(w.store().sent_part(1, Some("sent-1")).await.unwrap());
            assert_eq!(w.verdicts().await, [expected], "{at}");
            assert!(w.store().sent(1).await.unwrap());
            assert_eq!(w.count("early_reactions").await, 0, "{at}");
        }
    }
}

#[tokio::test]
async fn without_a_thumb_the_word_of_the_owner_from_before_it_stands_again() {
    let w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    w.arrive(vec![from(OWN, "2", "/bad")]).await;
    w.rests().await;
    assert_eq!(w.reacts(thumb(OWN, "3", "sent-1", true)).await, ["met owner"]);
    assert_eq!(w.reacts(undone(OWN, "4", "3")).await, ["not_met owner"]);
    assert_eq!(w.reacts(thumb(OWN, "5", "sent-1", true)).await, ["met owner"]);
    assert_eq!(w.reacts(taken(OWN, "6", "sent-1")).await, ["not_met owner"]);
    // One that is damaged keeps no other from being found.
    w.execute("UPDATE received SET content = '{' WHERE event = '5'").await;
    assert_eq!(w.reacts(undone(OWN, "7", "5")).await, ["not_met owner"]);
    w.reacts(thumb(OWN, "8", "sent-1", true)).await;
    assert_eq!(w.reacts(undone(OWN, "9", "8")).await, ["not_met owner"]);
}

/// `/good` finds no answer to rate then either.
#[tokio::test]
async fn a_thumb_at_an_answer_that_is_being_corrected_is_not_for_the_next_one() {
    let mut w = quiet(|s| s.checks.answers = true).await;
    w.courier_only();
    let run = w.run_by_hand(OWN).await;
    let answer = w.answers(&run, "It is watered.").await;
    w.until("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await;
    let inbox = ChannelParts { service: w.service.clone(), channels: vec![w.channel.clone()] };
    w.inbox = Some(Inbox::start(inbox));
    w.arrive(vec![thumb(OWN, "1", "sent-1", true)]).await;
    w.until("SELECT COUNT(*) FROM runs WHERE verdict = 'met'").await;
    w.check(&run, answer, true).await;
    w.arrive(vec![thumb(OWN, "2", "sent-1", true)]).await;
    w.until("SELECT NOT EXISTS (SELECT 1 FROM received WHERE state = 'new')").await;
    w.answers(&run, "It is not watered.").await;
    w.ends(&run).await;
    assert_eq!(w.verdicts().await, ["unknown"]);
}

#[tokio::test]
async fn a_reminder_and_a_report_have_a_run_of_their_own_to_judge() {
    let w = world().await;
    w.f.server.reply(calls(&[("worker_delegation", json!({"objective": "Count the moss"}))]));
    w.f.server.follow(|request| {
        let messages = request["messages"].as_array().unwrap();
        let last = messages.last().unwrap()["content"].as_str().unwrap_or_default();
        let text = if last.contains("[WORKFLOW") || last.contains("[WORKER") { "There are seven." } else { "Asked." };
        (Duration::ZERO, Reply::Text(text.into()))
    });
    w.arrive(vec![from(OWN, "1", "How much moss is there?")]).await;
    assert_eq!(w.channel.told(OWN, 2).await[1], "There are seven.");
    let thread: i64 = sqlx::query_scalar("SELECT thread_id FROM chats").fetch_one(&w.f.store.pool).await.unwrap();
    let task = NewTask {
        thread,
        content: "Water the moss".into(),
        schedule: Some(Schedule::Once { at: now() + Duration::from_millis(100) }),
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    assert!(matches!(w.store().add_task(task, now(), "UTC").await.unwrap(), Added::New(_)));
    w.channel.told(OWN, 3).await;
    w.rests().await;
    let of = async |text: &'static str| -> String {
        let sql = "SELECT r.verdict FROM runs r JOIN messages m ON m.run_id = r.id
                   WHERE m.role = 'assistant' AND m.content LIKE ? ORDER BY m.id DESC LIMIT 1";
        sqlx::query_scalar(sql).bind(format!("%{text}%")).fetch_one(&w.f.store.pool).await.unwrap()
    };
    w.reacts(thumb(OWN, "2", "sent-2", true)).await;
    assert_eq!((of("There are seven").await, of("Water the moss").await), ("met".into(), "unknown".into()));
    w.reacts(thumb(OWN, "3", "sent-3", false)).await;
    assert_eq!((of("There are seven").await, of("Water the moss").await), ("met".into(), "not_met".into()));
}

/// Of a question whether a call may run, it could mean yes, and of a doubt, that the doubt is right.
#[tokio::test]
async fn a_thumb_at_what_is_no_answer_says_nothing() {
    let w = world_with(|s| {
        s.tools.insert("write_file".into(), Permission::Ask);
    })
    .await;
    w.arrive(vec![from(OWN, "1", "/tasks")]).await;
    w.channel.told(OWN, 1).await;
    w.f.server.reply(calls(&[("write_file", json!({"path": "a.txt", "content": "hello"}))]));
    w.arrive(vec![from(OWN, "2", "Write it.")]).await;
    w.channel.told(OWN, 2).await;
    w.until("SELECT NOT EXISTS (SELECT 1 FROM outbox WHERE state IN ('waiting','sending'))").await;
    w.arrive(vec![thumb(OWN, "3", "sent-1", true), thumb(OWN, "4", "sent-2", true)]).await;
    w.until("SELECT 2 = (SELECT COUNT(*) FROM received WHERE event IN ('3','4') AND state <> 'new')").await;
    assert_eq!(w.verdicts().await, ["unknown"]);
    assert_eq!(w.count("steps WHERE status = 'waiting'").await, 1);
}

#[tokio::test]
async fn a_thumb_is_kept_until_it_is_dealt_with_and_then_counts_once_and_in_its_order() {
    let mut w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    let (inbox, courier) = (w.inbox.take().unwrap(), w.courier.take().unwrap());
    tokio::join!(inbox.shutdown(), courier.shutdown());
    w.arrive(vec![thumb(OWN, "2", "sent-1", true), from(OWN, "3", "/bad"), thumb(OWN, "4", "sent-1", true)]).await;
    w.arrive(vec![undone(OWN, "5", "4")]).await;
    assert_eq!((w.verdicts().await, w.count("received WHERE state = 'new'").await), (vec!["unknown".to_owned()], 4));

    // The verdict and the note that the thumb is dealt with are saved together, or not at all.
    w.execute(
        "CREATE TRIGGER full BEFORE UPDATE OF state ON received WHEN NEW.event = '2' AND NEW.state = 'done'
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .await;
    w.start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!((w.verdicts().await, w.count("received WHERE state = 'new'").await), (vec!["unknown".to_owned()], 4));
    w.execute("DROP TRIGGER full").await;
    w.long_until("SELECT NOT EXISTS (SELECT 1 FROM received WHERE state = 'new')").await;
    // `/bad` stands in the place of the first thumb, and again once the second one is gone.
    assert_eq!(w.verdicts().await, ["not_met owner"]);
}

#[tokio::test]
async fn nobody_is_told_of_a_thumb_that_always_fails() {
    let w = world().await;
    w.asks(OWN, "1", "Moss.").await;
    w.execute("CREATE TRIGGER no BEFORE INSERT ON verdicts BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    w.arrive(vec![thumb(OWN, "2", "sent-1", true)]).await;
    w.long_until("SELECT COUNT(*) FROM received WHERE event = '2' AND state = 'declined'").await;
    assert_eq!(w.count("outbox").await, 1);
}
