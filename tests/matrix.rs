//! Matrix, with a stand-in for the homeserver. What needs real keys is in `matrix_live.rs`.

#![cfg(feature = "matrix")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kuang::app::log_filter;
use kuang::channels::matrix::{Matrix, MatrixParts};
use kuang::channels::{Arrived, Author, Channel, ChannelName, ChatKind, Part, Quoted, SendError, State};
use kuang::config::Settings;
use kuang::service::Service;
use kuang::store::Chat;
use matrix_sdk::SqliteCryptoStore;
use matrix_sdk::ruma::UserId;
use matrix_sdk_crypto::OlmMachineBuilder;
use matrix_sdk_crypto::olm::ExportedRoomKey;
use matrix_sdk_crypto::vodozemac::megolm::{GroupSession, InboundGroupSession, SessionConfig};
use serde_json::json;
use support::engine::{Fixture, engine_with};
use support::homeserver::{Confirm, Homeserver, KUANG, PASSWORD, event, joined, member, said};
use tracing_subscriber::EnvFilter;

const ALICE: &str = "@alice:test";
const ALICE_AT_WORK: &str = "@alice.work:test";
const BOB: &str = "@bob:test";
const EVE: &str = "@eve:test";
const HOME: &str = "!home:test";
const GARDEN: &str = "!garden:test";

struct World {
    server: Homeserver,
    f: Fixture,
    service: Service,
    matrix: Option<Arc<Matrix>>,
}

async fn quiet_with(change: impl FnOnce(&mut Settings)) -> World {
    let server = Homeserver::start().await;
    let configured = format!(
        "homeserver = '{}'\nuser_id = '{KUANG}'\npassword = '{PASSWORD}'\nowners = ['{ALICE}', '{ALICE_AT_WORK}']\n\
         guests = ['{BOB}']\ngroups = ['{GARDEN}']",
        server.url()
    );
    let f = engine_with(|settings| {
        settings.matrix = Some(toml::from_str(&configured).unwrap());
        change(settings);
    })
    .await;
    server.room(HOME, &[(KUANG, "join"), (ALICE, "join")]);
    server.room(GARDEN, &[(KUANG, "join"), (ALICE, "join"), (BOB, "join"), (EVE, "join")]);
    World { server, service: f.service(), f, matrix: None }
}

/// Signed in, and synced up to `s0`.
async fn world() -> World {
    let mut world = quiet_with(|_| {}).await;
    world.start().await;
    world
}

fn invite(who: &str, is_direct: bool) -> serde_json::Value {
    let own = json!({"type": "m.room.member", "state_key": KUANG, "sender": who,
                     "content": {"membership": "invite", "is_direct": is_direct}});
    json!({"invite_state": {"events": [own]}})
}

fn chat(address: &str, kind: ChatKind) -> Chat {
    Chat { id: 1, channel: ChannelName::Matrix, address: address.into(), kind, thread: 1 }
}

fn never(result: Result<impl std::fmt::Debug, SendError>) -> String {
    match result {
        Err(SendError::Never(reason)) => reason,
        other => panic!("{other:?}"),
    }
}

fn later(result: Result<impl std::fmt::Debug, SendError>) -> (Option<Duration>, String) {
    match result {
        Err(SendError::Later { after, reason }) => (after, reason),
        other => panic!("{other:?}"),
    }
}

impl World {
    fn begin(&mut self) {
        let parts = MatrixParts { service: self.service.clone(), data: self.data() };
        self.matrix = Matrix::start(parts);
        assert!(self.matrix.is_some());
    }

    async fn start(&mut self) {
        self.begin();
        self.state(|state| matches!(state, State::Connected { .. })).await;
    }

    async fn stop(&mut self) {
        self.matrix.take().unwrap().shutdown().await;
    }

    fn matrix(&self) -> &Arc<Matrix> {
        self.matrix.as_ref().unwrap()
    }

    fn data(&self) -> PathBuf {
        self.f.place.workspace.parent().unwrap().to_owned()
    }

    fn folder(&self) -> PathBuf {
        self.data().join("matrix")
    }

