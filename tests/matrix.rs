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
use kuang::channels::matrix::{KEY_LIMIT, Matrix, MatrixParts};
use kuang::channels::{
    Arrived, Author, Channel, ChannelName, ChatKind, Media, MediaKind, Part, Quoted, Reaction, SendError, State,
};
use kuang::config::Settings;
use kuang::service::Service;
use kuang::store::Chat;
use matrix_sdk::ruma::UserId;
use matrix_sdk::{SqliteCryptoStore, SqliteStateStore};
use matrix_sdk_base::store::{StateStore, StateStoreDataKey, StateStoreDataValue};
use matrix_sdk_crypto::OlmMachineBuilder;
use matrix_sdk_crypto::olm::ExportedRoomKey;
use matrix_sdk_crypto::vodozemac::megolm::{GroupSession, InboundGroupSession, SessionConfig};
use serde_json::json;
use support::engine::{Fixture, engine_with};
use support::homeserver::{Confirm, Download, Homeserver, KUANG, PASSWORD, event, joined, member, said};
use tracing_subscriber::EnvFilter;

const ALICE: &str = "@alice:test";
const ALICE_AT_WORK: &str = "@alice.work:test";
const BOB: &str = "@bob:test";
const EVE: &str = "@eve:test";
const HOME: &str = "!home:test";
const GARDEN: &str = "!garden:test";
const SENDER_KEY: &str = "hS0hbiTDPl5Xu7bVYwrkS1nzPSvxlT3TOcbYIfvyT0A";

struct World {
    server: Homeserver,
    f: Fixture,
    service: Service,
    matrix: Option<Arc<Matrix>>,
    key_limit: Duration,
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
    World { server, service: f.service(), f, matrix: None, key_limit: Duration::ZERO }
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

/// What a room says of itself in an invitation, which no homeserver has checked.
fn invite_after(who: &str, before: &str) -> serde_json::Value {
    let mut invite = invite(who, true);
    let create = json!({"type": "m.room.create", "state_key": "", "sender": who,
                        "content": {"room_version": "11", "predecessor": {"room_id": before, "event_id": "$last"}}});
    invite["invite_state"]["events"].as_array_mut().unwrap().push(create);
    invite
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
        let parts = MatrixParts { service: self.service.clone(), data: self.data(), key_limit: self.key_limit };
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
            sqlx::query_scalar("SELECT content FROM received WHERE state <> 'declined' ORDER BY id")
                .fetch_all(&self.f.store.pool)
                .await
                .unwrap();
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

    /// The events that are saved, with what was done with them.
    async fn states(&self) -> Vec<(String, String)> {
        let states = sqlx::query_as("SELECT event, state FROM received ORDER BY event");
        states.fetch_all(&self.f.store.pool).await.unwrap()
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement).execute(&self.f.store.pool).await.unwrap();
    }

    async fn send(&self, chat: &Chat, key: &str, text: &str) -> Result<(), SendError> {
        self.matrix().send(chat, key, Part::Text(text)).await.map(|_| ())
    }

    /// How often Kuang has asked to join, leave or forget a room.
    fn asked_to(&self, what: &str, room: &str) -> usize {
        let asked = self.server.asked(room);
        let is_it = |path: &str| path == format!("rooms/{room}/{what}") || path == format!("{what}/{room}");
        asked.iter().filter(|asked| asked.method == "POST" && is_it(&asked.path)).count()
    }
}

/// The session with which somebody encrypts in a room.
struct Keys {
    room: &'static str,
    sender: &'static str,
    session: GroupSession,
    key: serde_json::Value,
}

impl Keys {
    fn new(room: &'static str, sender: &'static str) -> Self {
        let session = GroupSession::new(SessionConfig::version_1());
        let reading = InboundGroupSession::new(&session.session_key(), SessionConfig::version_1());
        let key = json!({
            "algorithm": "m.megolm.v1.aes-sha2", "room_id": room, "session_id": session.session_id(),
            "session_key": reading.export_at_first_known_index().to_base64(), "sender_key": SENDER_KEY,
            "sender_claimed_keys": {}, "forwarding_curve25519_key_chain": []
        });
        Self { room, sender, session, key }
    }

    /// Puts the key into the store of Kuang, which may be running.
    async fn reach(&self, w: &World) {
        let saved = fs::read_to_string(w.folder().join("session.json")).unwrap();
        let saved: serde_json::Value = serde_json::from_str(&saved).unwrap();
        let store = SqliteCryptoStore::open(w.folder().join("store"), None).await.unwrap();
        let device = saved["device_id"].as_str().unwrap();
        let machine = OlmMachineBuilder::new(<&UserId>::try_from(KUANG).unwrap(), device.into());
        let machine = machine.with_crypto_store(store).build().await.unwrap();
        let key: ExportedRoomKey = serde_json::from_value(self.key.clone()).unwrap();
        machine.store().import_exported_room_keys(vec![key], |_, _| {}).await.unwrap();
    }

    fn locked(&mut self, id: &str, kind: &serde_json::Value, content: &serde_json::Value) -> serde_json::Value {
        self.sealed(id, &json!({"type": kind, "room_id": self.room, "content": content}))
    }

    /// Whatever its sender wants to be in it.
    fn sealed(&mut self, id: &str, plain: &serde_json::Value) -> serde_json::Value {
        json!({"type": "m.room.encrypted", "event_id": id, "sender": self.sender, "origin_server_ts": 1,
               "content": {"algorithm": "m.megolm.v1.aes-sha2", "session_id": self.session.session_id(),
                           "sender_key": SENDER_KEY, "device_id": "B",
                           "ciphertext": self.session.encrypt(plain.to_string()).to_base64()}})
    }

    fn says(&mut self, id: &str, text: &str) -> serde_json::Value {
        self.locked(id, &json!("m.room.message"), &json!({"msgtype": "m.text", "body": text}))
    }
}

fn owned((event, state): (&str, &str)) -> (String, String) {
    (event.to_owned(), state.to_owned())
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
    // It is said again every eight seconds.
    let shown = w.server.asked("/typing/")[0].body["timeout"].as_u64().unwrap();
    assert!((10_000..=30_000).contains(&shown), "{shown}");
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
    let mut bob = Keys::new(GARDEN, BOB);
    bob.reach(&w).await;
    let mut encrypted = |id: &str, kind: serde_json::Value, text: &str| {
        bob.locked(id, &kind, &json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}}))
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

/// A server passes on what the server of a stranger has sent to all devices of Kuang, whatever it is.
#[tokio::test]
async fn a_message_to_the_device_that_the_sdk_cannot_read_costs_nothing() {
    let w = world().await;
    let mut answer = joined("s1", HOME, &[said("$1", ALICE, "one")], json!({"limited": false}));
    answer["to_device"]["events"] = json!([
        {"type": 7, "sender": EVE, "content": {}}, {"sender": EVE}, {"type": "m.dummy", "sender": EVE, "content": {}}
    ]);
    w.server.give("s0", answer);
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "two")]);
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one", "two"]);
    w.state(|state| matches!(state, State::Connected { .. })).await;
}