    async fn state(&self, reached: impl Fn(&State) -> bool) -> State {
        let start = Instant::now();
        loop {
            let state = self.matrix().state();
            if reached(&state) {
                return state;
            }
            assert!(start.elapsed() < Duration::from_secs(40), "{state:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn failing(&self) -> String {
        match self.state(|state| matches!(state, State::Failing(_))).await {
            State::Failing(sentence) => sentence,
            _ => unreachable!(),
        }
    }

    async fn saved(&self) -> Vec<Arrived> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT content FROM received ORDER BY id").fetch_all(&self.f.store.pool).await.unwrap();
        rows.iter().map(|row| serde_json::from_str(row).unwrap()).collect()
    }

    async fn texts(&self) -> Vec<String> {
        self.saved().await.into_iter().map(|message| message.text).collect()
    }

    /// Once everything up to this position of the server is saved.
    async fn up_to(&self, position: &str) -> Vec<Arrived> {
        let wanted = format!("{KUANG} {position}");
        self.eventually(async || self.position().await.as_deref() == Some(&wanted)).await;
        self.saved().await
    }

    async fn position(&self) -> Option<String> {
        self.f.store.store.position(ChannelName::Matrix).await.unwrap()
    }

    async fn eventually(&self, reached: impl AsyncFn() -> bool) {
        let start = Instant::now();
        while !reached().await {
            assert!(start.elapsed() < Duration::from_secs(40), "it did not happen: {:?}", self.matrix().state());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement).execute(&self.f.store.pool).await.unwrap();
    }

    async fn send(&self, chat: &Chat, key: &str, text: &str) -> Result<(), SendError> {
        self.matrix().send(chat, key, Part::Text(text)).await
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test]
async fn the_first_sign_in_keeps_its_keys_and_answers_nothing_from_before() {
    let mut w = quiet_with(|_| {}).await;
    w.server
        .give("", joined("s1", HOME, &[said("$old", ALICE, "Long ago")], json!({"limited": true, "prev_batch": "p"})));
    w.start().await;
    assert_eq!(w.up_to("s1").await, []);
    assert!(w.server.asked("messages").is_empty());
    let login = &w.server.asked("login")[0].body;
    assert_eq!(login["identifier"], json!({"type": "m.id.user", "user": KUANG}));
    assert_eq!(login["initial_device_display_name"], "Kuang");

    let key = w.folder().join("recovery-key");
    w.eventually(async || key.exists()).await;
    assert!(w.server.has_backup());
    assert_eq!(mode(&w.folder()), 0o700);
    assert_eq!(mode(&w.folder().join("store")), 0o700);
    let mut files = 0;
    for folder in [w.folder(), w.folder().join("store")] {
        for entry in fs::read_dir(folder).unwrap().map(Result::unwrap).filter(|e| e.path().is_file()) {
            assert_eq!(mode(&entry.path()), 0o600, "{:?}", entry.path());
            files += 1;
        }
    }
    assert!(files > 4, "{files}");

    // Although the database of the SDK is beside that of Kuang.
    w.server.give_events("s1", "s2", HOME, &[said("$new", ALICE, "Hello")]);
    assert_eq!(w.up_to("s2").await[0].text, "Hello");
}

#[tokio::test]
async fn a_message_of_the_owner_is_saved_with_the_position_after_it() {
    let w = world().await;
    let mut lines = vec![said("$1", ALICE, "Hello 😀")];
    lines.push(event("$2", ALICE, json!({"msgtype": "m.emote", "body": "waves"})));
    w.server.give_events("s0", "s1", HOME, &lines);
    let made = w.up_to("s1").await;
    let [message, waves] = &made[..] else { panic!("{made:?}") };
    assert_eq!((message.event.as_str(), message.address.as_str()), ("$1", HOME));
    assert_eq!((message.sender.as_str(), message.chat_name.as_str()), (ALICE, ALICE));
    assert_eq!((message.kind, message.text.as_str()), (ChatKind::Owner, "Hello 😀"));
    assert_eq!((&message.quoted, message.forwarded, message.media.len()), (&None, false, 0));
    assert_eq!(message.sent_at.unix_timestamp_nanos(), 1_798_000_000_123 * 1_000_000);
    assert_eq!(waves.text, "waves");
}

#[tokio::test]
async fn what_is_no_message_of_a_person_is_not_answered() {
    let w = world().await;
    let edit = json!({"msgtype": "m.text", "body": "* Hi", "m.new_content": {"msgtype": "m.text", "body": "Hi"},
                      "m.relates_to": {"rel_type": "m.replace", "event_id": "$0"}});
    let mut deleted = event("$5", ALICE, json!({}));
    deleted["unsigned"] = json!({"redacted_because": {"type": "m.room.redaction", "sender": ALICE, "event_id": "$6",
                                                      "origin_server_ts": 1, "content": {}}});
    w.server.give_events(
        "s0",
        "s1",
        HOME,
        &[
            said("$1", KUANG, "What Kuang has said itself"),
            event("$2", ALICE, json!({"msgtype": "m.notice", "body": "From another program"})),
            event("$3", ALICE, json!({"msgtype": "m.server_notice", "body": "Terms", "server_notice_type": "x"})),
            event("$4", ALICE, edit),
            deleted,
            said("$7", ALICE, "   "),
            said("$8", EVE, "Hello from nowhere"),
            said("$9", ALICE, "last"),
        ],
    );
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["last"]);
}

#[tokio::test]
async fn a_restart_goes_on_with_the_saved_session_from_the_own_position() {
    let mut w = world().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    w.stop().await;
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "two")]);
    w.start().await;
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one", "two"]);
    assert_eq!(w.server.asked("login").len(), 1);
    assert_eq!(w.server.synced_from()[..3], [None, Some("s0".into()), Some("s1".into())]);
    // Only a new store needs all of it.
    assert!(
        w.server.asked("sync").iter().all(|asked| asked.query.get("full_state").is_none_or(|full| full == "false"))
    );
}

/// The SDK has the position after the message by then, and leaves out what it has seen before.
#[tokio::test]
async fn a_kill_between_the_sync_and_saving_loses_nothing() {
    let mut w = world().await;
    w.sql("CREATE TRIGGER t BEFORE INSERT ON received BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    let sentence = w.failing().await;
    assert!(sentence.starts_with("Messages from Matrix cannot be saved"), "{sentence}");
    assert_eq!(w.position().await, Some(format!("{KUANG} s0")));
    w.stop().await;
    w.sql("DROP TRIGGER t").await;

    w.start().await;
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one"]);
}

#[tokio::test]
async fn what_cannot_be_saved_is_kept_until_it_can() {
    let w = world().await;
    w.sql("CREATE TRIGGER t BEFORE INSERT ON received BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.failing().await;
    w.sql("DROP TRIGGER t").await;
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one"]);
    w.state(|state| matches!(state, State::Connected { .. })).await;
}

#[tokio::test]
async fn the_same_sync_twice_gives_a_message_once() {
    let mut w = world().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    w.stop().await;
    w.sql("UPDATE channel_state SET position = replace(position, 's1', 's0')").await;
    w.server.give_events("s0", "s2", HOME, &[said("$1", ALICE, "one"), said("$2", ALICE, "two")]);
    w.start().await;
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one", "two"]);
}

#[tokio::test]
async fn a_gap_is_filled_up_to_the_position_and_no_further() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    let more = json!({"limited": true, "prev_batch": "p3"});
    w.server.page(
        "p3",
        json!({"start": "p3", "end": "p2", "chunk": [said("$4", ALICE, "four"), said("$3", ALICE, "three")]}),
    );
    // This server goes on beyond the position. What is known stops it.
    w.server.page(
        "p2",
        json!({"start": "p2", "end": "p1", "chunk": [said("$2", ALICE, "two"), said("$1", ALICE, "one"),
                                                     said("$0", ALICE, "before")]}),
    );
    w.server.give("s1", joined("s5", HOME, &[said("$5", ALICE, "five")], more));
    w.up_to("s5").await;
    assert_eq!(w.texts().await, ["one", "two", "three", "four", "five"]);
    let asked = w.server.asked("messages");
    assert_eq!(asked.len(), 2);
    assert!(asked.iter().all(|asked| asked.query["to"] == "s1" && asked.query["dir"] == "b"), "{asked:?}");
}

fn to_kuang(id: &str, sender: &str, text: &str) -> serde_json::Value {
    event(id, sender, json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}}))
}

#[tokio::test]
async fn nothing_from_before_the_own_join_is_answered_in_a_group() {
    let w = world().await;
    let mut renamed = member(KUANG, "join");
    renamed["unsigned"] = json!({"prev_content": {"membership": "join"}});
    let events = [
        member(KUANG, "invite"),
        to_kuang("$1", ALICE, "before"),
        member(KUANG, "join"),
        to_kuang("$2", ALICE, "after"),
        renamed.clone(),
    ];
    w.server.give("s0", joined("s1", GARDEN, &events, json!({"limited": true, "prev_batch": "p"})));
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["after"]);
    assert!(w.server.asked("messages").is_empty());

    // The join itself is in the gap.
    w.server.page(
        "q",
        json!({"start": "q", "end": "r", "chunk": [renamed, to_kuang("$4", ALICE, "between"), member(KUANG, "join"),
                                                   to_kuang("$3", ALICE, "earlier")]}),
    );
    let more = json!({"limited": true, "prev_batch": "q"});
    w.server.give("s1", joined("s2", GARDEN, &[to_kuang("$5", ALICE, "newest")], more));
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["after", "between", "newest"]);
    assert_eq!(w.server.asked("messages").len(), 1);
}

#[tokio::test]
async fn what_came_with_the_invitation_is_answered_in_a_direct_room() {
    let w = world().await;
    let events = [said("$3", ALICE, "three"), member(KUANG, "join"), said("$4", ALICE, "four")];
    w.server.give("s0", joined("s1", HOME, &events, json!({"limited": true, "prev_batch": "p"})));
    let locked = json!({"type": "m.room.encrypted", "event_id": "$locked", "sender": ALICE, "origin_server_ts": 1,
                        "content": {"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "x", "session_id": "s"}});
    w.server.page("p", json!({"start": "p", "end": "o", "chunk": [locked, said("$2", ALICE, "two")]}));
    w.server.page(
        "o",
        json!({"start": "o", "end": "n", "chunk": [said("$e", EVE, "from a stranger"), said("$1", ALICE, "one"),
                                                   member(KUANG, "invite"), said("$0", ALICE, "before")]}),
    );
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one", "two", "three", "four"]);
    // It is from before the position that is saved.
    assert!(w.server.asked("messages").iter().all(|asked| !asked.query.contains_key("to")));

    // The join is in the gap, whose last page the server ends at the position.
    w.server.room("!second:test", &[(KUANG, "join"), (BOB, "join")]);
    w.server.page("q", json!({"start": "q", "chunk": [said("$7", BOB, "seven"), member(KUANG, "join")]}));
    w.server.page("s1", json!({"start": "s1", "end": "r", "chunk": [said("$6", BOB, "six"), member(KUANG, "invite")]}));
    let more = json!({"limited": true, "prev_batch": "q"});
    w.server.give("s1", joined("s2", "!second:test", &[said("$8", BOB, "eight")], more));
    w.up_to("s2").await;
    assert_eq!(w.texts().await[4..], ["six", "seven", "eight"]);

    // Without an invitation nobody can say where to begin.
    w.server.room("!third:test", &[(KUANG, "join"), (ALICE, "join")]);
    let events = [said("$9", ALICE, "nine"), member(KUANG, "join"), said("$10", ALICE, "ten")];
    w.server.give("s2", joined("s3", "!third:test", &events, json!({"limited": false})));
    w.up_to("s3").await;
    assert_eq!(w.texts().await[7..], ["ten"]);
}

#[tokio::test]
async fn who_is_in_the_room_is_asked_for_each_message_and_each_send() {
    let w = world().await;
    let home = chat(HOME, ChatKind::Owner);
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "alone")]);
    assert_eq!(w.up_to("s1").await[0].kind, ChatKind::Owner);
    assert_eq!(w.matrix().readers(&home).await, Ok(ChatKind::Owner));

    // No sync has said it yet.
    w.server.room(HOME, &[(KUANG, "join"), (ALICE, "join"), (EVE, "invite")]);
    let reason = never(w.matrix().readers(&home).await);
    assert!(reason.contains("not in app.matrix.groups"), "{reason}");
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "with a third")]);
    assert_eq!(w.up_to("s2").await.len(), 1);

    w.server.room(HOME, &[(KUANG, "join"), (ALICE_AT_WORK, "join"), (ALICE, "leave")]);
    assert_eq!(w.matrix().readers(&home).await, Ok(ChatKind::Owner));
    w.server.room(HOME, &[(KUANG, "join"), (BOB, "join")]);
    assert_eq!(w.matrix().readers(&home).await, Ok(ChatKind::Guest));
    w.server.room(HOME, &[(KUANG, "join"), (ALICE, "leave")]);
    assert_eq!(never(w.matrix().readers(&home).await), "Nobody else is in this room any more.");
    w.server.room(HOME, &[(KUANG, "ban"), (ALICE, "join")]);
    assert_eq!(never(w.matrix().readers(&home).await), "Kuang is no longer in this room.");

    assert_eq!(w.matrix().readers(&chat(GARDEN, ChatKind::Group)).await, Ok(ChatKind::Group));
    assert_eq!(
        never(w.matrix().readers(&chat(HOME, ChatKind::Group)).await),
        "This room is no longer in app.matrix.groups."
    );
}