/// The SDK keeps the first one, and fails at the next one because of it.
#[tokio::test]
async fn invitations_that_the_sdk_cannot_read_cost_nothing() {
    let w = world().await;
    let mut odd = invite(EVE, true);
    odd["invite_state"]["events"][0]["content"]["is_direct"] = json!("yes");
    let left = |room: &str| {
        let asked = w.server.asked(room);
        asked.iter().filter(|asked| asked.method == "POST" && asked.path.contains("leave")).count()
    };
    for (from, to, id, text) in [("s0", "s1", "$1", "one"), ("s1", "s2", "$2", "two")] {
        let mut answer = joined(to, HOME, &[said(id, ALICE, text)], json!({"limited": false}));
        answer["rooms"]["invite"] = json!({"!odd:test": odd});
        w.server.give(from, answer);
        w.up_to(to).await;
    }
    assert_eq!(w.texts().await, ["one", "two"]);
    w.eventually(async || left("!odd:test") > 0).await;
    let mut answer = joined("s3", HOME, &[said("$3", ALICE, "three")], json!({"limited": false}));
    answer["rooms"]["invite"] = json!({"!alice:test": invite(ALICE, false), "!odd:test": invite(ALICE, false)});
    w.server.give("s2", answer);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["one", "two", "three"]);
    let joined = |room: &str| w.server.asked(room).iter().any(|asked| asked.path.contains("join"));
    w.eventually(async || joined("!alice:test") && joined("!odd:test")).await;
}

/// The SDK leaves the rooms before a room with it, and goes from one to the next for as long as there is one.
#[tokio::test]
async fn an_invitation_to_a_room_that_follows_itself_is_declined_once() {
    let mut w = world().await;
    let rooms = json!({"!loop:test": invite_after(EVE, "!loop:test")});
    w.server.give("s0", json!({"next_batch": "s1", "rooms": {"invite": rooms}}));
    w.eventually(async || w.asked_to("leave", "!loop:test") == 1).await;
    w.server.give_events("s1", "s2", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s2").await;
    // The SDK no longer has it, so nothing is declined again.
    w.eventually(async || w.asked_to("forget", "!loop:test") == 1).await;
    w.stop().await;
    w.start().await;
    w.server.give_events("s2", "s3", HOME, &[said("$2", ALICE, "two")]);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["one", "two"]);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!((w.asked_to("leave", "!loop:test"), w.asked_to("join", "!loop:test")), (1, 0));
}

#[tokio::test]
async fn an_invitation_that_names_a_room_of_kuang_costs_only_itself() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    let mut answer = joined("s2", HOME, &[said("$2", ALICE, "two")], json!({"limited": false}));
    answer["rooms"]["invite"] = json!({"!next:test": invite_after(EVE, HOME)});
    w.server.give("s1", answer);
    w.eventually(async || w.asked_to("leave", "!next:test") == 1).await;
    w.server.give_events("s2", "s3", HOME, &[said("$3", ALICE, "three")]);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["one", "two", "three"]);
    w.eventually(async || w.asked_to("forget", "!next:test") == 1).await;
    assert_eq!((w.asked_to("leave", HOME), w.asked_to("forget", HOME), w.asked_to("leave", "!next:test")), (0, 0, 1));
    w.send(&chat(HOME, ChatKind::Owner), "kuang-1-0", "still here").await.unwrap();
}

/// The SDK knows of a room before it has saved who has invited to it. Gives an invitation of Alice with the sync from
/// `since`, while the SDK cannot save it.
async fn invite_unsaved(w: &World, since: &str, next: &str) {
    // Nothing else writes there then.
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(w.folder().join("store/matrix-sdk-state.sqlite3"));
    let state = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let mut writing = state.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *writing).await.unwrap();
    let before = w.server.asked("!alice:test").len();
    let rooms = json!({"!alice:test": invite(ALICE, false)});
    w.server.give(since, json!({"next_batch": next, "rooms": {"invite": rooms}}));
    // A little less than the time for which the SDK waits for the database, so that Kuang looks at least once.
    let begin = Instant::now();
    while begin.elapsed() < Duration::from_millis(1900) && w.server.asked("!alice:test").len() == before {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    sqlx::query("COMMIT").execute(&mut *writing).await.unwrap();
    w.eventually(async || w.server.asked("!alice:test").len() > before).await;
}

#[tokio::test]
async fn an_invitation_that_is_not_saved_yet_is_not_declined() {
    let w = world().await;
    invite_unsaved(&w, "s0", "s1").await;
    assert_eq!((w.asked_to("leave", "!alice:test"), w.asked_to("join", "!alice:test")), (0, 1));
}

/// The room is new to the SDK a second time then.
#[tokio::test]
async fn an_invitation_after_a_declined_one_is_not_declined_before_it_is_saved() {
    let w = world().await;
    let rooms = json!({"!alice:test": invite(EVE, false)});
    w.server.give("s0", json!({"next_batch": "s1", "rooms": {"invite": rooms}}));
    w.eventually(async || w.asked_to("leave", "!alice:test") == 1).await;
    w.server.give_events("s1", "s2", HOME, &[said("$1", ALICE, "one")]);
    w.eventually(async || w.asked_to("forget", "!alice:test") == 1).await;
    w.up_to("s2").await;
    invite_unsaved(&w, "s2", "s3").await;
    assert_eq!((w.asked_to("leave", "!alice:test"), w.asked_to("join", "!alice:test")), (1, 1));
}

/// The new invitation comes while the answer to the old one is under way, and the old one is noted before the messages
/// of the same sync are saved.
#[tokio::test]
async fn an_invitation_that_overtakes_the_answer_to_an_older_one_is_not_hidden() {
    let w = world().await;
    let (leave, look) = ("rooms/!alice:test/leave", format!("rooms/{HOME}/state"));
    w.server.hold(leave);
    w.server.give("s0", json!({"next_batch": "s1", "rooms": {"invite": {"!alice:test": invite(EVE, false)}}}));
    w.eventually(async || w.asked_to("leave", "!alice:test") == 1).await;
    w.server.hold(&look);
    let mut answer = joined("s2", HOME, &[said("$1", ALICE, "one")], json!({"limited": false}));
    answer["rooms"]["invite"] = json!({"!alice:test": invite(ALICE, false)});
    w.server.give("s1", answer);
    w.eventually(async || !w.server.asked(&look).is_empty()).await;
    w.server.release(leave);
    // Until Kuang has read the answer.
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.server.release(&look);
    w.up_to("s2").await;
    w.eventually(async || w.asked_to("join", "!alice:test") == 1).await;
    assert_eq!((w.asked_to("leave", "!alice:test"), w.asked_to("forget", "!alice:test")), (1, 0));
}

/// One that the homeserver does not let Kuang join is tried again later and later.
#[tokio::test]
async fn an_invitation_that_fails_does_not_hold_up_the_others() {
    let w = world().await;
    w.server.fail("!stuck:test", 1000, 500, json!({"errcode": "M_UNKNOWN", "error": "x"}));
    let rooms = json!({"!stuck:test": invite(BOB, true)});
    w.server.give("s0", json!({"next_batch": "s1", "rooms": {"invite": rooms}}));
    w.eventually(async || w.asked_to("join", "!stuck:test") == 3).await;
    let rooms = json!({"!alice:test": invite(ALICE, false), "!eve:test": invite(EVE, false)});
    w.server.give("s1", json!({"next_batch": "s2", "rooms": {"invite": rooms}}));
    let begin = Instant::now();
    w.eventually(async || w.asked_to("join", "!alice:test") == 1 && w.asked_to("leave", "!eve:test") == 1).await;
    assert!(begin.elapsed() < Duration::from_secs(3), "{:?}", begin.elapsed());
}