#[tokio::test]
async fn in_a_listed_room_only_a_mention_counts() {
    let w = world().await;
    let mentioning = |who: &str| json!({"msgtype": "m.text", "body": "Kuang?", "m.mentions": {"user_ids": [who]}});
    w.server.give_events(
        "s0",
        "s1",
        GARDEN,
        &[
            said("$1", ALICE, "Nobody is meant"),
            event("$2", BOB, mentioning(KUANG)),
            event("$3", BOB, mentioning(ALICE)),
            event("$4", EVE, mentioning(KUANG)),
        ],
    );
    let made = w.up_to("s1").await;
    let [message] = &made[..] else { panic!("{made:?}") };
    assert_eq!((message.event.as_str(), message.kind, message.address.as_str()), ("$2", ChatKind::Group, GARDEN));
}

#[tokio::test]
async fn a_quote_has_its_author() {
    let w = world().await;
    let answering = |id: &str, body: &str| {
        json!({"msgtype": "m.text", "body": body, "m.mentions": {"user_ids": [KUANG]},
               "m.relates_to": {"m.in_reply_to": {"event_id": id}}})
    };
    for (id, sender) in [("$of-kuang", KUANG), ("$of-alice", ALICE), ("$at-work", ALICE_AT_WORK), ("$of-eve", EVE)] {
        w.server.event(said(id, sender, "The words"));
    }
    w.server.event(event("$nested", ALICE, answering("$x", "> <@kuang:test> old\n\nThe words")));
    let mut in_thread = answering("$of-eve", "in a thread");
    in_thread["m.relates_to"]["rel_type"] = "m.thread".into();
    in_thread["m.relates_to"]["event_id"] = "$root".into();
    in_thread["m.relates_to"]["is_falling_back"] = true.into();
    let events = [
        event("$1", ALICE, answering("$of-kuang", "> <@kuang:test> The words\n\nWhy?")),
        event("$2", ALICE, answering("$of-alice", "b")),
        event("$3", ALICE, answering("$at-work", "c")),
        event("$4", ALICE, answering("$of-eve", "d")),
        event("$5", ALICE, answering("$nested", "e")),
        event("$6", ALICE, answering("$gone", "f")),
        event("$7", ALICE, in_thread),
    ];
    w.server.give_events("s0", "s1", HOME, &events);
    let made = w.up_to("s1").await;
    let words = |by| Some(Quoted { text: "The words".into(), by });
    let unreadable = Some(Quoted { text: "[A message that could not be read]".into(), by: Author::Other });
    let quoted: Vec<_> = made.iter().map(|message| message.quoted.clone()).collect();
    let user = || words(Author::User);
    assert_eq!(quoted, [words(Author::Kuang), user(), user(), words(Author::Other), user(), unreadable, None]);
    assert_eq!(made[0].text, "Why?");

    // In a group, the owner's other account is somebody else, and the words of others are not for Kuang.
    let of = |event: &str| answering(event, "g");
    let events =
        [event("$8", ALICE, of("$at-work")), event("$9", ALICE, of("$of-alice")), event("$10", BOB, of("$of-kuang"))];
    w.server.give_events("s1", "s2", GARDEN, &events);
    let quoted: Vec<_> = w.up_to("s2").await.split_off(7).into_iter().map(|message| message.quoted).collect();
    assert_eq!(quoted, [None, user(), words(Author::Kuang)]);
}

#[tokio::test]
async fn a_part_goes_as_markdown_and_html_and_only_once_for_its_key() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    w.send(&home, "kuang-7-0", "Some **words** <b>").await.unwrap();
    w.send(&home, "kuang-7-0", "Some **words** <b>").await.unwrap();
    let sent = w.server.sent();
    let [(room, content)] = &sent[..] else { panic!("{sent:?}") };
    assert_eq!(
        (room.as_str(), &content["msgtype"], &content["body"]),
        (HOME, &json!("m.text"), &json!("Some **words** <b>"))
    );
    assert_eq!(content["format"], "org.matrix.custom.html");
    let html = content["formatted_body"].as_str().unwrap();
    assert!(html.contains("<strong>words</strong>") && html.contains("&lt;b&gt;"), "{html}");
    assert_eq!(content["m.mentions"], json!({}));
    assert_eq!(w.server.asked("send/m.room.message/kuang-7-0").len(), 2);

    w.matrix().typing(&home, true).await;
    w.matrix().read(&home, "$1", ALICE).await;
    assert_eq!(w.server.asked(&format!("rooms/{HOME}/typing/{KUANG}"))[0].body["typing"], true);
    assert_eq!(w.server.asked(&format!("rooms/{HOME}/receipt/m.read/$1")).len(), 1);
}

#[tokio::test]
async fn why_something_was_not_sent_says_whether_it_is_worth_another_try() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    w.server.fail("send/", 1, 429, json!({"errcode": "M_LIMIT_EXCEEDED", "error": "x", "retry_after_ms": 90_000}));
    assert_eq!(later(w.send(&home, "k1", "a").await).0, Some(Duration::from_secs(90)));
    w.server.fail("send/", 1, 502, json!("<html>"));
    assert_eq!(later(w.send(&home, "k1", "a").await).0, None);
    w.server.fail("send/", 1, 413, json!({"errcode": "M_TOO_LARGE", "error": "secret words"}));
    assert_eq!(never(w.send(&home, "k1", "a").await), "The homeserver refuses it (M_TOO_LARGE).");
    w.server.fail("/state", 1, 500, json!({"errcode": "M_UNKNOWN", "error": "x"}));
    later(w.matrix().readers(&home).await);
    assert_eq!(
        never(w.send(&chat("!other:test", ChatKind::Owner), "k1", "a").await),
        "Kuang is no longer in this room."
    );
    w.server.stop().await;
    let (_, reason) = later(w.send(&home, "k1", "a").await);
    assert!(reason.starts_with("The homeserver cannot be reached"), "{reason}");
    later(w.matrix().readers(&home).await);
}

/// A proxy that does not reach the homeserver.
#[tokio::test]
async fn what_the_homeserver_has_not_said_itself_is_not_final() {
    let w = world().await;
    let page = || json!("<html>Not Found</html>");
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    for status in [403, 404] {
        w.server.fail("/state", 1, status, page());
        let (_, reason) = later(w.matrix().readers(&home).await);
        assert!(reason.contains(&format!("({status})")), "{reason}");
        w.server.fail("send/", 1, status, page());
        later(w.send(&home, "k1", "a").await);
    }
    w.server.fail("messages", 1, 404, page());
    w.server.page("p", json!({"start": "p", "chunk": [said("$1", ALICE, "one")]}));
    w.server.give("s1", joined("s2", HOME, &[said("$2", ALICE, "two")], json!({"limited": true, "prev_batch": "p"})));
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one", "two"]);

    w.server.fail("join", 1, 404, page());
    w.server.give("s2", json!({"next_batch": "s3", "rooms": {"invite": {"!alice:test": invite(ALICE, false)}}}));
    w.eventually(async || w.server.asked("join").len() == 2).await;
    assert!(w.server.asked("leave").is_empty());
}

#[tokio::test]
async fn the_same_key_for_something_else_is_another_message() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    // As with a new database, whose numbers begin again.
    w.send(&home, "kuang-1-0", "old").await.unwrap();
    w.send(&home, "kuang-1-0", "new").await.unwrap();
    assert_eq!(w.server.sent().len(), 2);
}

#[tokio::test]
async fn a_sign_in_whose_session_cannot_be_kept_is_not_repeated_soon() {
    let mut w = quiet_with(|_| {}).await;
    let blocked = w.folder().join("session.new");
    fs::create_dir_all(&blocked).unwrap();
    w.begin();
    let sentence = w.failing().await;
    assert!(sentence.contains("cannot be used"), "{sentence}");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(w.server.asked("login").len(), 0);
    w.stop().await;

    fs::remove_dir(&blocked).unwrap();
    w.server.at_login(move || fs::create_dir_all(&blocked).unwrap());
    w.begin();
    w.failing().await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(w.server.asked("login").len(), 1);
    assert_eq!(w.server.asked("logout").len(), 1);
    assert!(!w.folder().join("session.json").exists());
}

#[tokio::test]
async fn a_server_that_refuses_what_it_has_just_given_gets_no_sign_in_after_another() {
    let mut w = quiet_with(|_| {}).await;
    let gone = || json!({"errcode": "M_UNKNOWN_TOKEN", "error": "gone", "soft_logout": false});
    w.server.fail("sync", 1000, 401, gone());
    w.begin();
    let sentence = w.failing().await;
    assert!(sentence.contains("only just signed in"), "{sentence}");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(w.server.asked("login").len(), 1);
}

/// The SDK may have noted the position before it failed, and gives nothing for the same sync again then.
#[tokio::test]
async fn a_failure_in_the_sdk_ends_the_session() {
    let w = world().await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(w.folder().join("store/matrix-sdk-state.sqlite3"));
    let state = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let blocking = "CREATE TRIGGER t BEFORE INSERT ON kv_blob BEGIN SELECT RAISE(ABORT, 'no'); END";
    sqlx::query(blocking).execute(&state).await.unwrap();
    let restored = || w.server.asked("room_keys/version").len() + w.server.asked("keys/query").len();
    let before = restored();
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.failing().await;
    sqlx::query("DROP TRIGGER t").execute(&state).await.unwrap();
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one"]);
    w.eventually(async || restored() > before).await;
}

#[tokio::test]
async fn a_request_that_fails_does_not_cost_the_backup() {
    let w = world().await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let before = (w.server.backup().unwrap(), fs::read_to_string(w.folder().join("recovery-key")).unwrap());
    w.server.fail("m.megolm_backup.v1", 1000, 502, json!("<html>"));
    w.server.forget_tokens(false);
    w.eventually(async || w.server.asked("login").len() == 2).await;
    w.eventually(async || matches!(w.matrix().state(), State::Failing(s) if s.contains("keys are not set up"))).await;
    w.server.works();
    w.state(|state| matches!(state, State::Connected { .. })).await;
    assert!(w.server.asked("room_keys").iter().all(|asked| asked.method != "DELETE"));
    let after = (w.server.backup().unwrap(), fs::read_to_string(w.folder().join("recovery-key")).unwrap());
    assert_eq!(before, after);
}

#[tokio::test]
async fn a_backup_that_is_gone_is_made_again() {
    let mut w = world().await;
    let file = w.folder().join("recovery-key");
    w.eventually(async || file.exists()).await;
    let key = fs::read_to_string(&file).unwrap();
    w.server.lose_backup();
    w.server.forget_tokens(false);
    w.eventually(async || w.server.asked("login").len() == 2).await;
    let saved = || w.server.asked("m.megolm_backup.v1").iter().filter(|asked| asked.method == "PUT").count();
    let before = saved();
    w.eventually(async || w.server.has_backup() && saved() > before).await;
    w.state(|state| matches!(state, State::Connected { .. })).await;

    // The next device can read it.
    w.stop().await;
    fs::remove_dir_all(w.folder().join("store")).unwrap();
    w.start().await;
    w.eventually(async || w.server.asked("login").len() == 3).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    w.state(|state| matches!(state, State::Connected { .. })).await;
    assert!(w.server.asked("room_keys").iter().all(|asked| asked.method != "DELETE"));
    assert_eq!(fs::read_to_string(&file).unwrap(), key);
}