/// Whoever writes in an encrypted room gives an event any type, and the homeserver does not see it.
#[tokio::test]
async fn a_join_of_kuang_that_somebody_else_has_written_hides_nothing() {
    let w = world().await;
    let (mut bob, mut eve) = (Keys::new(GARDEN, BOB), Keys::new(GARDEN, EVE));
    bob.reach(&w).await;
    eve.reach(&w).await;
    let mention = |text: &str| json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}});
    let step = |membership: &str| json!({"type": "m.room.member", "room_id": GARDEN, "state_key": KUANG, "content": {"membership": membership}});
    let garden = [
        bob.locked("$1", &json!("m.room.message"), &mention("before it")),
        eve.sealed("$2", &step("invite")),
        eve.sealed("$3", &step("join")),
        bob.locked("$4", &json!("m.room.message"), &mention("after it")),
    ];
    w.server.give_events("s0", "s1", GARDEN, &garden);
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["before it", "after it"]);
}

/// Each such sync ends the session, and the next one begins before the message.
#[tokio::test]
async fn a_key_is_not_waited_for_anew_after_each_sync_that_the_sdk_cannot_read() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(3);
    w.start().await;
    let mut alice = Keys::new(HOME, ALICE);
    w.server.give_events("s0", "s1", HOME, &[alice.says("$1", "one")]);
    let mut answer = joined("s2", HOME, &[said("$2", ALICE, "two")], json!({"limited": false}));
    answer["to_device"]["events"] = json!([{"type": 7, "sender": EVE, "content": {}}]);
    w.server.give("s1", answer);
    let begin = Instant::now();
    w.up_to("s2").await;
    assert!(begin.elapsed() < Duration::from_secs(20), "{:?}", begin.elapsed());
    assert_eq!(w.texts().await, ["two"]);
    assert_eq!(w.replies().await, [(HOME.to_owned(), UNREAD.to_owned())]);
}

/// The stores get such a sync in pieces, each with a position that is none of the homeserver.
#[tokio::test]
async fn a_store_that_was_left_in_the_midst_of_the_pieces_gets_the_state_of_all_rooms_again() {
    let mut w = world().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    w.eventually(async || w.server.synced_from().contains(&Some("s1".into()))).await;
    w.stop().await;
    let store = SqliteStateStore::open(w.folder().join("store"), None).await.unwrap();
    let piece = StateStoreDataValue::SyncToken("piece-6f0e3a52-5f0c-4a57-9d0e-2a4f8c1b7d11".to_owned());
    store.set_kv_data(StateStoreDataKey::SyncToken, piece).await.unwrap();
    drop(store);
    let full_from_s1 = |w: &World| {
        let asked = w.server.asked("sync");
        let from_s1 = asked.iter().filter(|asked| asked.query.get("since").is_some_and(|since| since == "s1"));
        from_s1.map(|asked| asked.query.get("full_state").is_some_and(|full| full == "true")).collect::<Vec<_>>()
    };
    let before = full_from_s1(&w);
    assert!(!before.contains(&true), "{before:?}");
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "two")]);
    w.start().await;
    w.up_to("s2").await;
    assert_eq!(full_from_s1(&w)[before.len()..], [true]);
}

/// Old rooms may have numbers in their events with which the SDK cannot take out what is deleted.
#[tokio::test]
async fn a_room_that_the_sdk_cannot_read_is_read_all_the_same() {
    let w = world().await;
    let mention = |id: &str, text: &str| {
        event(id, BOB, json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}}))
    };
    let topic = json!({"type": "m.room.topic", "state_key": "", "event_id": "$topic", "sender": EVE,
                       "origin_server_ts": 1, "content": {"topic": "Beans", "height": 1.5}});
    w.server.give_events("s0", "s1", GARDEN, std::slice::from_ref(&topic));
    w.up_to("s1").await;
    let deleted = json!({"type": "m.room.redaction", "event_id": "$gone", "sender": EVE, "origin_server_ts": 1,
                         "redacts": "$topic", "content": {"redacts": "$topic"}});
    let garden = [mention("$1", "before it"), deleted, mention("$2", "after it")];
    let mut answer = joined("s2", GARDEN, &garden, json!({"limited": true, "prev_batch": "p"}));
    let home = joined("s2", HOME, &[said("$3", ALICE, "at home")], json!({"limited": false}));
    answer["rooms"]["join"][HOME] = home["rooms"]["join"][HOME].clone();
    w.server.give("s1", answer);
    let chunk = [&garden[2], &garden[1], &garden[0], &mention("$0", "in the gap")];
    w.server.page("s2", json!({"start": "s2", "chunk": chunk}));
    w.server.give_events("s2", "s3", GARDEN, &[mention("$4", "later")]);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["in the gap", "before it", "after it", "at home", "later"]);
}

/// Nothing is left out because the disk is full.
#[tokio::test]
async fn a_disk_that_fails_is_not_taken_for_something_unreadable() {
    let w = world().await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(w.folder().join("store/matrix-sdk-state.sqlite3"));
    let state = sqlx::SqlitePool::connect_with(options).await.unwrap();
    // Not for the sync itself, but for what is done after it has failed because of its content.
    let blocking = "CREATE TRIGGER t BEFORE INSERT ON kv_blob WHEN instr(NEW.value, CAST('piece' AS BLOB)) \
                    BEGIN SELECT RAISE(ABORT, 'no'); END";
    sqlx::query(blocking).execute(&state).await.unwrap();
    let mut answer = joined("s1", HOME, &[said("$1", ALICE, "one")], json!({"limited": false}));
    answer["to_device"]["events"] = json!([{"type": 7, "sender": EVE, "content": {}}]);
    answer["rooms"]["invite"] = json!({"!alice:test": invite(ALICE, false)});
    w.server.give("s0", answer);
    let sentence = w.failing().await;
    assert!(sentence.contains("free space"), "{sentence}");
    assert_eq!(w.position().await, Some(format!("{KUANG} s0")));
    sqlx::query("DROP TRIGGER t").execute(&state).await.unwrap();
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one"]);
    w.eventually(async || w.server.asked("!alice:test").iter().any(|asked| asked.path.contains("join"))).await;
}

const UNREAD: &str = "I could not decrypt a message, because its key has not arrived. Please send it again.";

impl World {
    /// What is to be sent, with the address of its chat.
    async fn replies(&self) -> Vec<(String, String)> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT c.address, json_extract(o.content, '$.text.markdown') FROM outbox o JOIN chats c ON c.id = o.chat_id \
             WHERE o.kind = 'reply' ORDER BY o.id",
        )
        .fetch_all(&self.f.store.pool)
        .await
        .unwrap();
        rows
    }
}

#[tokio::test]
async fn a_message_whose_key_comes_late_is_answered_once_and_in_its_place() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(60);
    w.start().await;
    let mut alice = Keys::new(HOME, ALICE);
    w.server.give_events("s0", "s1", HOME, &[said("$0", ALICE, "zero"), alice.says("$1", "one")]);
    let mut answer = joined("s2", HOME, &[said("$2", ALICE, "two")], json!({"limited": false}));
    let garden = event("$3", BOB, json!({"msgtype": "m.text", "body": "three", "m.mentions": {"user_ids": [KUANG]}}));
    answer["rooms"]["join"][GARDEN] =
        joined("", GARDEN, &[garden], json!({"limited": false}))["rooms"]["join"][GARDEN].clone();
    w.server.give("s1", answer);
    // Other rooms do not wait.
    w.eventually(async || w.texts().await == ["zero", "three"]).await;
    // Whoever is killed now has to get the locked one again.
    assert_eq!(w.position().await, Some(format!("{KUANG} s0")));
    assert!(!w.server.asked(&format!("room_keys/keys/{HOME}/{}", alice.session.session_id())).is_empty());

    alice.reach(&w).await;
    w.server.give_events("s2", "s3", HOME, &[said("$4", ALICE, "four")]);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["zero", "three", "one", "two", "four"]);
    assert_eq!(w.replies().await, []);
}