/// The type of an encrypted event is what its sender has written, and no homeserver can see it.
#[tokio::test]
async fn an_event_that_the_sdk_cannot_read_costs_no_other_message() {
    let mut w = world().await;
    w.stop().await;
    let mut session = GroupSession::new(SessionConfig::version_1());
    let reading = InboundGroupSession::new(&session.session_key(), SessionConfig::version_1());
    let key: ExportedRoomKey = serde_json::from_value(json!({
        "algorithm": "m.megolm.v1.aes-sha2", "room_id": GARDEN, "session_id": session.session_id(),
        "session_key": reading.export_at_first_known_index().to_base64(),
        "sender_key": "hS0hbiTDPl5Xu7bVYwrkS1nzPSvxlT3TOcbYIfvyT0A", "sender_claimed_keys": {},
        "forwarding_curve25519_key_chain": []
    }))
    .unwrap();
    let saved = fs::read_to_string(w.folder().join("session.json")).unwrap();
    let device = serde_json::from_str::<serde_json::Value>(&saved).unwrap()["device_id"].as_str().unwrap().to_owned();
    let store = SqliteCryptoStore::open(w.folder().join("store"), None).await.unwrap();
    let machine = OlmMachineBuilder::new(<&UserId>::try_from(KUANG).unwrap(), device.as_str().into());
    let machine = machine.with_crypto_store(store).build().await.unwrap();
    machine.store().import_exported_room_keys(vec![key], |_, _| {}).await.unwrap();
    drop(machine);
    let mut encrypted = |id: &str, kind: serde_json::Value, text: &str| {
        let content = json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}});
        let plain = json!({"type": kind, "room_id": GARDEN, "content": content}).to_string();
        json!({"type": "m.room.encrypted", "event_id": id, "sender": BOB, "origin_server_ts": 1,
               "content": {"algorithm": "m.megolm.v1.aes-sha2", "session_id": session.session_id(),
                           "sender_key": "hS0hbiTDPl5Xu7bVYwrkS1nzPSvxlT3TOcbYIfvyT0A", "device_id": "B",
                           "ciphertext": session.encrypt(plain).to_base64()}})
    };
    let garden = [encrypted("$bad", json!(7), "bad"), encrypted("$2", json!("m.room.message"), "after it")];
    let mut answer = joined("s1", GARDEN, &garden, json!({"limited": false}));
    let home = joined("s1", HOME, &[said("$1", ALICE, "at home")], json!({"limited": false}));
    answer["rooms"]["join"][HOME] = home["rooms"]["join"][HOME].clone();
    w.server.give("s0", answer);
    w.server.give_events("s1", "s2", HOME, &[said("$3", ALICE, "later")]);
    let from_s0 = |w: &World| {
        w.server
            .asked("sync")
            .iter()
            .filter(|asked| asked.query.get("since").is_some_and(|since| since == "s0"))
            .count()
    };
    let before = from_s0(&w);
    w.begin();
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["after it", "at home", "later"]);
    assert_eq!(from_s0(&w), before + 1);
}

#[tokio::test]
async fn what_is_there_is_answered_although_the_rest_is_refused() {
    let w = world().await;
    w.server.fail("messages", 2, 403, json!({"errcode": "M_FORBIDDEN", "error": "x"}));
    let more = || json!({"limited": true, "prev_batch": "p"});
    w.server.give("s0", joined("s1", HOME, &[member(KUANG, "join"), said("$1", ALICE, "one")], more()));
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one"]);
    w.server.give("s1", joined("s2", HOME, &[said("$2", ALICE, "two")], more()));
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one", "two"]);
}

#[tokio::test]
async fn a_session_that_cannot_be_deleted_does_not_shorten_the_rest() {
    let (log, _guard) = logging();
    let mut w = quiet_with(|_| {}).await;
    let blocked = w.folder().join("session.json");
    w.server.at_login(move || fs::create_dir_all(blocked.join("x")).unwrap());
    w.begin();
    w.failing().await;
    let log = log.text();
    assert!(log.contains("tried again in 600 s"), "{log}");
}

/// The new keys are there by then, so nothing else shows that something is missing.
#[tokio::test]
async fn a_reset_that_fails_half_way_is_brought_to_its_end() {
    let mut w = world().await;
    let file = w.folder().join("recovery-key");
    w.eventually(async || file.exists()).await;
    let before = w.server.backup().unwrap();
    w.stop().await;
    fs::remove_dir_all(w.folder()).unwrap();
    w.server.confirm(Confirm::Password);
    w.server.fail("room_keys/version/", 1, 502, json!("<html>"));
    w.begin();
    w.eventually(async || file.exists()).await;
    assert!(w.server.backup().is_some_and(|now| now["auth_data"] != before["auth_data"]));
}

#[tokio::test]
async fn a_refused_token_leads_to_a_new_sign_in_that_loses_no_message() {
    let w = world().await;
    let session = fs::read_to_string(w.folder().join("session.json")).unwrap();
    w.server.forget_tokens(false);
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "meanwhile")]);
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["meanwhile"]);
    let logins = w.server.asked("login");
    assert_eq!(logins.len(), 2);
    assert_eq!(logins[1].body.get("device_id"), None);
    assert_ne!(fs::read_to_string(w.folder().join("session.json")).unwrap(), session);
    let first =
        w.server.asked("sync").into_iter().find(|asked| asked.query.get("full_state").is_some_and(|f| f == "true"));
    assert_eq!(first.unwrap().query["since"], "s0");
}