#[tokio::test]
async fn a_kill_while_a_message_waits_for_its_key_loses_nothing() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(60);
    w.start().await;
    let mut alice = Keys::new(HOME, ALICE);
    w.server.give_events("s0", "s1", HOME, &[said("$0", ALICE, "zero"), alice.says("$1", "one")]);
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "two")]);
    w.eventually(async || w.server.synced_from().contains(&Some("s2".into()))).await;
    w.stop().await;
    assert_eq!(w.texts().await, ["zero"]);
    alice.reach(&w).await;
    w.start().await;
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["zero", "one", "two"]);
}

#[tokio::test]
async fn a_key_that_never_comes_is_said_once_an_hour() {
    let (log, _guard) = logging();
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(2);
    w.start().await;
    let (mut alice, mut bob, mut eve) = (Keys::new(HOME, ALICE), Keys::new(GARDEN, BOB), Keys::new(GARDEN, EVE));
    let mut edit = alice.says("$0", "* a");
    edit["content"]["m.relates_to"] = json!({"rel_type": "m.replace", "event_id": "$x"});
    let events = [edit, alice.says("$1", "a"), said("$2", ALICE, "b")];
    let mut answer = joined("s1", HOME, &events, json!({"limited": false}));
    let garden = joined("", GARDEN, &[eve.says("$3", "c"), bob.says("$4", "d")], json!({"limited": false}));
    answer["rooms"]["join"][GARDEN] = garden["rooms"]["join"][GARDEN].clone();
    let begin = Instant::now();
    w.server.give("s0", answer);
    w.up_to("s1").await;
    assert!(begin.elapsed() >= Duration::from_secs(2));
    let mut replies = w.replies().await;
    replies.sort();
    let [(garden, of_garden), (home, of_home)] = &replies[..] else { panic!("{replies:?}") };
    assert_eq!((garden.as_str(), home.as_str(), of_home.as_str()), (GARDEN, HOME, UNREAD));
    assert!(of_garden.contains("whether it was for me"), "{of_garden}");
    assert_eq!(w.states().await, [("$1", "declined"), ("$2", "new"), ("$4", "declined")].map(owned));
    assert!(log.text().contains("a message in Matrix could not be decrypted"), "{}", log.text());

    // The hour is over in one of the chats, and a repeated sync says nothing again.
    w.server.give_events("s1", "s2", HOME, &[alice.says("$5", "e")]);
    w.up_to("s2").await;
    assert_eq!(w.replies().await.len(), 2);
    w.sql("UPDATE outbox SET created_at = '2026-01-01T00:00:00Z'").await;
    w.stop().await;
    w.sql("UPDATE channel_state SET position = replace(position, 's2', 's1')").await;
    w.start().await;
    w.up_to("s2").await;
    assert_eq!(w.replies().await.len(), 2);
    w.server.give_events("s2", "s3", HOME, &[alice.says("$6", "f")]);
    w.up_to("s3").await;
    assert_eq!(w.replies().await.len(), 3);
}

const ODD: &str = "I could not read a message, because it is written in a form that I do not know. Please send it again \
                   in another way.";

#[tokio::test]
async fn numbers_that_the_specification_does_not_allow_cost_no_file() {
    let w = world().await;
    let mut alice = Keys::new(HOME, ALICE);
    alice.reach(&w).await;
    let voice = json!({"msgtype": "m.audio", "body": "Voice message", "url": "mxc://test/a",
                       "info": {"mimetype": "audio/ogg", "size": 14, "duration": 2999.5},
                       "org.matrix.msc1767.audio": {"duration": 2999.5, "waveform": [0.5]},
                       "org.matrix.msc3245.voice": {}});
    let mut no_info = voice.clone();
    no_info.as_object_mut().unwrap().remove("info");
    let image = json!({"msgtype": "m.image", "body": "Look", "filename": "a.png", "url": "mxc://test/b",
                       "info": {"mimetype": "image/png", "size": -1, "w": 100.5, "h": 100.5}});
    let file = json!({"msgtype": "m.file", "body": "a.jpg", "url": "mxc://test/c",
                      "info": {"mimetype": "image/jpeg", "size": 1e300, "thumbnail_info": 7}});
    let none = json!({"msgtype": "m.file", "body": "b.txt", "url": "mxc://test/d", "info": "large"});
    let events = [
        event("$1", ALICE, voice.clone()),
        alice.locked("$2", &json!("m.room.message"), &voice),
        event("$3", ALICE, no_info),
        event("$4", ALICE, image),
        event("$5", ALICE, file),
        event("$6", ALICE, none),
    ];
    w.server.give_events("s0", "s1", HOME, &events);
    let made = w.up_to("s1").await;
    let known: Vec<_> = made
        .iter()
        .map(|message| {
            let [Media { kind, name, mime, bytes, seconds, .. }] = &message.media[..] else { panic!("{message:?}") };
            (message.event.as_str(), *kind, name.as_str(), mime.as_str(), *bytes, *seconds)
        })
        .collect();
    assert_eq!(
        known,
        [
            ("$1", MediaKind::Voice, "Voice message", "audio/ogg", 14, Some(2)),
            ("$2", MediaKind::Voice, "Voice message", "audio/ogg", 14, Some(2)),
            ("$3", MediaKind::Voice, "Voice message", "application/octet-stream", 0, Some(2)),
            ("$4", MediaKind::Image, "a.png", "image/png", 0, None),
            ("$5", MediaKind::Image, "a.jpg", "image/jpeg", 0, None),
            ("$6", MediaKind::File, "b.txt", "application/octet-stream", 0, None),
        ]
    );
    assert_eq!(w.replies().await, []);
}

#[tokio::test]
async fn a_message_that_cannot_be_read_is_said_once_an_hour() {
    let (log, _guard) = logging();
    let w = world().await;
    let mut alice = Keys::new(HOME, ALICE);
    alice.reach(&w).await;
    let odd = json!({"msgtype": "m.file", "body": "secret.txt", "url": 7});
    let mut edit = odd.clone();
    edit["m.relates_to"] = json!({"rel_type": "m.replace", "event_id": "$x"});
    let events = [
        said("$0", ALICE, "before"),
        alice.locked("$1", &json!("m.room.message"), &odd),
        event("$2", ALICE, odd.clone()),
        event("$3", ALICE, edit),
        event("$4", EVE, odd.clone()),
        said("$5", ALICE, "after"),
    ];
    w.server.give_events("s0", "s1", HOME, &events);
    w.up_to("s1").await;
    let states = [("$0", "new"), ("$1", "declined"), ("$2", "declined"), ("$5", "new")].map(owned);
    assert_eq!(w.states().await, states);
    assert_eq!(w.replies().await, [owned((HOME, ODD))]);

    // In a group, only if it says that it is for Kuang.
    let mut meant = odd.clone();
    meant["m.mentions"] = json!({"user_ids": [KUANG]});
    w.server.give_events("s1", "s2", GARDEN, &[event("$6", BOB, odd)]);
    w.up_to("s2").await;
    assert_eq!((w.states().await, w.replies().await.len()), (states.to_vec(), 1));
    w.server.give_events("s2", "s3", GARDEN, &[event("$7", BOB, meant)]);
    w.up_to("s3").await;
    assert_eq!(w.replies().await[1..], [owned((GARDEN, ODD))]);
    let log = log.text();
    assert!(log.contains("a message in Matrix has a form that cannot be read"), "{log}");
    assert!(!log.contains("secret") && !log.contains(ALICE), "{log}");
}