#[tokio::test]
async fn a_device_that_the_server_has_kept_keeps_its_keys() {
    let w = world().await;
    let keys =
        |w: &World| fs::metadata(w.folder().join("store/matrix-sdk-crypto.sqlite3")).map(|m| m.created().unwrap());
    let before = keys(&w).unwrap();
    w.server.forget_tokens(true);
    w.eventually(async || w.server.asked("login").len() == 2).await;
    assert_eq!(w.server.asked("login")[1].body["device_id"], "DEVICE1");
    w.state(|state| matches!(state, State::Connected { .. })).await;
    assert_eq!(keys(&w).unwrap(), before);
}

#[tokio::test]
async fn without_a_password_the_page_says_what_to_do() {
    let mut w = world().await;
    w.stop().await;
    w.f.settings.matrix.as_mut().unwrap().password = None;
    w.f.restart(|_| {});
    w.service = w.f.service();
    // The saved session is enough.
    w.start().await;
    w.server.forget_tokens(false);
    let start = Instant::now();
    loop {
        let sentence = w.failing().await;
        if sentence.contains("set app.matrix.password") {
            assert!(sentence.starts_with("The homeserver no longer takes the session"), "{sentence}");
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(20), "{sentence}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(w.server.asked("login").len(), 1);
    w.stop().await;

    fs::remove_dir_all(w.folder()).unwrap();
    w.begin();
    let sentence = w.failing().await;
    assert!(sentence.starts_with("Kuang has to sign in to Matrix; set app.matrix.password"), "{sentence}");
}

#[tokio::test]
async fn a_wrong_password_and_the_keys_of_another_account_are_said() {
    let mut w = quiet_with(|s| s.matrix.as_mut().unwrap().password = Some(oc_kit::config::Secret::new("wrong"))).await;
    w.begin();
    let sentence = w.failing().await;
    assert!(sentence.contains("(M_FORBIDDEN)") && sentence.contains("app.matrix.password"), "{sentence}");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(w.server.asked("login").len(), 1);
    w.stop().await;

    let other = json!({"user_id": "@other:test", "device_id": "D", "access_token": "t"});
    fs::write(w.folder().join("session.json"), other.to_string()).unwrap();
    w.begin();
    let sentence = w.failing().await;
    assert!(sentence.contains("has the keys of another account"), "{sentence}");
    assert!(w.folder().join("session.json").exists());
}

#[tokio::test]
async fn a_homeserver_that_is_away_is_asked_less_and_less_and_then_goes_on() {
    let w = world().await;
    w.server.stop().await;
    let sentence = w.failing().await;
    assert!(sentence.starts_with("The homeserver cannot be reached"), "{sentence}");
    w.server.go_on().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "meanwhile")]);
    w.up_to("s1").await;
    w.state(|state| matches!(state, State::Connected { .. })).await;

    let before = w.server.asked("sync").len();
    w.server.fail("sync", 1000, 500, json!({"errcode": "M_UNKNOWN", "error": "secret words"}));
    w.server.is_hasty();
    let sentence = w.failing().await;
    assert!(!sentence.contains("secret"), "{sentence}");
    tokio::time::sleep(Duration::from_secs(4)).await;
    // After 1, 2 and 4 s.
    let asked = w.server.asked("sync").len() - before;
    assert!((2..=5).contains(&asked), "{asked}");
}

/// The message waits with the position before it, also when only the question who is there fails.
#[tokio::test]
async fn a_message_waits_until_it_is_known_who_is_in_the_room() {
    let w = world().await;
    w.server.fail("/state", 1, 429, json!({"errcode": "M_LIMIT_EXCEEDED", "error": "x", "retry_after_ms": 1500}));
    let start = Instant::now();
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.failing().await;
    assert_eq!(w.position().await, Some(format!("{KUANG} s0")));
    w.up_to("s1").await;
    assert!(start.elapsed() >= Duration::from_millis(1500));
    assert_eq!(w.texts().await, ["one"]);
}

#[tokio::test]
async fn a_server_that_holds_no_sync_does_not_make_it_spin() {
    let w = world().await;
    w.server.is_hasty();
    let before = w.server.asked("sync").len();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let asked = w.server.asked("sync").len() - before;
    assert!((2..=5).contains(&asked), "{asked}");
}

#[tokio::test]
async fn invitations_are_accepted_from_owners_and_to_direct_rooms_of_guests() {
    let w = world().await;
    // What Bob calls direct has others in it.
    w.server.room("!crowd:test", &[(KUANG, "join"), (BOB, "join"), (EVE, "join")]);
    w.server.room("!bob:test", &[(KUANG, "join"), (BOB, "join")]);
    // The first attempt meets a server with a problem.
    w.server.fail("!alice:test/join", 1, 500, json!({"errcode": "M_UNKNOWN", "error": "x"}));
    w.server.fail("join/!alice:test", 1, 500, json!({"errcode": "M_UNKNOWN", "error": "x"}));
    let rooms = json!({"!alice:test": invite(ALICE, false), "!bob:test": invite(BOB, true),
                       "!crowd:test": invite(BOB, true), "!group:test": invite(BOB, false),
                       "!eve:test": invite(EVE, true)});
    w.server.give("s0", json!({"next_batch": "s1", "rooms": {"invite": rooms}}));
    let done = |what: &str, room: &str| {
        w.server.asked(room).iter().filter(|asked| asked.method == "POST" && asked.path.contains(what)).count()
    };
    w.eventually(async || {
        done("join", "!alice:test") == 2
            && done("join", "!bob:test") == 1
            && done("leave", "!crowd:test") == 1
            && done("leave", "!group:test") == 1
            && done("leave", "!eve:test") == 1
    })
    .await;
    assert_eq!((done("join", "!group:test"), done("join", "!eve:test")), (0, 0));
    assert_eq!((done("leave", "!alice:test"), done("leave", "!bob:test")), (0, 0));
}