#[tokio::test]
async fn an_error_of_the_backup_does_not_say_that_the_key_is_missing() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(2);
    w.start().await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let (mut alice, mut other) = (Keys::new(HOME, ALICE), Keys::new(HOME, ALICE));
    w.server.fail("room_keys/keys", 1000, 503, json!({"errcode": "M_UNKNOWN", "error": "secret"}));
    w.server.give_events("s0", "s1", HOME, &[alice.says("$1", "one")]);
    let begin = Instant::now();
    w.eventually(async || begin.elapsed() > Duration::from_secs(5)).await;
    assert_eq!((w.states().await, w.replies().await), (vec![], vec![]));
    alice.reach(&w).await;
    w.server.give_events("s1", "s2", HOME, &[]);
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one"]);

    // It does not wait for ever.
    w.server.give_events("s2", "s3", HOME, &[other.says("$2", "two")]);
    w.up_to("s3").await;
    let sentence = "I could not decrypt a message, because the homeserver does not say whether it has its key. Please \
                    send it again.";
    assert_eq!(w.replies().await, [owned((HOME, sentence))]);
}

#[tokio::test]
async fn the_time_in_which_nothing_can_be_saved_is_not_time_for_the_key() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(4);
    w.start().await;
    let mut alice = Keys::new(HOME, ALICE);
    w.sql("CREATE TRIGGER t BEFORE INSERT ON received BEGIN SELECT RAISE(ABORT, 'no'); END").await;
    w.server.give_events("s0", "s1", HOME, &[said("$0", ALICE, "zero"), alice.says("$1", "one")]);
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "two")]);
    w.failing().await;
    let begin = Instant::now();
    w.eventually(async || begin.elapsed() > Duration::from_secs(5)).await;
    w.sql("DROP TRIGGER t").await;
    w.eventually(async || w.server.synced_from().contains(&Some("s2".into()))).await;
    assert_eq!((w.states().await, w.replies().await), (vec![owned(("$0", "new"))], vec![]));
    alice.reach(&w).await;
    w.server.give_events("s2", "s3", HOME, &[]);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["zero", "one", "two"]);
}

#[tokio::test]
async fn the_time_that_a_room_takes_to_be_forgotten_is_not_time_for_the_key() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(5);
    w.start().await;
    let mut alice = Keys::new(HOME, ALICE);
    w.server.hold("rooms/!eve:test/forget");
    let mut answer = joined("s1", HOME, &[alice.says("$1", "one")], json!({"limited": false}));
    answer["rooms"]["invite"] = json!({"!eve:test": invite(EVE, false)});
    w.server.give("s0", answer);
    w.eventually(async || w.asked_to("leave", "!eve:test") == 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    w.server.give_events("s1", "s2", HOME, &[said("$2", ALICE, "two")]);
    w.eventually(async || w.asked_to("forget", "!eve:test") == 1).await;
    tokio::time::sleep(w.key_limit).await;
    w.server.give_events("s2", "s3", HOME, &[]);
    w.server.release("rooms/!eve:test/forget");
    w.eventually(async || w.server.synced_from().contains(&Some("s3".into()))).await;
    assert_eq!((w.states().await, w.replies().await), (vec![], vec![]));
    alice.reach(&w).await;
    w.server.give_events("s3", "s4", HOME, &[]);
    w.up_to("s4").await;
    assert_eq!(w.texts().await, ["one", "two"]);
}

/// The SDK then does not call its own handler that looks for the key.
#[tokio::test]
async fn a_key_is_looked_for_although_the_sdk_has_failed_at_the_sync() {
    let mut w = quiet_with(|_| {}).await;
    w.key_limit = Duration::from_secs(60);
    w.start().await;
    w.eventually(async || w.folder().join("recovery-key").exists()).await;
    let (mut bob, mut alice) = (Keys::new(GARDEN, BOB), Keys::new(HOME, ALICE));
    bob.reach(&w).await;
    let bad = bob.locked("$bad", &json!(7), &json!({}));
    let mut answer = joined("s1", HOME, &[alice.says("$1", "one")], json!({"limited": false}));
    answer["rooms"]["join"][GARDEN] =
        joined("", GARDEN, &[bad], json!({"limited": false}))["rooms"]["join"][GARDEN].clone();
    w.server.give("s0", answer);
    let path = format!("room_keys/keys/{HOME}/{}", alice.session.session_id());
    w.eventually(async || !w.server.asked(&path).is_empty()).await;
    alice.reach(&w).await;
    w.server.give_events("s1", "s2", HOME, &[]);
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one"]);
}

#[tokio::test]
async fn files_and_recordings_come_with_what_is_known_of_them() {
    let w = world().await;
    let events = [
        event(
            "$1",
            ALICE,
            json!({"msgtype": "m.image", "body": "cat.png", "url": "mxc://test/a",
                                  "info": {"mimetype": "image/png", "size": 12, "w": 3, "h": 4}}),
        ),
        event(
            "$2",
            ALICE,
            json!({"msgtype": "m.file", "body": "Please **read**", "filename": "../../x.pdf",
                                  "url": "mxc://test/b", "info": {"mimetype": "application/pdf", "size": 13}}),
        ),
        event(
            "$3",
            ALICE,
            json!({"msgtype": "m.audio", "body": "Voice message", "url": "mxc://test/c",
                                  "info": {"mimetype": "audio/ogg", "size": 14, "duration": 2999},
                                  "org.matrix.msc3245.voice": {}}),
        ),
        event(
            "$4",
            ALICE,
            json!({"msgtype": "m.audio", "body": "Voice message", "url": "mxc://test/c",
                                  "org.matrix.msc1767.audio": {"duration": 61000}, "org.matrix.msc3245.voice": {}}),
        ),
        event(
            "$5",
            ALICE,
            json!({"msgtype": "m.audio", "body": "song.mp3", "url": "mxc://test/d",
                                  "info": {"mimetype": "audio/mpeg"}}),
        ),
        event("$6", ALICE, json!({"msgtype": "m.video", "body": "film.mp4", "url": "mxc://test/e"})),
        event(
            "$7",
            ALICE,
            json!({"msgtype": "m.file", "body": "photo.jpg", "url": "mxc://test/f",
                                  "info": {"mimetype": "image/jpeg"}}),
        ),
    ];
    w.server.give_events("s0", "s1", HOME, &events);
    let made = w.up_to("s1").await;
    let known: Vec<_> = made
        .iter()
        .map(|message| {
            let [Media { kind, name, mime, bytes, seconds, .. }] = &message.media[..] else { panic!("{message:?}") };
            (message.text.as_str(), *kind, name.as_str(), mime.as_str(), *bytes, *seconds)
        })
        .collect();
    assert_eq!(
        known,
        [
            ("", MediaKind::Image, "cat.png", "image/png", 12, None),
            ("Please **read**", MediaKind::File, "../../x.pdf", "application/pdf", 13, None),
            ("", MediaKind::Voice, "Voice message", "audio/ogg", 14, Some(2)),
            ("", MediaKind::Voice, "Voice message", "application/octet-stream", 0, Some(61)),
            ("", MediaKind::File, "song.mp3", "audio/mpeg", 0, None),
            ("", MediaKind::File, "film.mp4", "application/octet-stream", 0, None),
            ("", MediaKind::Image, "photo.jpg", "image/jpeg", 0, None),
        ]
    );

    // In a group, a file is for Kuang only if it is mentioned.
    let image = json!({"msgtype": "m.image", "body": "What is this?", "filename": "a.png", "url": "mxc://test/a"});
    let mut meant = image.clone();
    meant["m.mentions"] = json!({"user_ids": [KUANG]});
    w.server.give_events("s1", "s2", GARDEN, &[event("$8", BOB, image), event("$9", BOB, meant)]);
    let made = w.up_to("s2").await.split_off(7);
    let [message] = &made[..] else { panic!("{made:?}") };
    assert_eq!((message.event.as_str(), message.text.as_str(), message.media.len()), ("$9", "What is this?", 1));
}

fn media(source: serde_json::Value) -> Media {
    Media { kind: MediaKind::File, name: "a.txt".into(), mime: "text/plain".into(), bytes: 1, seconds: None, source }
}

#[tokio::test]
async fn a_file_is_fetched_from_the_homeserver_alone_and_no_more_of_it_than_wanted() {
    let w = world().await;
    let fetch =
        async |id: &str, most: u64| w.matrix().fetch(&media(json!({"url": format!("mxc://test/{id}")})), most).await;
    w.server.media("a", Download::Bytes(b"0123456789".to_vec()));
    assert_eq!(fetch("a", 10).await.unwrap(), b"0123456789");
    assert_eq!(w.server.asked("media/download/test/a").len(), 1);
    // Whatever the event has said.
    assert_eq!(never(fetch("a", 9).await), "It is too large.");
    w.server.media("endless", Download::Endless);
    assert_eq!(never(fetch("endless", 5_000).await), "It is too large.");

    let elsewhere = Homeserver::start().await;
    w.server.media("moved", Download::Elsewhere(format!("{}/x", elsewhere.url())));
    let mut reasons = vec![never(fetch("moved", 10).await)];
    assert!(reasons[0].contains("another address"), "{reasons:?}");
    assert!(elsewhere.asked("").is_empty());

    reasons.push(never(fetch("gone", 10).await));
    w.server.fail("download/", 1, 404, json!("<html>secret page of the proxy</html>"));
    reasons.push(later(fetch("a", 10).await).1);
    let limit = json!({"errcode": "M_LIMIT_EXCEEDED", "error": "secret words", "retry_after_ms": 7000});
    w.server.fail("download/", 1, 429, limit);
    let (after, reason) = later(fetch("a", 10).await);
    assert_eq!(after, Some(Duration::from_secs(7)));
    reasons.push(reason);
    for source in [json!({"url": "https://example.org/x"}), json!({"url": "mxc://test/../../x"}), json!({"id": 7})] {
        reasons.push(never(w.matrix().fetch(&media(source), 10).await));
    }
    w.server.stop().await;
    reasons.push(later(fetch("a", 10).await).1);
    for reason in reasons {
        assert!(!["127.0.0.1", "secret", "mxc", ":test", "test/"].iter().any(|part| reason.contains(part)), "{reason}");
    }
}

#[tokio::test]
async fn an_old_homeserver_gives_files_at_the_old_address() {
    let mut w = quiet_with(|_| {}).await;
    w.server.is_old();
    w.start().await;
    w.server.media("a", Download::Bytes(b"old".to_vec()));
    assert_eq!(w.matrix().fetch(&media(json!({"url": "mxc://test/a"})), 10).await.unwrap(), b"old");
}

#[tokio::test]
async fn a_file_goes_with_its_kind_and_only_once_for_its_key() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    let send = async |key: &str, name: &str, mime: &str, caption: &str| {
        w.matrix().send(&home, key, Part::File { name, mime, bytes: b"bytes", caption }).await
    };
    // A server need not say how much it takes.
    send("kuang-1-0", "a.png", "image/png", "A **cat**").await.unwrap();
    send("kuang-1-0", "a.png", "image/png", "A **cat**").await.unwrap();
    for (key, name, mime) in [("k-2", "b.mp3", "audio/mpeg"), ("k-3", "c.mp4", "video/mp4"), ("k-4", "d.pdf", "a/b")] {
        send(key, name, mime, "").await.unwrap();
    }
    let sent: Vec<_> = w.server.sent().into_iter().map(|(_, content)| content).collect();
    let kinds: Vec<_> = sent.iter().map(|content| content["msgtype"].as_str().unwrap()).collect();
    assert_eq!(kinds.len(), 4, "{sent:?}");
    let of = |kind: &str| sent.iter().find(|content| content["msgtype"] == kind).unwrap();
    let image = of("m.image");
    assert_eq!((&image["body"], &image["filename"]), (&json!("A **cat**"), &json!("a.png")));
    assert!(image["formatted_body"].as_str().unwrap().contains("<strong>cat</strong>"));
    assert_eq!((&image["info"]["size"], &image["info"]["mimetype"]), (&json!(5), &json!("image/png")));
    assert!(image["url"].as_str().unwrap().starts_with("mxc://test/"));
    assert_eq!(image["m.mentions"], json!({}));
    assert_eq!((&of("m.audio")["body"], &of("m.video")["body"]), (&json!("b.mp3"), &json!("c.mp4")));
    let file = of("m.file");
    assert_eq!((&file["body"], &file["filename"]), (&json!("d.pdf"), &json!("d.pdf")));
    assert_eq!(w.server.uploads()[0], ("image/png".into(), b"bytes".to_vec()));
}

#[tokio::test]
async fn an_image_that_not_every_client_shows_goes_as_a_file() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    for mime in ["image/svg+xml", "image/heic", "image/avif", "image/webp"] {
        let what = Part::File { name: "a", mime, bytes: b"x", caption: "" };
        w.matrix().send(&chat(HOME, ChatKind::Owner), &mime.replace('/', "-"), what).await.unwrap();
    }
    let sent = w.server.sent();
    let kinds = sent.iter().map(|(_, content)| [&content["info"]["mimetype"], &content["msgtype"]]);
    let mut kinds: Vec<_> = kinds.map(|both| both.map(|text| text.as_str().unwrap())).collect();
    kinds.sort_unstable();
    let file = |mime| [mime, "m.file"];
    let files = [file("image/avif"), file("image/heic"), file("image/svg+xml")];
    assert_eq!((&kinds[..3], kinds[3]), (&files[..], ["image/webp", "m.image"]));
}

#[tokio::test]
async fn a_file_whose_message_has_failed_is_not_uploaded_again() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    let send = async |key: &str, bytes: &[u8]| {
        w.matrix().send(&home, key, Part::File { name: "a.txt", mime: "text/plain", bytes, caption: "" }).await
    };
    w.server.fail("send/", 2, 502, json!({"errcode": "M_UNKNOWN", "error": "x"}));
    later(send("k-1", b"one").await);
    later(send("k-1", b"one").await);
    send("k-1", b"one").await.unwrap();
    assert_eq!(w.server.uploads().len(), 1);
    assert_eq!(w.server.sent()[0].1["url"], "mxc://test/upload1");
    // Another file is not taken for it, also under the same key.
    send("k-1", b"two").await.unwrap();
    send("k-2", b"one").await.unwrap();
    assert_eq!(w.server.uploads().len(), 3);
}