/// Also after a restart, because the invitation is no longer there then.
#[tokio::test]
async fn a_room_that_could_not_be_looked_at_is_looked_at_again() {
    let mut w = world().await;
    w.server.room("!crowd:test", &[(KUANG, "join"), (BOB, "join"), (EVE, "join")]);
    w.server.fail("!crowd:test/state", 1000, 500, json!({"errcode": "M_UNKNOWN", "error": "x"}));
    w.server.give("s0", json!({"next_batch": "s1", "rooms": {"invite": {"!crowd:test": invite(BOB, true)}}}));
    w.eventually(async || !w.server.asked("!crowd:test/state").is_empty()).await;
    w.stop().await;
    assert!(w.server.asked("leave").is_empty());
    w.server.works();
    w.start().await;
    w.eventually(async || w.server.asked("!crowd:test/leave").len() == 1).await;
}

#[tokio::test]
async fn keys_that_the_owner_has_to_confirm_are_made_after_that() {
    let mut w = quiet_with(|_| {}).await;
    let address = "https://account.test/?action=org.matrix.cross_signing_reset";
    w.server.confirm(Confirm::At(address.into()));
    w.begin();
    w.eventually(async || w.matrix().confirm_at().is_some()).await;
    assert_eq!(w.matrix().confirm_at().as_deref(), Some(address));
    let sentence = w.failing().await;
    assert!(sentence.contains(address), "{sentence}");
    // Messages do not wait for it.
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    assert!(!w.folder().join("recovery-key").exists());

    w.server.confirm(Confirm::Nothing);
    w.state(|state| matches!(state, State::Connected { .. })).await;
    assert_eq!(w.matrix().confirm_at(), None);
    assert!(w.folder().join("recovery-key").exists());
}

#[tokio::test]
async fn keys_that_need_the_password_are_made_with_it() {
    let mut w = quiet_with(|_| {}).await;
    w.server.confirm(Confirm::Password);
    w.start().await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    assert!(w.server.asked("device_signing").iter().any(|asked| asked.body["auth"]["password"] == PASSWORD));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// Everything in such a test runs on its thread, except what the databases do.
fn logging() -> (Log, tracing::subscriber::DefaultGuard) {
    let log = Log::default();
    let written = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(log_filter(None)))
        .with_writer(move || written.clone())
        .finish();
    (log, tracing::subscriber::set_default(subscriber))
}

#[tokio::test]
async fn the_log_has_no_addresses_texts_or_keys() {
    let (log, _guard) = logging();
    let mut w = world().await;
    let locked = json!({"type": "m.room.encrypted", "event_id": "$2", "sender": ALICE, "origin_server_ts": 1,
                        "content": {"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "x", "session_id": "s"}});
    let events = [said("$1", ALICE, "private words"), locked, said("$3", EVE, "private too")];
    w.server.give_events("s0", "s1", HOME, &events);
    w.up_to("s1").await;
    w.server.room("!crowd:test", &[(KUANG, "join"), (BOB, "join"), (EVE, "join")]);
    let rooms = json!({"!crowd:test": invite(BOB, true), "!eve:test": invite(EVE, true)});
    w.server.give("s1", json!({"next_batch": "s2", "rooms": {"invite": rooms}}));
    w.eventually(async || w.server.asked("leave").len() == 2).await;
    w.server.fail("/state", 1, 404, json!("<html>secret page</html>"));
    w.server.give_events("s2", "s3", HOME, &[said("$4", ALICE, "private words")]);
    w.up_to("s3").await;
    w.server.fail("send/", 1, 403, json!({"errcode": "M_FORBIDDEN", "error": "secret words"}));
    never(w.send(&chat(HOME, ChatKind::Owner), "k", "private answer").await);
    w.server.forget_tokens(false);
    w.eventually(async || w.server.asked("login").len() == 2).await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let key = fs::read_to_string(w.folder().join("recovery-key")).unwrap();
    w.server.stop().await;
    w.failing().await;
    w.stop().await;
    let other = json!({"user_id": "@other:test", "device_id": "D", "access_token": "t"});
    fs::write(w.folder().join("session.json"), other.to_string()).unwrap();
    w.begin();
    w.failing().await;

    let log = log.text();
    // Whoever is in no list is named once.
    let log: String =
        log.lines().filter(|line| !line.contains("is in no list")).map(|line| format!("{line}\n")).collect();
    assert!(log.contains("Kuang has signed in to Matrix"), "{log}");
    assert!(log.contains("could not be decrypted") && log.contains("another account"), "{log}");
    for secret in ["private", "secret", ":test", ALICE, HOME, KUANG, PASSWORD, key.as_str(), "matrix_sdk"] {
        assert!(!log.contains(secret), "{secret}: {log}");
    }
}

#[test]
fn the_sdk_is_only_heard_when_it_is_asked_for() {
    assert_eq!(log_filter(None), "info,matrix_sdk=off");
    assert_eq!(log_filter(Some("warn,kuang=debug")), "warn,kuang=debug,matrix_sdk=off");
    for asked in ["debug", "TRACE", "info,matrix_sdk_crypto=info"] {
        assert_eq!(log_filter(Some(asked)), asked);
    }
}

#[tokio::test]
async fn nothing_starts_without_the_section() {
    let f = engine_with(|_| {}).await;
    let data = f.place.workspace.parent().unwrap().to_owned();
    assert!(Matrix::start(MatrixParts { service: f.service(), data }).is_none());
}