#[tokio::test]
async fn a_file_that_is_too_large_for_the_server_is_not_sent() {
    let w = world().await;
    w.server.give_events("s0", "s1", HOME, &[]);
    w.up_to("s1").await;
    let home = chat(HOME, ChatKind::Owner);
    let send = async |bytes: &[u8]| {
        let what = Part::File { name: "a.txt", mime: "text/plain", bytes, caption: "" };
        w.matrix().send(&home, "k", what).await
    };
    // The proxy before it can take less than the homeserver says.
    for body in [json!("<html>nginx</html>"), json!({"errcode": "M_TOO_LARGE", "error": "secret"})] {
        w.server.fail("upload", 1, 413, body);
        let reason = never(send(b"x").await);
        assert!(reason.contains("too large") && !reason.contains("secret"), "{reason}");
    }
    w.server.takes_at_most(4);
    let reason = never(send(b"12345").await);
    assert!(reason.contains("too large"), "{reason}");
    assert_eq!((w.server.uploads(), w.server.sent()), (vec![], vec![]));
    send(b"1234").await.unwrap();
    assert_eq!(w.server.uploads().len(), 1);
}

#[tokio::test]
async fn a_pill_is_a_mention_unless_it_is_quoted() {
    let w = world().await;
    let html = |id: &str, html: &str| {
        event(
            id,
            BOB,
            json!({"msgtype": "m.text", "body": id, "format": "org.matrix.custom.html",
                              "formatted_body": html}),
        )
    };
    let pill = r#"<a href="https://matrix.to/#/@kuang:test">Kuang</a>"#;
    let mut with_mentions = html("$8", pill);
    with_mentions["content"]["m.mentions"] = json!({});
    let events = [
        html("$1", &format!("{pill}: hello")),
        html("$2", "<A class='x' HREF='https://matrix.to/#/%40kuang%3Atest'>K</A>"),
        html("$3", r#"<a href="matrix:u/kuang:test">K</a>"#),
        html("$4", &format!("<mx-reply><blockquote>{pill} old</blockquote></mx-reply>new")),
        html("$5", &format!("<blockquote>a<blockquote>b</blockquote>{pill}</blockquote>new")),
        html("$6", r#"<a href="https://matrix.to/#/@kuang2:test">K</a> <a href="https://x.org/@kuang:test">K</a>"#),
        html("$7", &format!("<blockquote>a</blockquote>{pill}")),
        // A client that says whom it mentions says so of everybody.
        with_mentions,
        html("$9", "&lt;a href=\"https://matrix.to/#/@kuang:test\"&gt; Kuang @kuang:test"),
    ];
    w.server.give_events("s0", "s1", GARDEN, &events);
    let made: Vec<_> = w.up_to("s1").await.into_iter().map(|message| message.event).collect();
    assert_eq!(made, ["$1", "$2", "$3", "$7"]);
}

#[tokio::test]
async fn the_quote_in_the_text_is_cut_out_and_used_if_nothing_else_is_there() {
    let w = world().await;
    let body = "> <@eve:test> first line\n> second line\n\nWhy?";
    let answer = |body: &str| {
        json!({"msgtype": "m.text", "body": body, "m.mentions": {"user_ids": [KUANG]},
               "m.relates_to": {"m.in_reply_to": {"event_id": "$gone"}}})
    };
    let emote = answer("> * <@eve:test> waves\n\nWho?");
    w.server.give_events("s0", "s1", HOME, &[event("$1", ALICE, answer(body)), event("$2", ALICE, emote)]);
    let made = w.up_to("s1").await;
    let quoted = |text: &str| Some(Quoted { text: text.into(), by: Author::Other });
    assert_eq!((made[0].text.as_str(), &made[0].quoted), ("Why?", &quoted("first line\nsecond line")));
    assert_eq!((made[1].text.as_str(), &made[1].quoted), ("Who?", &quoted("waves")));
    w.server.give_events("s1", "s2", GARDEN, &[event("$3", BOB, answer(body))]);
    let made = w.up_to("s2").await.split_off(2);
    assert_eq!((made[0].text.as_str(), &made[0].quoted), ("Why?", &None));
}

#[tokio::test]
async fn a_text_that_is_marked_as_forwarded_is_not_the_senders_own() {
    let w = world().await;
    let marked = json!({"msgtype": "m.text", "body": "a", "m.forwarded": {"sender": EVE}});
    w.server.give_events("s0", "s1", HOME, &[event("$1", ALICE, marked), said("$2", ALICE, "b")]);
    let forwarded: Vec<_> = w.up_to("s1").await.iter().map(|message| message.forwarded).collect();
    assert_eq!(forwarded, [true, false]);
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
    assert!(Matrix::start(MatrixParts { service: f.service(), data, key_limit: KEY_LIMIT }).is_none());
}

const UNPROVEN: &str = "I cannot tell which device a message comes from, and I only answer devices that you have \
                        verified. Please send it again.";

impl World {
    /// As if she had verified Kuang once, and Kuang had lost all its keys since.
    async fn has_verified(&self, who: &str) {
        let known = "INSERT INTO channel_state (channel, verified) VALUES ('matrix', json_array(?))
                     ON CONFLICT (channel) DO UPDATE SET verified = excluded.verified";
        sqlx::query(known).bind(who).execute(&self.f.store.pool).await.unwrap();
    }
}

#[tokio::test]
async fn plain_text_in_an_encrypted_room_is_no_message_of_an_owner_who_has_verified_kuang() {
    let mut w = quiet_with(|_| {}).await;
    w.server.is_encrypted(HOME);
    w.start().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    assert_eq!(w.texts().await, ["one"]);

    w.has_verified(ALICE).await;
    w.server.give_events("s1", "s2", HOME, &[said("$3", ALICE, "three")]);
    w.up_to("s2").await;
    assert_eq!(w.texts().await, ["one"]);
    let replies = w.replies().await;
    assert_eq!((replies.len(), replies[0].0.as_str()), (1, HOME));
    assert!(replies[0].1.contains("not the ones that you have verified"), "{replies:?}");
}

#[tokio::test]
async fn without_keys_of_its_own_kuang_sends_the_owner_to_the_page() {
    let mut w = quiet_with(|_| {}).await;
    w.server.confirm(Confirm::At("https://account.test/".into()));
    w.server.is_encrypted(HOME);
    w.has_verified(ALICE).await;
    w.begin();
    w.eventually(async || w.matrix().confirm_at().is_some()).await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    let sentence = "I have no keys of my own with which I could tell your devices apart, so I do not answer. The page \
                    Connections says what is wrong.";
    assert_eq!((w.texts().await, w.replies().await), (vec![], vec![owned((HOME, sentence))]));
}

const OPEN: &str = "I only answer you in encrypted rooms since you have verified me. Please write to me in one.";

/// Whoever runs the homeserver, or has her password, can write there in her name.
#[tokio::test]
async fn an_owner_who_has_verified_kuang_is_not_answered_in_a_room_without_encryption() {
    let w = world().await;
    let mention = |text: &str| json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}});
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "before it")]);
    w.up_to("s1").await;
    w.has_verified(ALICE).await;
    let garden = [event("$2", ALICE, mention("/allow 1")), event("$3", BOB, mention("a guest"))];
    let garden = [&garden[..], &[event("$4", ALICE_AT_WORK, mention("never verified"))]].concat();
    w.server.give_events("s1", "s2", GARDEN, &garden);
    w.server.give_events("s2", "s3", HOME, &[said("$5", ALICE, "/stop"), said("$6", ALICE, "once more")]);
    w.up_to("s3").await;
    assert_eq!(w.texts().await, ["before it", "a guest", "never verified"]);
    assert_eq!(w.replies().await, [owned((GARDEN, OPEN)), owned((HOME, OPEN))]);
    let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM received WHERE content LIKE '%once more%'")
        .fetch_one(&w.f.store.pool)
        .await
        .unwrap();
    assert_eq!(kept, 0);
}

/// The room is only left out if nothing at all can be said of it.
#[tokio::test]
async fn a_message_is_declined_if_the_homeserver_does_not_give_the_keys_of_its_sender() {
    let w = world().await;
    let mut alice = Keys::new(HOME, ALICE);
    alice.reach(&w).await;
    w.has_verified(ALICE).await;
    w.server.fail("keys/query", 1_000, 403, json!({"errcode": "M_FORBIDDEN", "error": "x"}));
    let lines = [alice.says("$1", "one"), said("$2", ALICE, "two")];
    w.server.give_events("s0", "s1", HOME, &lines);
    w.up_to("s1").await;
    assert_eq!(w.texts().await, [""; 0]);
    assert_eq!(w.replies().await, [owned((HOME, UNPROVEN)), owned((HOME, OPEN))]);
}

fn reaction(id: &str, sender: &str, to: &str, emoji: &str) -> serde_json::Value {
    let content = json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": to, "key": emoji}});
    let mut made = event(id, sender, content);
    made["type"] = "m.reaction".into();
    made
}

/// As the rooms of today have it, and as the older ones do.
fn redaction(id: &str, sender: &str, of: &str, is_old: bool) -> serde_json::Value {
    let mut made = event(id, sender, if is_old { json!({}) } else { json!({"redacts": of}) });
    made["type"] = "m.room.redaction".into();
    made["redacts"] = of.into();
    made
}

impl World {
    /// Sends one message to the room and gives its event.
    async fn has_sent(&self, room: &'static str, kind: ChatKind) -> String {
        let known = "INSERT INTO outbox (chat_id, kind, content, state, created_at)
                     SELECT id, 'reply', '{}', 'sending', '2027-01-01T00:00:00Z' FROM chats WHERE address = ? RETURNING id";
        let parcel: i64 = sqlx::query_scalar(known).bind(room).fetch_one(&self.f.store.pool).await.unwrap();
        let key = format!("kuang-{parcel}-0");
        let sent = self.matrix().send(&chat(room, kind), &key, Part::Text("Moss.")).await.unwrap().unwrap();
        assert!(self.f.store.store.sent_part(parcel, Some(&sent)).await.unwrap());
        // Or a reaction at anything could be at what is on its way.
        assert!(self.f.store.store.sent(parcel).await.unwrap());
        sent
    }

    async fn reactions(&self) -> Vec<(String, String, Reaction)> {
        let saved = self.saved().await.into_iter();
        saved.filter_map(|arrived| Some((arrived.event, arrived.sender, arrived.reaction?))).collect()
    }
}

#[tokio::test]
async fn thumbs_and_their_removal_are_saved_and_nothing_else_that_reacts() {
    let w = world().await;
    let mention = |text: &str| json!({"msgtype": "m.text", "body": text, "m.mentions": {"user_ids": [KUANG]}});
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "Hello")]);
    w.server.give_events("s1", "s2", GARDEN, &[event("$2", ALICE, mention("Hello"))]);
    w.up_to("s2").await;
    let (home, garden) = (w.has_sent(HOME, ChatKind::Owner).await, w.has_sent(GARDEN, ChatKind::Group).await);
    let mut empty = reaction("$14", ALICE, &home, "👍");
    empty["content"] = json!({});
    w.server.give_events(
        "s2",
        "s3",
        HOME,
        &[
            reaction("$3", ALICE, &home, "👍"),
            reaction("$4", ALICE, &home, "👎🏽"),
            reaction("$5", ALICE, &home, "👍\u{fe0f}"),
            reaction("$6", ALICE, &home, "👍\u{fe0e}"),
            redaction("$7", ALICE, "$3", false),
            redaction("$8", ALICE, "$4", true),
            reaction("$9", ALICE, &home, "🎉"),
            reaction("$10", ALICE, &home, "+"),
            reaction("$11", ALICE, "$1", "👍"),
            reaction("$12", EVE, &home, "👍"),
            redaction("$13", ALICE, "$1", false),
            empty,
        ],
    );
    let garden_events = [reaction("$20", BOB, &garden, "👍"), reaction("$21", ALICE, &garden, "👍")];
    w.server.give_events("s3", "s4", GARDEN, &garden_events);
    w.up_to("s4").await;
    let given = |event: &str, to: &str, up| (event.to_owned(), ALICE.to_owned(), Reaction::Given { to: to.into(), up });
    let undone = |event: &str, of: &str| (event.to_owned(), ALICE.to_owned(), Reaction::Undone { event: of.into() });
    let expected = [
        given("$3", &home, true),
        given("$4", &home, false),
        given("$5", &home, true),
        given("$6", &home, true),
        undone("$7", "$3"),
        undone("$8", "$4"),
        given("$21", &garden, true),
    ];
    assert_eq!(w.reactions().await, expected);
    assert_eq!(w.saved().await.len(), 2 + expected.len());
}

/// Clients do not encrypt reactions, so there would be none otherwise.
#[tokio::test]
async fn of_an_owner_who_has_verified_kuang_only_a_thumb_counts_without_encryption() {
    let mut w = quiet_with(|_| {}).await;
    w.server.is_encrypted(HOME);
    w.start().await;
    w.server.give_events("s0", "s1", HOME, &[said("$1", ALICE, "one")]);
    w.up_to("s1").await;
    // Without a device of hers, the server of the test takes nothing encrypted.
    w.sql(
        "INSERT INTO outbox (chat_id, kind, content, state, created_at)
         SELECT id, 'reply', '{}', 'sending', '2027-01-01T00:00:00Z' FROM chats",
    )
    .await;
    assert!(w.f.store.store.sent_part(1, Some("$sent")).await.unwrap());
    w.server.give_events("s1", "s2", HOME, &[reaction("$2", ALICE, "$sent", "👍")]);
    w.up_to("s2").await;
    assert_eq!(w.reactions().await.len(), 1);

    w.has_verified(ALICE).await;
    let more = [reaction("$3", ALICE, "$sent", "👎"), redaction("$4", ALICE, "$2", false), said("$5", ALICE, "two")];
    w.server.give_events("s2", "s3", HOME, &more);
    w.up_to("s3").await;
    let given = |event: &str, up| (event.to_owned(), ALICE.to_owned(), Reaction::Given { to: "$sent".into(), up });
    let undone = ("$4".to_owned(), ALICE.to_owned(), Reaction::Undone { event: "$2".into() });
    assert_eq!(w.reactions().await, [given("$2", true), given("$3", false), undone]);
    let texts = w.texts().await;
    assert!(!texts.contains(&"two".to_owned()), "a message counts as little as before: {texts:?}");
}
