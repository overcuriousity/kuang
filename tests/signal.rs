//! Signal, with a stand-in for `signal-cli` that speaks its JSON-RPC over real pipes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kuang::channels::courier::Courier;
use kuang::channels::inbox::Inbox;
use kuang::channels::signal::{GROUP_LIMIT, START_LIMIT, Signal, SignalParts};
use kuang::channels::{
    Arrived, Author, Channel, ChannelName, ChannelParts, ChatKind, Media, MediaKind, Part, Quoted, Reaction, SendError,
    State,
};
use kuang::config::Settings;
use kuang::service::Service;
use kuang::store::Chat;
use serde_json::{Value, json};
use support::engine::{Fixture, engine_with, until};
use support::llm::Waits;
use support::model_server::Reply;
use support::sandbox::text;

const KUANG: &str = "+4915100000000";
const KUANG_ACI: &str = "00000000-0000-4000-8000-000000000000";
/// Listed by her number.
const ALICE: &str = "+4915111111111";
const ALICE_ACI: &str = "11111111-1111-4111-8111-111111111111";
/// Listed by her ACI.
const ALICE_AT_WORK: &str = "33333333-3333-4333-8333-333333333333";
const BOB: &str = "+4915122222222";
const BOB_ACI: &str = "22222222-2222-4222-8222-222222222222";
const EVE_ACI: &str = "66666666-6666-4666-8666-666666666666";
const GARDEN: &str = "Z2FyZGVu";
const SENT_AT: i64 = 1_798_000_000_123;

struct World {
    f: Fixture,
    service: Service,
    /// Where the stand-in finds what it is to do.
    dir: tempfile::TempDir,
    signal: Option<Arc<Signal>>,
    start_limit: Duration,
    group_limit: Duration,
}

fn configured(command: &Path) -> kuang::config::Signal {
    toml::from_str(&format!(
        "account = '{KUANG}'\ncommand = '{}'\nowners = ['{ALICE}', '{ALICE_AT_WORK}']\nguests = ['{BOB}']\n\
         groups = ['{GARDEN}']",
        command.display()
    ))
    .unwrap()
}

/// Before the program is started.
async fn quiet_with(change: impl FnOnce(&mut Settings)) -> World {
    let dir = tempfile::tempdir().unwrap();
    let program = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_signal_cli.py");
    symlink(program, dir.path().join("signal-cli")).unwrap();
    let f = engine_with(|s| {
        s.signal = Some(configured(&dir.path().join("signal-cli")));
        change(s);
    })
    .await;
    let world =
        World { service: f.service(), f, dir, signal: None, start_limit: START_LIMIT, group_limit: GROUP_LIMIT };
    world.write("numbers", &json!({KUANG: KUANG_ACI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    world
}

async fn quiet() -> World {
    quiet_with(|_| {}).await
}

async fn world() -> World {
    let mut world = quiet().await;
    world.start();
    world.connected().await;
    world
}

/// As the stand-in gives a message of this person.
fn envelope(aci: Option<&str>, number: Option<&str>, at: i64, data: Value) -> Value {
    let mut data = data;
    data["timestamp"] = at.into();
    json!({"source": number.or(aci), "sourceNumber": number, "sourceUuid": aci, "sourceName": "Some One",
           "sourceDevice": 1, "timestamp": at, "isUnidentifiedSender": true, "dataMessage": data})
}

fn alice(at: i64, data: Value) -> Value {
    envelope(Some(ALICE_ACI), Some(ALICE), at, data)
}

fn bob(at: i64, data: Value) -> Value {
    envelope(Some(BOB_ACI), Some(BOB), at, data)
}

fn garden() -> Value {
    json!({"groupId": GARDEN, "groupName": "Garden", "revision": 3, "type": "DELIVER"})
}

/// `signal-cli` knows the number of Kuang itself.
fn mention(aci: &str, start: usize) -> Value {
    let number = (aci == KUANG_ACI).then_some(KUANG);
    json!({"name": aci, "number": number, "uuid": aci, "start": start, "length": 1})
}

fn attachment(id: &str, mime: &str, name: Option<&str>) -> Value {
    json!({"contentType": mime, "filename": name, "id": id, "size": 5, "width": null, "height": null,
           "caption": null, "uploadTimestamp": 1, "isVoiceNote": false})
}

fn line(envelope: &Value) -> String {
    let params = json!({"subscription": 0, "result": {"envelope": envelope, "account": KUANG}});
    json!({"jsonrpc": "2.0", "method": "receive", "params": params}).to_string()
}

fn chat(address: &str, kind: ChatKind) -> Chat {
    Chat { id: 1, channel: ChannelName::Signal, address: address.into(), kind, thread: 1 }
}

fn alices() -> Chat {
    chat(&format!("user:{ALICE_ACI}"), ChatKind::Owner)
}

fn alive(pid: u64) -> bool {
    fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| !line.is_empty())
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
    fn start(&mut self) {
        self.signal = Signal::start(SignalParts {
            service: self.service.clone(),
            data: self.data(),
            exe: env!("CARGO_BIN_EXE_kuang").into(),
            start_limit: self.start_limit,
            group_limit: self.group_limit,
        });
        assert!(self.signal.is_some());
    }

    fn signal(&self) -> &Arc<Signal> {
        self.signal.as_ref().unwrap()
    }

    fn data(&self) -> PathBuf {
        self.f.place.workspace.parent().unwrap().to_owned()
    }

    fn attachments(&self) -> PathBuf {
        self.data().join("signal/attachments")
    }

    /// The names of what is there.
    fn kept(&self) -> Vec<String> {
        let entries = fs::read_dir(self.attachments()).unwrap().map(|entry| entry.unwrap().file_name());
        let mut names: Vec<String> = entries.map(|name| name.into_string().unwrap()).collect();
        names.sort();
        names
    }

    fn keep(&self, id: &str, bytes: &[u8]) {
        fs::create_dir_all(self.attachments()).unwrap();
        fs::write(self.attachments().join(id), bytes).unwrap();
    }

    fn write(&self, name: &str, content: &str) {
        fs::write(self.dir.path().join(name), content).unwrap();
    }

    fn add(&self, name: &str, line: &str) {
        let mut file = fs::OpenOptions::new().create(true).append(true).open(self.dir.path().join(name)).unwrap();
        file.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    fn say(&self, envelope: &Value) {
        self.add("say", &line(envelope));
    }

    fn answer(&self, answer: &Value) {
        self.add("answers", &answer.to_string());
    }

    fn log(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
        let whole = log.rfind('\n').map_or("", |end| &log[..end]);
        whole.lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    fn starts(&self) -> Vec<Value> {
        self.log().iter().filter_map(|entry| entry.get("start").cloned()).collect()
    }

    /// The parameters of each request for this method.
    fn asked(&self, method: &str) -> Vec<Value> {
        let requests = self.log().into_iter().filter(|entry| entry["request"]["method"] == method);
        requests.map(|entry| entry["request"]["params"].clone()).collect()
    }

    async fn state(&self, reached: impl Fn(&State) -> bool) -> State {
        let start = Instant::now();
        loop {
            let state = self.signal().state();
            if reached(&state) {
                return state;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "{state:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn connected(&self) {
        self.state(|state| matches!(state, State::Connected { .. })).await;
    }

    async fn hint(&self) -> String {
        match self.state(|state| !matches!(state, State::Connected { hint: None, .. } | State::Starting)).await {
            State::Connected { hint: Some(hint), .. } => hint,
            other => panic!("{other:?}"),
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

    async fn arrived(&self, count: usize) -> Vec<Arrived> {
        let start = Instant::now();
        loop {
            let saved = self.saved().await;
            if saved.len() >= count {
                return saved;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "only {saved:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// What was saved of these messages. One more comes after them, so that nothing is still on its way.
    async fn made_of(&self, envelopes: &[Value]) -> Vec<Arrived> {
        let before = self.saved().await.len();
        for envelope in envelopes {
            self.say(envelope);
        }
        let last = SENT_AT + 1_000_000 + i64::try_from(before).unwrap();
        self.say(&alice(last, json!({"message": "last"})));
        let start = Instant::now();
        loop {
            let mut saved = self.saved().await.split_off(before);
            if saved.last().is_some_and(|last| last.text == "last") {
                saved.pop();
                return saved;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "only {saved:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn chats(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT address, kind FROM chats ORDER BY id").fetch_all(&self.f.store.pool).await.unwrap()
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement).execute(&self.f.store.pool).await.unwrap();
    }

    async fn send(&self, chat: &Chat, key: &str, text: &str) -> Result<(), SendError> {
        self.signal().send(chat, key, Part::Text(text)).await.map(|_| ())
    }
}

#[tokio::test]
async fn a_direct_message_of_the_owner_is_saved() {
    let w = world().await;
    let made = w.made_of(&[alice(SENT_AT, json!({"message": "Hello 😀", "expiresInSeconds": 0}))]).await;
    let [message] = &made[..] else { panic!("{made:?}") };
    assert_eq!(message.event, format!("{ALICE_ACI}:{SENT_AT}"));
    assert_eq!(message.address, format!("user:{ALICE_ACI}"));
    assert_eq!((message.sender.as_str(), message.chat_name.as_str()), (ALICE, "Some One"));
    assert_eq!((message.kind, message.text.as_str()), (ChatKind::Owner, "Hello 😀"));
    assert_eq!((&message.quoted, message.forwarded, message.media.len()), (&None, false, 0));
    assert_eq!(message.sent_at.unix_timestamp_nanos(), i128::from(SENT_AT) * 1_000_000);

    // Without a wrapper, as it comes with `--receive-mode on-start`.
    let params = json!({"envelope": bob(SENT_AT, json!({"message": "Hi"})), "account": KUANG});
    w.add("say", &json!({"jsonrpc": "2.0", "method": "receive", "params": params}).to_string());
    let of_bob = &w.arrived(3).await[2];
    assert_eq!((of_bob.kind, of_bob.sender.as_str()), (ChatKind::Guest, BOB));
}

#[tokio::test]
async fn in_a_group_only_a_mention_counts_and_it_is_cut_out() {
    let w = world().await;
    let of_kuang_by_number = json!({"name": KUANG, "number": KUANG, "uuid": null, "start": 0, "length": 1});
    let made = w
        .made_of(&[
            bob(SENT_AT, json!({"message": "Nobody is meant.", "groupInfo": garden()})),
            bob(
                SENT_AT + 1,
                json!({"message": "😀 \u{fffc} what does \u{fffc} say?", "groupInfo": garden(),
                       "mentions": [mention(EVE_ACI, 15), mention(KUANG_ACI, 3)]}),
            ),
            alice(
                SENT_AT + 2,
                json!({"message": "\u{fffc} /tasks", "groupInfo": garden(),
                                      "mentions": [of_kuang_by_number]}),
            ),
            bob(
                SENT_AT + 3,
                json!({"message": "\u{fffc} you?", "groupInfo": garden(), "mentions": [mention(EVE_ACI, 0)]}),
            ),
            bob(
                SENT_AT + 4,
                json!({"message": "\u{fffc} there?", "mentions": [mention(KUANG_ACI, 0)],
                                    "groupInfo": {"groupId": "b3RoZXI=", "groupName": "Other", "type": "DELIVER"}}),
            ),
            // Places that the text does not have.
            bob(
                SENT_AT + 5,
                json!({"message": "Hm \u{fffc}", "groupInfo": garden(),
                                    "mentions": [mention(KUANG_ACI, 3), mention(EVE_ACI, 900),
                                                 {"uuid": EVE_ACI, "start": -4, "length": 9}]}),
            ),
        ])
        .await;
    let texts: Vec<_> = made.iter().map(|message| message.text.as_str()).collect();
    assert_eq!(texts, ["😀 what does @somebody say?", "/tasks", "Hm"]);
    for message in &made {
        assert_eq!((message.address.as_str(), message.kind), (&*format!("group:{GARDEN}"), ChatKind::Group));
        assert_eq!(message.chat_name, "Garden");
    }
}

#[tokio::test]
async fn nobody_in_a_list_gets_nothing_and_leaves_nothing() {
    let w = world().await;
    // Once everybody in the lists is known, a stranger is one at once.
    w.made_of(&[bob(SENT_AT - 1, json!({"message": "Hi"}))]).await;
    let before = w.log().len();
    w.keep("eve.jpg", b"image");
    w.keep("group.jpg", b"image");
    w.keep("mine.jpg", b"image");
    let image = |id: &str| json!([attachment(id, "image/jpeg", None)]);
    let made = w
        .made_of(&[
            envelope(Some(EVE_ACI), None, SENT_AT, json!({"message": "Hi", "attachments": image("eve.jpg")})),
            bob(SENT_AT, json!({"message": "x", "groupInfo": garden(), "attachments": image("group.jpg")})),
            alice(SENT_AT, json!({"message": null, "attachments": image("mine.jpg")})),
        ])
        .await;
    assert_eq!(made.len(), 1);
    assert_eq!(w.log().len(), before);
    let left: Vec<_> = fs::read_dir(w.attachments()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(left, ["mine.jpg"]);
}

#[tokio::test]
async fn what_is_no_new_message_is_passed_over() {
    let w = world().await;
    let head = |kind: &str, content: Value| {
        let mut head = alice(SENT_AT, json!({}));
        head.as_object_mut().unwrap().remove("dataMessage");
        head[kind] = content;
        head
    };
    let data = |data: Value| alice(SENT_AT, data);
    let made = w
        .made_of(&[
            head("syncMessage", json!({"sentMessage": {"destination": ALICE, "timestamp": 1, "message": "synced"}})),
            head("storyMessage", json!({"allowsReplies": true, "textAttachment": {"text": "story"}})),
            head(
                "editMessage",
                json!({"targetSentTimestamp": 1, "dataMessage": {"timestamp": 2, "message": "edited"}}),
            ),
            head("receiptMessage", json!({"when": 1, "isRead": true, "timestamps": [1]})),
            head("typingMessage", json!({"action": "STARTED", "timestamp": 1})),
            head("callMessage", json!({"offerMessage": {"id": 1, "type": "AUDIO_CALL"}})),
            data(json!({"message": null, "reaction": {"emoji": "👍", "targetSentTimestamp": 1, "isRemove": false}})),
            data(json!({"message": "👍", "reaction": {"emoji": "👍", "targetSentTimestamp": 1, "isRemove": false}})),
            data(json!({"message": null, "expiresInSeconds": 60, "isExpirationUpdate": true})),
            data(json!({"message": "To a story.", "storyContext": {"authorUuid": KUANG_ACI, "sentTimestamp": 1}})),
            data(json!({"message": null, "remoteDelete": {"timestamp": 1}})),
            data(json!({"message": null, "sticker": {"packId": "a", "stickerId": 1}})),
            data(json!({"message": null, "groupInfo": {"groupId": GARDEN, "type": "UPDATE"}})),
            data(json!({"message": "  "})),
            envelope(None, None, SENT_AT, json!({"message": "from nobody"})),
        ])
        .await;
    assert_eq!(made, []);
    w.add("say", "this is no JSON");
    w.add("say", r#"{"jsonrpc":"2.0","method":"receive","params":{"envelope":7}}"#);
    w.add("say", r#"{"jsonrpc":"2.0","method":"callEvent","params":{}}"#);
    assert_eq!(w.made_of(&[alice(SENT_AT, json!({"message": "real"}))]).await.len(), 1);
    assert_eq!(w.starts().len(), 1);
}

#[tokio::test]
async fn a_quote_says_whose_words_it_has() {
    let w = world().await;
    let quote = |aci: &str, text: &str| json!({"id": 1, "author": aci, "authorNumber": null, "authorUuid": aci, "text": text, "attachments": []});
    let direct = |at: i64, quote: Value| alice(at, json!({"message": "Why?", "quote": quote}));
    let mut from_group = quote(EVE_ACI, "A secret of Eve.");
    from_group["groupId"] = GARDEN.into();
    let mut with_mention = quote(ALICE_ACI, "Ask \u{fffc}.");
    with_mention["mentions"] = json!([mention(EVE_ACI, 4)]);
    let made = w
        .made_of(&[
            direct(SENT_AT, quote(KUANG_ACI, "I think so.")),
            direct(SENT_AT + 1, with_mention),
            direct(SENT_AT + 2, quote(ALICE_AT_WORK, "From my other phone.")),
            direct(SENT_AT + 3, from_group),
            direct(SENT_AT + 4, quote(KUANG_ACI, "")),
        ])
        .await;
    let quoted: Vec<_> = made.iter().map(|message| message.quoted.clone()).collect();
    let of = |text: &str, by| Some(Quoted { text: text.into(), by });
    let expected = [
        of("I think so.", Author::Kuang),
        of("Ask @somebody.", Author::User),
        of("From my other phone.", Author::User),
        of("A secret of Eve.", Author::Other),
        None,
    ];
    assert_eq!(quoted, expected);

    let in_group = |at: i64, quote: Value| {
        bob(
            at,
            json!({"message": "\u{fffc} why?", "groupInfo": garden(), "mentions": [mention(KUANG_ACI, 0)],
                       "quote": quote}),
        )
    };
    let made = w
        .made_of(&[
            in_group(SENT_AT, quote(KUANG_ACI, "I think so.")),
            in_group(SENT_AT + 1, quote(BOB_ACI, "Mine.")),
            in_group(SENT_AT + 2, quote(ALICE_ACI, "Of the owner.")),
        ])
        .await;
    let quoted: Vec<_> = made.iter().map(|message| message.quoted.clone()).collect();
    assert_eq!(quoted, [of("I think so.", Author::Kuang), of("Mine.", Author::User), None]);
}

#[tokio::test]
async fn attachments_are_read_from_their_folder_and_nothing_else_is() {
    let w = world().await;
    let mut voice = attachment("v1.aac", "audio/aac", None);
    voice["isVoiceNote"] = true.into();
    let made = w
        .made_of(&[alice(
            SENT_AT,
            json!({"message": null, "attachments": [
                attachment("a1.pdf", "application/pdf", Some("plan.pdf")), attachment("b2.png", "image/png", None),
                voice, attachment("c3.mp3", "audio/mpeg", Some("song.mp3")),
                attachment("d4.txt", "text/x-signal-plain", None), attachment("e5", "application/zip", None)]}),
        )])
        .await;
    let media = &made[0].media;
    let known: Vec<_> = media.iter().map(|m| (m.kind, m.name.as_str(), m.mime.as_str())).collect();
    let expected = [
        (MediaKind::File, "plan.pdf", "application/pdf"),
        (MediaKind::Image, "image.png", "image/png"),
        (MediaKind::Voice, "voice.aac", "audio/aac"),
        (MediaKind::File, "song.mp3", "audio/mpeg"),
        (MediaKind::File, "file", "application/zip"),
    ];
    assert_eq!(known, expected);
    assert_eq!((media[0].bytes, media[0].seconds), (5, None));

    w.keep("a1.pdf", b"%PDF-");
    assert_eq!(w.signal().fetch(&media[0], 5).await.unwrap(), b"%PDF-");
    assert!(matches!(w.signal().fetch(&media[0], 4).await, Err(SendError::Never(_))));
    // It was not downloaded, and nobody tries that again.
    assert!(matches!(w.signal().fetch(&media[1], 5).await, Err(SendError::Never(_))));

    fs::write(w.data().join("signal/secret"), "key").unwrap();
    symlink(w.data().join("signal/secret"), w.attachments().join("link")).unwrap();
    fs::create_dir(w.attachments().join("folder")).unwrap();
    for id in ["../secret", "/etc/passwd", "..", ".", "", "link", "folder", "a/../a1.pdf", "a\0b"] {
        let media = Media { source: json!({"id": id}), ..media[0].clone() };
        let refused = w.signal().fetch(&media, 100).await;
        assert!(matches!(refused, Err(SendError::Never(_))), "{id:?}: {refused:?}");
    }
    let nothing = Media { source: json!({}), ..media[0].clone() };
    assert!(matches!(w.signal().fetch(&nothing, 100).await, Err(SendError::Never(_))));
}

#[tokio::test]
async fn whoever_hides_the_number_is_found_by_the_directory() {
    let w = world().await;
    let asked: BTreeSet<_> = w.asked("getUserStatus")[0]["recipient"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(asked, BTreeSet::from([KUANG, ALICE, BOB].map(str::to_owned)));
    let hidden = |at: i64| envelope(Some(ALICE_ACI), None, at, json!({"message": "It is me."}));
    let made = w
        .made_of(&[hidden(SENT_AT), envelope(Some(ALICE_AT_WORK), None, SENT_AT, json!({"message": "Me too."}))])
        .await;
    let known: Vec<_> = made.iter().map(|m| (m.sender.as_str(), m.kind)).collect();
    assert_eq!(known, [(ALICE, ChatKind::Owner), (ALICE_AT_WORK, ChatKind::Owner)]);
    // Nothing is taken from the server before it is known who is who.
    let methods: Vec<_> =
        w.log().iter().filter_map(|entry| Some(entry["request"]["method"].as_str()?.to_owned())).collect();
    assert_eq!(methods, ["version", "getUserStatus", "subscribeReceive"]);
}

#[tokio::test]
async fn a_chat_keeps_its_address_when_a_number_appears_and_one_by_number_is_found_again() {
    let mut w = quiet().await;
    // Nobody can be found by the number.
    w.write("numbers", &json!({KUANG: KUANG_ACI}).to_string());
    w.start();
    w.connected().await;
    w.say(&envelope(None, Some(BOB), SENT_AT, json!({"message": "one"})));
    w.arrived(1).await;
    assert_eq!(w.chats().await, [(format!("user:{BOB}"), "guest".to_owned())]);
    w.say(&bob(SENT_AT + 1, json!({"message": "two"})));
    w.arrived(2).await;
    assert_eq!(w.chats().await, [(format!("user:{BOB_ACI}"), "guest".to_owned())]);
    w.say(&envelope(Some(ALICE_AT_WORK), None, SENT_AT, json!({"message": "three"})));
    w.say(&envelope(Some(ALICE_AT_WORK), Some("+4915133333333"), SENT_AT + 1, json!({"message": "four"})));
    w.arrived(4).await;
    assert_eq!(w.chats().await.len(), 2);
}

#[tokio::test]
async fn texts_files_and_signs_go_out_as_signal_cli_wants_them() {
    let w = world().await;
    let parts = w.signal().parts("**Hi** 😀 `x`");
    assert_eq!(parts.len(), 1);
    w.send(&alices(), "kuang-1-0", &parts[0]).await.unwrap();
    let group = chat(&format!("group:{GARDEN}"), ChatKind::Group);
    w.send(&group, "kuang-2-0", "plain").await.unwrap();
    let file = |bytes: &'static [u8], caption: &'static str| Part::File {
        name: "a b;,ü.txt",
        mime: "text/plain; charset=utf-8",
        bytes,
        caption,
    };
    w.signal().send(&alices(), "kuang-3-0", file(b"hello", "*Look*")).await.unwrap();
    w.signal().send(&alices(), "kuang-4-0", file(b"hello", "")).await.unwrap();
    assert!(never(w.signal().send(&alices(), "kuang-5-0", file(b"", "")).await).contains("empty"));
    let data = "data:text/plain;filename=a%20b%3B%2C%C3%BC%2Etxt;base64,aGVsbG8=";
    let expected = [
        json!({"recipient": [ALICE_ACI], "message": "Hi 😀 x", "textStyle": ["0:2:BOLD", "6:1:MONOSPACE"]}),
        json!({"groupId": GARDEN, "message": "plain"}),
        json!({"recipient": [ALICE_ACI], "message": "Look", "textStyle": ["0:4:ITALIC"], "attachment": [data]}),
        json!({"recipient": [ALICE_ACI], "attachment": [data]}),
    ];
    assert_eq!(w.asked("send"), expected);

    w.signal().typing(&alices(), true).await;
    w.signal().typing(&group, false).await;
    let expected = [json!({"recipient": [ALICE_ACI]}), json!({"groupId": GARDEN, "stop": true})];
    assert_eq!(w.asked("sendTyping"), expected);
    w.signal().read(&group, &format!("{BOB_ACI}:{SENT_AT}"), BOB).await;
    let receipt = json!({"recipient": BOB_ACI, "targetTimestamp": SENT_AT, "type": "read"});
    assert_eq!(w.asked("sendReceipt"), [receipt]);
}

fn refusal(code: i32, message: &str, results: &[Value]) -> Value {
    let data = (!results.is_empty()).then(|| json!({"response": {"timestamp": 1, "results": results}}));
    json!({"method": "send", "error": {"code": code, "message": message, "data": data}})
}

fn failure(kind: &str) -> Value {
    json!({"recipientAddress": {"uuid": ALICE_ACI, "number": ALICE, "username": null}, "type": kind})
}

#[tokio::test]
async fn it_is_known_what_may_work_later_and_what_never_will() {
    let w = world().await;
    let failed = "Failed to send message";
    let mut limited = failure("RATE_LIMIT_FAILURE");
    limited["retryAfterSeconds"] = 90.into();
    let mut proof = limited.clone();
    proof["token"] = "a-token".into();

    let mut number = 0;
    let mut outcome = async |answer: Value| {
        w.answer(&answer);
        number += 1;
        w.send(&alices(), &format!("kuang-{number}-0"), "x").await
    };
    assert!(
        outcome(refusal(-1, failed, &[failure("UNREGISTERED_FAILURE")]))
            .await
            .is_err_and(|e| never(Err::<(), _>(e)).contains("no longer"))
    );
    let reason = never(outcome(refusal(-1, &format!("The user {ALICE} is not registered."), &[])).await);
    assert!(reason.contains("no longer") && !reason.contains(ALICE), "{reason}");
    let reason = never(
        outcome(refusal(-4, "Failed to send message due to untrusted identities", &[failure("IDENTITY_FAILURE")]))
            .await,
    );
    let command = format!("--config {} -a {KUANG} trust", w.data().join("signal").display());
    assert!(
        reason.contains(&command) && reason.contains(ALICE_ACI) && reason.contains("trust_new_identities"),
        "{reason}"
    );
    let of_bob = json!({"recipientAddress": {"uuid": BOB_ACI, "number": BOB}, "type": "IDENTITY_FAILURE"});
    w.answer(&refusal(-4, "Failed to send message due to untrusted identities", &[of_bob]));
    let group = chat(&format!("group:{GARDEN}"), ChatKind::Group);
    let reason = never(w.send(&group, "kuang-100-0", "x").await);
    assert!(reason.starts_with(BOB_ACI) && reason.contains(&format!("SAFETY_NUMBER {BOB_ACI}`")), "{reason}");
    assert!(!reason.contains(GARDEN), "{reason}");
    w.answer(&refusal(-4, "Failed to send message due to untrusted identities", &[]));
    let reason = never(w.send(&group, "kuang-101-0", "x").await);
    assert!(reason.contains("listIdentities`") && !reason.contains(GARDEN), "{reason}");
    for message in [
        "Group not found: x",
        "User is not a member in group: x (y)",
        "User is not allowed to send message to group: x (y)",
    ] {
        never(outcome(refusal(-1, message, &[])).await);
    }
    never(outcome(refusal(-32601, "Method not implemented", &[])).await);
    never(outcome(refusal(-32603, "Failed to send message: x (AttachmentInvalidException)", &[])).await);

    let (after, _) =
        later(outcome(refusal(-5, "Failed to send message due to rate limiting", &[limited.clone()])).await);
    assert_eq!(after, Some(Duration::from_secs(90)));
    let (after, _) = later(outcome(refusal(-5, "Failed to send message due to rate limiting", &[])).await);
    assert_eq!(after, None);
    let (after, reason) = later(outcome(refusal(-5, "Failed to send message due to rate limiting", &[proof])).await);
    assert_eq!(after, Some(Duration::from_secs(90)));
    assert!(reason.contains("submitRateLimitChallenge --challenge a-token"), "{reason}");
    later(outcome(refusal(-1, failed, &[failure("INVALID_PRE_KEY_FAILURE")])).await);
    // Of a group, some may be reached another time.
    let (after, _) = later(outcome(refusal(-1, failed, &[failure("UNREGISTERED_FAILURE"), limited])).await);
    assert_eq!(after, Some(Duration::from_secs(90)));

    assert!(matches!(w.signal().state(), State::Connected { .. }));
    let (after, _) = later(outcome(refusal(-1, failed, &[failure("NETWORK_FAILURE")])).await);
    assert_eq!(after, None);
    assert!(matches!(w.signal().state(), State::Failing(_)));
    later(outcome(refusal(-3, "x", &[])).await);
    later(outcome(refusal(-32603, "Failed to send message: x (IOException)", &[])).await);
    // One of a group has got it.
    let some = json!({"timestamp": 1, "results": [failure("NETWORK_FAILURE"), failure("SUCCESS")]});
    outcome(json!({"method": "send", "result": some})).await.unwrap();
    assert!(matches!(w.signal().state(), State::Connected { .. }));
}

#[tokio::test]
async fn an_answer_that_comes_after_it_was_given_up_still_counts() {
    let w = world().await;
    let sent = json!({"timestamp": 1, "results": [failure("SUCCESS")]});
    w.answer(&json!({"method": "send", "after": 0.6, "result": sent}));
    let chat = alices();
    let given_up = tokio::time::timeout(Duration::from_millis(200), w.send(&chat, "kuang-1-0", "x")).await;
    assert!(given_up.is_err());
    // The second attempt waits for the answer to the first, and nothing goes twice.
    w.send(&chat, "kuang-1-0", "x").await.unwrap();
    assert_eq!(w.asked("send").len(), 1);

    w.answer(&json!({"method": "send", "after": 0.3, "result": sent}));
    _ = tokio::time::timeout(Duration::from_millis(100), w.send(&chat, "kuang-2-0", "y")).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    w.send(&chat, "kuang-2-0", "y").await.unwrap();
    assert_eq!(w.asked("send").len(), 2);

    // A courtesy that was given up leaves nothing behind either.
    w.answer(&json!({"method": "sendTyping", "after": 0.2, "result": {}}));
    _ = tokio::time::timeout(Duration::from_millis(50), w.signal().typing(&chat, true)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    w.send(&chat, "kuang-3-0", "z").await.unwrap();
    assert_eq!(w.starts().len(), 1);
}

#[tokio::test]
async fn a_program_that_ends_is_started_again() {
    let w = world().await;
    w.answer(&json!({"method": "send", "exit": 3}));
    let ended = Instant::now();
    let (after, _) = later(w.send(&alices(), "kuang-1-0", "x").await);
    assert_eq!(after, None);
    w.failing().await;
    later(w.send(&alices(), "kuang-1-0", "x").await);
    w.connected().await;
    assert!(ended.elapsed() >= Duration::from_millis(900), "{:?}", ended.elapsed());
    w.send(&alices(), "kuang-1-0", "x").await.unwrap();
    assert_eq!((w.starts().len(), w.asked("send").len()), (2, 2));
    // Who is who is still known.
    assert_eq!(w.asked("getUserStatus").len(), 1);

    let whole = line(&alice(SENT_AT, json!({"message": "Cut in the middle."})));
    w.add("say", &format!("!half {}", &whole[..whole.len() / 2]));
    until(|| w.starts().len() == 3).await;
    let made = w.made_of(&[alice(SENT_AT, json!({"message": "Whole."}))]).await;
    assert_eq!(made.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(), ["Whole."]);
}

#[tokio::test]
async fn what_keeps_it_from_starting_is_said_in_a_sentence() {
    let mut w = quiet_with(|s| s.signal = Some(configured(Path::new("/no/such/signal-cli")))).await;
    w.start();
    let sentence = w.failing().await;
    assert!(sentence.contains("app.signal.command") && sentence.contains("0.14.9 or later"), "{sentence}");
    later(w.send(&alices(), "kuang-1-0", "x").await);
    // Nothing else is hurt.
    w.f.server.reply(Reply::Text("Hello.".into()));
    assert_eq!(w.f.ask("Hi").await.error, None);

    for (mode, expected) in [
        (format!("exit 1 User {KUANG} is not registered."), "register"),
        ("exit 1 java.lang.UnsupportedClassVersionError: org/asamk/signal/Main".to_owned(), "Java 25"),
        ("exit 1 ERROR: JAVA_HOME is not set and no 'java' command could be found in your PATH.".to_owned(), "Java 25"),
        ("exit 3 something else".to_owned(), "code 3"),
        ("version 0.14.8".to_owned(), "signal-cli 0.14.8 is too old; install version 0.14.9 or later"),
    ] {
        let mut w = quiet().await;
        w.write("mode", &mode);
        w.start();
        let sentence = w.failing().await;
        assert!(sentence.contains(expected), "{mode}: {sentence}");
        assert_eq!(w.asked("subscribeReceive").len(), 0);
        w.write("mode", "");
        w.connected().await;
    }
}

#[tokio::test]
async fn a_program_that_hangs_at_the_start_is_killed_and_started_again() {
    let mut w = quiet().await;
    w.start_limit = Duration::from_millis(1500);
    w.write("mode", "hang");
    w.start();
    let sentence = w.failing().await;
    assert!(sentence.contains("does not answer"), "{sentence}");
    let first = w.starts()[0]["pid"].as_u64().unwrap();
    w.write("mode", "");
    w.connected().await;
    assert!(!alive(first));
}

#[tokio::test]
async fn a_directory_that_does_not_answer_holds_nothing_up_for_good() {
    let mut w = quiet().await;
    let refused = json!({"code": -5, "message": "Rate limited"});
    w.answer(&json!({"method": "getUserStatus", "error": refused}));
    w.start();
    w.connected().await;
    // By her number she is known all the same, and Kuang by its own.
    let own = json!([{"name": KUANG, "number": KUANG, "uuid": KUANG_ACI, "start": 0, "length": 1}]);
    let made = w
        .made_of(&[
            alice(SENT_AT, json!({"message": "Hi"})),
            alice(SENT_AT + 1, json!({"message": "\u{fffc} hi", "groupInfo": garden(), "mentions": own})),
        ])
        .await;
    assert_eq!(made.len(), 2);

    let mut w = quiet().await;
    w.answer(&json!({"method": "getUserStatus", "error": {"code": -3, "message": "No network"}}));
    w.start();
    w.connected().await;
    assert_eq!(w.asked("getUserStatus").len(), 2);
}

#[tokio::test]
async fn what_the_store_refuses_is_tried_again_before_the_next_line_is_read() {
    let w = world().await;
    w.sql("CREATE TRIGGER full BEFORE INSERT ON received BEGIN SELECT RAISE(ABORT, 'full'); END").await;
    for n in 0..3 {
        w.say(&alice(SENT_AT + n, json!({"message": format!("{n}")})));
    }
    let sentence = w.failing().await;
    assert!(sentence.contains("saved"), "{sentence}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(w.saved().await, []);
    w.sql("DROP TRIGGER full").await;
    let texts: Vec<_> = w.arrived(3).await.into_iter().map(|m| m.text).collect();
    assert_eq!(texts, ["0", "1", "2"]);
    w.connected().await;
    assert_eq!(w.starts().len(), 1);
}

#[tokio::test]
async fn at_a_shutdown_what_is_under_way_is_still_saved() {
    let w = world().await;
    let last: String = (0..50).map(|n| line(&alice(SENT_AT + n, json!({"message": "last"}))) + "\n").collect();
    w.write("last", &last);
    w.signal().shutdown().await;
    assert_eq!(w.saved().await.len(), 50);
    assert!(w.log().last().unwrap()["end"].as_bool().unwrap());
    let pid = w.starts()[0]["pid"].as_u64().unwrap();
    assert!(!alive(pid));
    later(w.send(&alices(), "kuang-1-0", "x").await);
}

#[tokio::test]
async fn a_changed_key_is_said_until_the_person_can_be_read_again() {
    let mut w = quiet_with(|_| {}).await;
    w.start();
    w.connected().await;
    let mut unread = alice(SENT_AT, json!({}));
    unread.as_object_mut().unwrap().remove("dataMessage");
    let params = json!({"subscription": 0, "result": {"envelope": unread, "account": KUANG,
        "exception": {"message": "x", "type": "UntrustedIdentityException"}}});
    let line = json!({"jsonrpc": "2.0", "method": "receive", "params": params}).to_string();
    // Of somebody who is in no list, it is nothing to the owner.
    w.add("say", &line.replace(ALICE_ACI, EVE_ACI).replace(ALICE, "+4915166666666"));
    w.made_of(&[]).await;
    assert!(matches!(w.signal().state(), State::Connected { .. }));
    w.add("say", &line);
    let sentence = w.failing().await;
    let command = format!(
        "`{} --config {} -a {KUANG} trust -v SAFETY_NUMBER {ALICE_ACI}`",
        w.dir.path().join("signal-cli").display(),
        w.data().join("signal").display()
    );
    assert!(sentence.starts_with(ALICE_ACI) && sentence.contains(&command), "{sentence}");
    w.made_of(&[]).await;
    w.connected().await;
}

#[tokio::test]
async fn who_can_read_goes_by_the_lists_of_now() {
    let w = world().await;
    let mut messages = vec![
        alice(SENT_AT, json!({"message": "a"})),
        bob(SENT_AT, json!({"message": "b"})),
        bob(SENT_AT + 1, json!({"message": "\u{fffc} c", "groupInfo": garden(), "mentions": [mention(KUANG_ACI, 0)]})),
    ];
    messages.push(envelope(Some(ALICE_AT_WORK), None, SENT_AT, json!({"message": "d"})));
    w.made_of(&messages).await;
    let mut readers = Vec::new();
    for id in 1..=4 {
        let chat = w.f.store.store.chat(id).await.unwrap();
        readers.push(w.signal().readers(&chat).await.unwrap());
    }
    assert_eq!(readers, [ChatKind::Owner, ChatKind::Guest, ChatKind::Group, ChatKind::Owner]);
    for chat in [chat("group:b3RoZXI=", ChatKind::Group), Chat { id: 99, ..alices() }] {
        assert!(matches!(w.signal().readers(&chat).await, Err(SendError::Never(_))));
    }
}

#[tokio::test]
async fn a_question_is_answered_from_end_to_end() {
    let w = world().await;
    w.service.resume().await.unwrap();
    let parts = ChannelParts { service: w.service.clone(), channels: vec![w.signal().clone()] };
    let (inbox, courier) = (Inbox::start(parts.clone()), Courier::start(parts));
    w.f.server.reply(Reply::Text("**Four.**".into()));
    w.say(&alice(SENT_AT, json!({"message": "What is two and two?"})));
    until(|| w.asked("send").len() == 1).await;
    let sent = json!({"recipient": [ALICE_ACI], "message": "Four.", "textStyle": ["0:5:BOLD"]});
    assert_eq!(w.asked("send"), [sent]);
    assert_eq!(w.asked("sendReceipt")[0]["recipient"], ALICE_ACI);
    tokio::join!(inbox.shutdown(), courier.shutdown());
}

#[tokio::test]
async fn what_has_come_with_a_message_goes_once_that_is_dealt_with() {
    let w = world().await;
    w.service.resume().await.unwrap();
    let parts = ChannelParts { service: w.service.clone(), channels: vec![w.signal().clone()] };
    let ids = ["moss.txt", "long.txt", "guest.txt", "photo.png", "twice.txt", "spoken.aac"];
    ids.iter().for_each(|id| w.keep(id, b"Moss."));
    let mut voice = attachment("spoken.aac", "audio/aac", None);
    voice["isVoiceNote"] = true.into();
    let text = |id: &str| attachment(id, "text/plain", Some(id));
    let long = attachment("long.txt", "text/x-signal-plain", None);
    w.made_of(&[
        alice(SENT_AT, json!({"message": "Look.", "attachments": [text("moss.txt"), text("twice.txt"), long]})),
        // Declined, and no longer an image than its sender says.
        bob(SENT_AT, json!({"message": null, "attachments": [text("guest.txt")]})),
        bob(SENT_AT + 1, json!({"message": null, "attachments": [attachment("photo.png", "image/png", None)]})),
        bob(SENT_AT + 2, json!({"message": null, "attachments": [voice]})),
    ])
    .await;
    // The text of a long message is in the message.
    assert_eq!(w.kept(), ["guest.txt", "moss.txt", "photo.png", "spoken.aac", "twice.txt"]);
    // Some clients pass on a file under the same id, and this message is not dealt with yet.
    let again = Arrived {
        event: "again".into(),
        media: vec![w.saved().await[0].media[1].clone()],
        ..w.saved().await[0].clone()
    };
    w.service.arrived(ChannelName::Signal, vec![again], None).await.unwrap();
    w.sql("UPDATE received SET next_at = '2999-01-01T00:00:00Z' WHERE event = 'again'").await;
    (0..5).for_each(|_| w.f.server.reply(Reply::Text("Moss.".into())));
    let inbox = Inbox::start(parts);
    until(|| w.kept() == ["twice.txt"]).await;
    w.sql("UPDATE received SET next_at = NULL").await;
    w.say(&bob(SENT_AT + 3, json!({"message": "Thank you."})));
    until(|| w.kept().is_empty()).await;
    inbox.shutdown().await;
}

/// A kill can come before a file is deleted, and `signal-cli` gives some files that Kuang does not know of.
#[tokio::test]
async fn old_files_that_no_message_waits_for_go_at_a_start() {
    let mut w = with_a_pni().await;
    w.answer(&json!({"method": "getUserStatus", "silent": true}));
    let file = |id: &str| json!([attachment(id, "text/plain", Some(id))]);
    w.say(&hidden(SENT_AT, json!({"message": "one", "attachments": file("held.txt")})));
    until(|| w.asked("getUserStatus").len() == 2).await;
    w.say(&bob(SENT_AT, json!({"message": "two", "attachments": file("waits.txt")})));
    w.arrived(1).await;
    w.signal().shutdown().await;
    for id in ["held.txt", "waits.txt", "old.txt", "young.txt"] {
        w.keep(id, b"Moss.");
        let age = Duration::from_secs(if id == "young.txt" { 23 } else { 25 } * 60 * 60);
        let file = fs::OpenOptions::new().write(true).open(w.attachments().join(id)).unwrap();
        file.set_modified(std::time::SystemTime::now() - age).unwrap();
    }
    fs::create_dir(w.attachments().join("folder")).unwrap();
    w.start();
    until(|| !w.attachments().join("old.txt").exists()).await;
    w.connected().await;
    assert_eq!(w.kept(), ["folder", "held.txt", "waits.txt", "young.txt"]);
}

#[tokio::test]
async fn a_command_in_the_sandbox_cannot_read_the_data_of_signal() {
    let w = world().await;
    let secret = w.data().join("signal/account");
    fs::write(&secret, "the key").unwrap();
    let mode = fs::metadata(w.data().join("signal")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
    let command = format!("cat '{}'", secret.display());
    assert!(w.f.place.unconfined(&command));
    let done = w.f.place.shell(&command).await;
    assert_ne!(done.code, Some(0));
    assert!(!text(&done.stdout).contains("the key"));
}

/// The program loads a library that it has unpacked, with all of Kuang's rights.
#[tokio::test]
async fn what_the_program_unpacks_is_out_of_reach_of_commands_and_gone_at_the_next_start() {
    let mut w = quiet().await;
    let folder = w.data().join("signal/tmp");
    fs::create_dir_all(folder.join("libsignal1")).unwrap();
    fs::write(folder.join("libsignal1/libsignal_jni.so"), "old").unwrap();
    w.start();
    w.connected().await;
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    assert_eq!(fs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o700);

    let command = format!("echo x >'{}/x'", folder.display());
    assert!(w.f.place.unconfined(&command));
    fs::remove_file(folder.join("x")).unwrap();
    assert_ne!(w.f.place.shell(&command).await.code, Some(0));
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);

    fs::write(folder.join("left"), "").unwrap();
    w.add("say", "!exit\n");
    until(|| w.starts().len() == 2).await;
    w.connected().await;
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
}

#[tokio::test]
async fn neither_the_program_nor_a_message_is_seen_in_the_usual_log() {
    let log = Waits::record();
    let mut w = quiet().await;
    w.write("mode", "exit 1 A line about +4915199999999.");
    w.start();
    w.failing().await;
    w.write("mode", "");
    w.connected().await;
    w.answer(&refusal(-1, "The user +4915199999999 is not registered.", &[]));
    never(w.send(&alices(), "kuang-1-0", "A secret answer.").await);
    w.made_of(&[alice(SENT_AT, json!({"message": "A secret question."}))]).await;
    let logged = log.text();
    assert!(logged.contains("signal-cli has ended and is started again in 1 s"), "{logged}");
    for hidden in ["A line about", "+49", "secret", ALICE_ACI] {
        assert!(!logged.contains(hidden), "{hidden}: {logged}");
    }
}

#[tokio::test]
async fn a_shutdown_does_not_wait_for_a_store_that_stays_full() {
    let w = world().await;
    w.sql("CREATE TRIGGER full BEFORE INSERT ON received BEGIN SELECT RAISE(ABORT, 'full'); END").await;
    let last: String = (0..4).map(|n| line(&alice(SENT_AT + n, json!({"message": "last"}))) + "\n").collect();
    w.write("last", &last);
    let start = Instant::now();
    w.signal().shutdown().await;
    assert!(start.elapsed() < Duration::from_secs(9), "{:?}", start.elapsed());
}

/// What `the_program_has_a_clean_environment_and_dies_with_the_server` starts as a process of its own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "waits to be killed"]
async fn a_server_with_signal() {
    let mut w = quiet().await;
    fs::write(std::env::var("KUANG__TEST__TELL").unwrap(), w.dir.path().to_str().unwrap()).unwrap();
    w.write("mode", &std::env::var("KUANG__TEST__MODE").unwrap());
    w.start();
    tokio::time::sleep(Duration::from_secs(60)).await;
}

#[tokio::test]
async fn the_program_has_a_clean_environment_and_dies_with_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let tell = dir.path().join("tell");
    let mut server = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_server_with_signal", "--ignored"])
        .env("KUANG__TEST__TELL", &tell)
        .env("KUANG__TEST__MODE", "hang")
        .env("KUANG__APP__MATRIX__PASSWORD", "secret")
        .env("OPENAI_API_KEY", "secret")
        .env("JAVA_HOME", "/opt/java")
        .env("TMPDIR", dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let place = || PathBuf::from(fs::read_to_string(&tell).unwrap_or_default());
    until(|| fs::read_to_string(place().join("log")).is_ok_and(|log| log.contains("\"request\""))).await;
    let log = fs::read_to_string(place().join("log")).unwrap();
    let start: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    server.kill().unwrap();
    server.wait().unwrap();
    // The stand-in stays when its input closes.
    let pid = start["start"]["pid"].as_u64().unwrap();
    let killed = Instant::now();
    while alive(pid) {
        assert!(killed.elapsed() < Duration::from_secs(2));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let env = start["start"]["env"].as_object().unwrap();
    let names: BTreeSet<_> = env.keys().map(String::as_str).filter(|name| *name != "LC_CTYPE").collect();
    assert_eq!(names, BTreeSet::from(["HOME", "JAVA_HOME", "JAVA_TOOL_OPTIONS", "LANG", "PATH", "TMPDIR"]));
    assert_eq!((&env["JAVA_HOME"], &env["LANG"]), (&json!("/opt/java"), &json!("C.UTF-8")));
    let args: Vec<_> = start["start"]["args"].as_array().unwrap().iter().map(|arg| arg.as_str().unwrap()).collect();
    let config = args[1];
    assert!(config.ends_with("/data/signal"), "{args:?}");
    // Not the one of the server, where commands may write.
    assert_eq!(env["TMPDIR"], format!("{config}/tmp"));
    assert_eq!(env["JAVA_TOOL_OPTIONS"], format!("-XX:-UsePerfData '-Djava.io.tmpdir={config}/tmp'"));
    let expected = [
        "--config",
        config,
        "-a",
        KUANG,
        "--trust-new-identities",
        "on-first-use",
        "--scrub-log",
        "jsonRpc",
        "--receive-mode",
        "manual",
        "--ignore-stories",
    ];
    assert_eq!(args, expected);
}

#[tokio::test]
async fn without_a_section_there_is_no_channel() {
    let w = quiet_with(|s| s.signal = None).await;
    let parts = SignalParts {
        service: w.service.clone(),
        data: w.data(),
        exe: env!("CARGO_BIN_EXE_kuang").into(),
        start_limit: START_LIMIT,
        group_limit: GROUP_LIMIT,
    };
    assert!(Signal::start(parts).is_none());
    assert!(!w.data().join("signal").exists());
}

const HER_PNI: &str = "99999999-9999-4999-8999-999999999999";

/// Alice when she hides her number.
fn hidden(at: i64, data: Value) -> Value {
    envelope(Some(ALICE_ACI), None, at, data)
}

/// As of somebody whom Kuang has never heard of: by the number, the directory gives only the PNI.
async fn with_a_pni() -> World {
    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: KUANG_ACI, ALICE: HER_PNI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    w
}

fn directory(w: &World, alice: &str) {
    // In one step, because the stand-in reads it at any time.
    let numbers = json!({KUANG: KUANG_ACI, ALICE: alice, BOB: BOB_ACI}).to_string();
    w.write("numbers.new", &numbers);
    fs::rename(w.dir.path().join("numbers.new"), w.dir.path().join("numbers")).unwrap();
}

#[tokio::test]
async fn an_owner_whom_the_directory_first_knows_by_a_pni_is_not_dropped() {
    let w = with_a_pni().await;
    w.keep("hers.jpg", b"image");
    let image = json!([attachment("hers.jpg", "image/jpeg", None)]);
    w.say(&hidden(SENT_AT, json!({"message": "one", "attachments": image})));
    w.say(&hidden(SENT_AT + 1, json!({"message": "two"})));
    // Others do not wait for it.
    w.say(&bob(SENT_AT, json!({"message": "of Bob"})));
    assert_eq!(w.arrived(1).await[0].text, "of Bob");
    until(|| w.asked("getUserStatus").len() >= 2).await;
    directory(&w, ALICE_ACI);
    let saved = w.arrived(3).await;
    let texts: Vec<_> = saved.iter().map(|message| message.text.as_str()).collect();
    assert_eq!(texts, ["of Bob", "one", "two"]);
    assert_eq!((saved[1].kind, saved[1].sender.as_str()), (ChatKind::Owner, ALICE));
    assert_eq!(saved[1].address, format!("user:{ALICE_ACI}"));
    assert!(w.attachments().join("hers.jpg").exists());
    // Now she is known, so nobody asks again.
    let asked = w.asked("getUserStatus").len();
    assert_eq!(w.made_of(&[hidden(SENT_AT + 2, json!({"message": "three"}))]).await.len(), 1);
    assert_eq!(w.asked("getUserStatus").len(), asked);
    assert!(matches!(w.signal().state(), State::Connected { .. }));
    let left: BTreeSet<_> = fs::read_dir(w.data().join("signal")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, BTreeSet::from(["attachments".into(), "tmp".into()]));
}

/// In a chat with one person and in a group, where nobody has to mention Kuang for it.
#[tokio::test]
async fn a_thumb_of_an_owner_whom_the_directory_first_knows_by_a_pni_waits_too() {
    let w = with_a_pni().await;
    let react = |at: i64, group: Value| {
        let reaction =
            json!({"emoji": "👍", "targetAuthorUuid": KUANG_ACI, "targetSentTimestamp": 5, "isRemove": false});
        hidden(at, json!({"message": null, "reaction": reaction, "groupInfo": group}))
    };
    // Both chats are there and something is being sent to them, but nothing has shown the number and the ACI together.
    w.say(&bob(SENT_AT, json!({"message": "\u{fffc} hi", "mentions": [mention(KUANG_ACI, 0)], "groupInfo": garden()})));
    let of_bob = w.arrived(1).await.remove(0);
    let (event, address, sender) = ("hers".to_owned(), format!("user:{ALICE_ACI}"), ALICE.to_owned());
    let of_alice = Arrived { event, address, sender, kind: ChatKind::Owner, ..of_bob };
    w.f.store.store.receive(ChannelName::Signal, &[of_alice], None).await.unwrap();
    w.sql(
        "INSERT INTO outbox (chat_id, kind, content, state, created_at)
         SELECT id, 'reply', '{}', 'sending', '2027-01-01T00:00:00Z' FROM chats",
    )
    .await;
    w.say(&react(SENT_AT + 1, Value::Null));
    w.say(&react(SENT_AT + 2, garden()));
    until(|| w.asked("getUserStatus").len() >= 2).await;
    assert_eq!(w.saved().await.len(), 2);
    directory(&w, ALICE_ACI);
    let saved = w.arrived(4).await;
    assert!(saved[2..].iter().all(|arrived| arrived.reaction == Some(Reaction::Given { to: "5".into(), up: true })));
    assert_eq!((saved[2].kind, saved[3].kind), (ChatKind::Owner, ChatKind::Group));
}

#[tokio::test]
async fn a_thumb_at_a_message_of_an_aci_that_may_be_kuang_waits_for_the_directory() {
    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: HER_PNI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    w.made_of(&[alice(SENT_AT, json!({"message": "one"}))]).await;
    let before = w.saved().await.len();
    w.sql(
        "INSERT INTO outbox (chat_id, kind, content, state, created_at)
         SELECT id, 'reply', '{}', 'sending', '2027-01-01T00:00:00Z' FROM chats",
    )
    .await;
    let reaction = json!({"emoji": "👍", "targetAuthorUuid": KUANG_ACI, "targetSentTimestamp": 5, "isRemove": false});
    w.say(&alice(SENT_AT + 1, json!({"message": null, "reaction": reaction})));
    until(|| w.asked("getUserStatus").len() >= 2).await;
    assert_eq!(w.saved().await.len(), before);
    directory(&w, ALICE_ACI);
    assert!(w.arrived(before + 1).await[before].reaction.is_some());
}

#[tokio::test]
async fn who_stays_unknown_is_named_with_what_to_do() {
    let w = with_a_pni().await;
    w.keep("hers.jpg", b"image");
    let image = json!([attachment("hers.jpg", "image/jpeg", None)]);
    w.say(&hidden(SENT_AT, json!({"message": "one", "attachments": image})));
    let sentence = w.hint().await;
    assert!(sentence.contains(ALICE_ACI) && sentence.contains("app.signal.owners"), "{sentence}");
    until(|| !w.attachments().join("hers.jpg").exists()).await;
    assert_eq!(w.saved().await, []);
    let asked = w.asked("getUserStatus").len();
    assert_eq!(asked, 5);
    // Neither another message nor somebody with a number is a reason to ask again.
    let eve = envelope(Some(EVE_ACI), Some("+4915166666666"), SENT_AT, json!({"message": "Hi"}));
    assert_eq!(w.made_of(&[hidden(SENT_AT + 1, json!({"message": "two"})), eve]).await, []);
    assert_eq!(w.asked("getUserStatus").len(), asked);
    // The last one has shown her number.
    w.state(|state| matches!(state, State::Connected { hint: None, .. })).await;
}

#[tokio::test]
async fn what_waits_for_the_directory_outlives_the_server() {
    let mut w = with_a_pni().await;
    w.answer(&json!({"method": "getUserStatus", "silent": true}));
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    until(|| w.asked("getUserStatus").len() == 2).await;
    let waiting = fs::metadata(w.data().join("signal/waiting.jsonl")).unwrap();
    assert_eq!(waiting.permissions().mode() & 0o777, 0o600);
    w.signal().shutdown().await;
    assert_eq!(w.saved().await, []);
    directory(&w, ALICE_ACI);
    w.start();
    assert_eq!(w.arrived(1).await[0].text, "one");
    w.signal().shutdown().await;
    w.start();
    w.connected().await;
    assert_eq!(w.made_of(&[]).await, []);
    assert_eq!(w.saved().await.len(), 2);
}

#[tokio::test]
async fn a_mention_of_an_aci_that_the_directory_did_not_give_waits_for_it() {
    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: HER_PNI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    let of = |aci: &str, at: i64| in_garden(at, "there?", &json!({"uuid": aci, "start": 0, "length": 1}));
    w.say(&of(KUANG_ACI, SENT_AT));
    until(|| w.asked("getUserStatus").len() >= 2).await;
    directory(&w, ALICE_ACI);
    assert_eq!(w.arrived(1).await[0].text, "there?");
    // Once the number has come with it, the ACI is certain.
    assert_eq!(w.made_of(&[in_garden(SENT_AT + 2, "and now?", &mention(KUANG_ACI, 0))]).await.len(), 1);
    let asked = w.asked("getUserStatus").len();
    assert_eq!(w.made_of(&[of(EVE_ACI, SENT_AT + 1)]).await, []);
    assert_eq!(w.asked("getUserStatus").len(), asked);
}

#[tokio::test]
async fn a_chat_by_number_is_found_again_when_the_number_is_hidden() {
    let w = world().await;
    let by_number = envelope(None, Some(ALICE), SENT_AT, json!({"message": "one"}));
    w.say(&by_number);
    w.arrived(1).await;
    assert_eq!(w.chats().await, [(format!("user:{ALICE}"), "owner".to_owned())]);
    w.say(&hidden(SENT_AT + 1, json!({"message": "two"})));
    w.arrived(2).await;
    let chats = [(format!("user:{ALICE_ACI}"), "owner".to_owned())];
    assert_eq!(w.chats().await, chats);
    // The other way round it is still her chat.
    w.say(&envelope(None, Some(ALICE), SENT_AT + 2, json!({"message": "three"})));
    assert_eq!(w.arrived(3).await[2].address, chats[0].0);
    assert_eq!(w.chats().await, chats);
}

#[tokio::test]
async fn why_nothing_can_be_saved_is_said_as_it_is() {
    let w = world().await;
    w.sql("UPDATE oc_users SET username = 'somebody-else'").await;
    w.say(&alice(SENT_AT, json!({"message": "Hi"})));
    let sentence = w.failing().await;
    assert!(sentence.contains("There is no account for app.owner") && !sentence.contains("free space"), "{sentence}");
}

#[tokio::test]
async fn what_was_to_be_seen_once_is_not_kept() {
    let w = world().await;
    w.keep("once.jpg", b"image");
    let image = json!([attachment("once.jpg", "image/jpeg", None)]);
    let made = w.made_of(&[alice(SENT_AT, json!({"message": null, "viewOnce": true, "attachments": image}))]).await;
    let [message] = &made[..] else { panic!("{made:?}") };
    assert_eq!(message.media, []);
    assert!(message.text.contains("seen once") && message.text.contains("not kept"), "{}", message.text);
    assert!(!w.attachments().join("once.jpg").exists());
}

#[test]
fn the_program_is_not_started_for_a_server_that_is_gone() {
    let started = |parent: u32| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_kuang"));
        command.args(["signal-run", &parent.to_string(), "--", "echo", "started"]).output().unwrap()
    };
    assert_eq!(started(std::process::id()).stdout, b"started\n");
    // As after the end of the parent, whose child then belongs to another process.
    let late = started(std::process::id() + 1);
    assert!(late.stdout.is_empty() && !late.status.success());
}

fn in_garden(at: i64, text: &str, mention: &Value) -> Value {
    bob(at, json!({"message": format!("\u{fffc} {text}"), "groupInfo": garden(), "mentions": [mention]}))
}

fn texts(saved: &[Arrived]) -> Vec<&str> {
    saved.iter().map(|message| message.text.as_str()).collect()
}

#[tokio::test]
async fn a_later_message_does_not_overtake_one_that_waits() {
    // As when `signal-cli` has learned the number from the first message.
    let w = with_a_pni().await;
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    until(|| w.asked("getUserStatus").len() == 3).await;
    w.say(&alice(SENT_AT + 1, json!({"message": "two"})));
    assert_eq!(texts(&w.arrived(2).await), ["one", "two"]);

    // As when somebody else mentions her.
    let w = with_a_pni().await;
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    until(|| w.asked("getUserStatus").len() == 3).await;
    let of_alice = json!({"uuid": ALICE_ACI, "number": ALICE, "start": 0, "length": 1});
    w.say(&in_garden(SENT_AT, "is nice", &of_alice));
    w.say(&hidden(SENT_AT + 1, json!({"message": "two"})));
    assert_eq!(texts(&w.arrived(2).await), ["one", "two"]);

    // As when a mention of Kuang is certain only with the second one.
    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: HER_PNI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    w.say(&in_garden(SENT_AT, "one", &json!({"uuid": KUANG_ACI, "start": 0, "length": 1})));
    until(|| w.asked("getUserStatus").len() == 3).await;
    w.say(&in_garden(SENT_AT + 1, "two", &mention(KUANG_ACI, 0)));
    assert_eq!(texts(&w.arrived(2).await), ["one", "two"]);
}

#[tokio::test]
async fn a_group_waits_as_a_whole_but_other_chats_do_not() {
    let w = with_a_pni().await;
    let mut of_alice = in_garden(SENT_AT, "one", &mention(KUANG_ACI, 0));
    (of_alice["sourceUuid"], of_alice["sourceNumber"]) = (ALICE_ACI.into(), Value::Null);
    w.say(&of_alice);
    w.say(&in_garden(SENT_AT + 1, "two", &mention(KUANG_ACI, 0)));
    w.say(&bob(SENT_AT + 2, json!({"message": "direct"})));
    until(|| w.asked("getUserStatus").len() == 3).await;
    assert_eq!(texts(&w.saved().await), ["direct"]);
    directory(&w, ALICE_ACI);
    let saved = w.arrived(3).await;
    assert_eq!(texts(&saved), ["direct", "one", "two"]);
    assert_eq!(saved[1].sender, ALICE);
}

#[tokio::test]
async fn a_mention_that_somebody_makes_up_teaches_nothing() {
    let made_up = json!({"uuid": HER_PNI, "start": 0, "length": 1});
    let w = with_a_pni().await;
    w.say(&in_garden(SENT_AT, "x", &made_up));
    w.say(&bob(SENT_AT, json!({"message": "of Bob"})));
    w.arrived(1).await;
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    until(|| w.asked("getUserStatus").len() >= 2).await;
    directory(&w, ALICE_ACI);
    assert_eq!(texts(&w.arrived(2).await), ["of Bob", "one"]);

    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: HER_PNI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    w.say(&in_garden(SENT_AT, "one", &made_up));
    w.arrived(1).await;
    w.say(&in_garden(SENT_AT + 1, "two", &json!({"uuid": KUANG_ACI, "start": 0, "length": 1})));
    until(|| w.asked("getUserStatus").len() >= 2).await;
    directory(&w, ALICE_ACI);
    assert_eq!(texts(&w.arrived(2).await), ["one", "two"]);
}

#[tokio::test]
async fn who_cannot_wait_is_named_too() {
    let w = with_a_pni().await;
    w.say(&hidden(SENT_AT, json!({"message": "x".repeat(300 << 10)})));
    assert!(w.hint().await.contains(ALICE_ACI));

    let w = with_a_pni().await;
    let stranger = |n: usize| format!("77777777-7777-4777-8777-{n:012}");
    for n in 1..=20 {
        w.say(&envelope(Some(&stranger(n)), None, SENT_AT, json!({"message": "Hi"})));
        until(|| w.asked("getUserStatus").len() > n).await;
    }
    w.state(|state| matches!(state, State::Connected { hint: Some(_), .. })).await;
    let asked = w.asked("getUserStatus").len();
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    w.state(|state| matches!(state, State::Connected { hint: Some(hint), .. } if hint.contains(ALICE_ACI))).await;
    assert_eq!(w.asked("getUserStatus").len(), asked);
}

#[tokio::test]
async fn what_cannot_be_kept_for_the_directory_is_tried_again() {
    let w = with_a_pni().await;
    let in_the_way = w.data().join("signal/waiting.new");
    fs::create_dir(&in_the_way).unwrap();
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    let sentence = w.failing().await;
    assert!(sentence.contains("cannot be saved"), "{sentence}");
    assert!(!w.data().join("signal/waiting.jsonl").exists());
    fs::remove_dir(&in_the_way).unwrap();
    w.connected().await;
    assert!(w.data().join("signal/waiting.jsonl").exists());
    directory(&w, ALICE_ACI);
    assert_eq!(texts(&w.arrived(1).await), ["one"]);
}

#[tokio::test]
async fn a_version_between_two_releases_is_taken() {
    let mut w = quiet().await;
    w.write("mode", "version 0.14.12-SNAPSHOT");
    w.start();
    w.state(|state| !matches!(state, State::Starting)).await;
    assert!(matches!(w.signal().state(), State::Connected { .. }), "{:?}", w.signal().state());
}

#[tokio::test]
async fn many_messages_of_one_stranger_cost_no_more_questions_than_one() {
    let w = with_a_pni().await;
    for n in 0..4 {
        w.say(&hidden(SENT_AT + n, json!({"message": "Hi"})));
    }
    until(|| w.asked("getUserStatus").len() == 3).await;
    for n in 4..8 {
        w.say(&hidden(SENT_AT + n, json!({"message": "Hi"})));
    }
    assert!(w.hint().await.contains(ALICE_ACI));
    assert_eq!(w.made_of(&[]).await, []);
    assert_eq!(w.asked("getUserStatus").len(), 1 + 4);
}

#[tokio::test]
async fn strangers_who_take_turns_are_each_named_once() {
    const MALLORY_ACI: &str = "88888888-8888-4888-8888-888888888888";
    let log = Waits::record();
    let w = with_a_pni().await;
    let from = |aci: &str, at| envelope(Some(aci), None, at, json!({"message": "Hi"}));
    let named = |aci: &str| log.text().matches(aci).count();
    for n in 0..3 {
        w.say(&from(EVE_ACI, SENT_AT + 2 * n));
        w.say(&from(MALLORY_ACI, SENT_AT + 2 * n + 1));
        until(|| named(EVE_ACI) >= 1 && named(MALLORY_ACI) >= 1).await;
    }
    assert_eq!(w.made_of(&[]).await, []);
    assert_eq!((named(EVE_ACI), named(MALLORY_ACI)), (1, 1), "{}", log.text());
}

#[tokio::test]
async fn it_is_asked_once_who_kuang_is_however_many_are_mentioned() {
    let log = Waits::record();
    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: HER_PNI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    let mentions = |n: i64| {
        let aci = format!("77777777-7777-4777-8777-{n:012}");
        let mut question = in_garden(SENT_AT + n, "there?", &json!({"uuid": aci, "start": 0, "length": 1}));
        (question["sourceUuid"], question["sourceNumber"]) = (ALICE_ACI.into(), ALICE.into());
        question
    };
    let left_out = || log.text().matches("the ACI of Kuang is not known").count();
    let before = w.asked("getUserStatus").len();
    w.say(&mentions(0));
    until(|| left_out() == 1).await;
    // Each of them is in the log, although nobody asks for it any more.
    for n in 1..4 {
        w.say(&mentions(n));
    }
    until(|| left_out() == 4).await;
    assert_eq!(w.asked("getUserStatus").len() - before, 4);
    assert_eq!(w.saved().await, []);
}

/// Somebody who hides the number asks Kuang in the group.
fn hidden_in_garden(at: i64, text: &str) -> Value {
    let mut message = in_garden(at, text, &mention(KUANG_ACI, 0));
    (message["sourceUuid"], message["sourceNumber"]) = (ALICE_ACI.into(), Value::Null);
    message
}

#[tokio::test]
async fn a_directory_that_cannot_be_asked_holds_a_group_up_only_for_a_while() {
    let unreachable = json!({"method": "getUserStatus", "error": {"code": -3, "message": "No network"}});
    let silent = json!({"method": "getUserStatus", "silent": true});
    for (kind, answer) in [("unreachable", unreachable), ("silent", silent)] {
        let mut w = quiet().await;
        w.group_limit = Duration::from_millis(2500);
        w.write("numbers", &json!({KUANG: KUANG_ACI, ALICE: HER_PNI, BOB: BOB_ACI}).to_string());
        w.start();
        w.connected().await;
        for _ in 0..10 {
            w.answer(&answer);
        }
        let start = Instant::now();
        w.say(&hidden_in_garden(SENT_AT, "one"));
        w.say(&in_garden(SENT_AT + 1, "two", &mention(KUANG_ACI, 0)));
        w.say(&in_garden(SENT_AT + 2, "three", &mention(KUANG_ACI, 0)));
        w.say(&bob(SENT_AT + 3, json!({"message": "direct"})));
        assert_eq!(texts(&w.arrived(1).await), ["direct"], "{kind}");
        if kind == "unreachable" {
            let hint = w.hint().await;
            assert!(hint.contains("directory cannot be reached") && !hint.contains(ALICE_ACI), "{hint}");
        }
        assert_eq!(texts(&w.arrived(3).await), ["direct", "two", "three"], "{kind}");
        assert!(start.elapsed() >= w.group_limit, "{kind}");
        let hint = w.hint().await;
        assert!(hint.contains(ALICE_ACI) && !hint.contains("directory"), "{hint}");
    }
}

#[tokio::test]
async fn in_a_private_chat_a_message_waits_until_the_directory_can_be_asked() {
    let mut w = quiet().await;
    w.group_limit = Duration::from_millis(500);
    w.write("numbers", &json!({KUANG: KUANG_ACI, ALICE: HER_PNI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    w.answer(&json!({"method": "getUserStatus", "error": {"code": -3, "message": "No network"}}));
    w.say(&hidden(SENT_AT, json!({"message": "one"})));
    w.say(&hidden_in_garden(SENT_AT + 1, "in the group"));
    w.state(|state| matches!(state, State::Connected { hint: Some(hint), .. } if hint.contains(ALICE_ACI))).await;
    // What was given up in the group says nothing about the private chat.
    w.say(&hidden(SENT_AT + 2, json!({"message": "two"})));
    directory(&w, ALICE_ACI);
    assert_eq!(texts(&w.arrived(2).await), ["one", "two"]);
    w.state(|state| matches!(state, State::Connected { hint: None, .. })).await;
    assert_eq!(w.asked("getUserStatus").len(), 3);
}

#[tokio::test]
async fn a_question_that_is_dropped_for_a_mention_is_in_the_log() {
    let log = Waits::record();
    let mut w = quiet().await;
    w.write("numbers", &json!({KUANG: HER_PNI, ALICE: ALICE_ACI, BOB: BOB_ACI}).to_string());
    w.start();
    w.connected().await;
    let mut question = in_garden(SENT_AT, "there?", &json!({"uuid": KUANG_ACI, "start": 0, "length": 1}));
    (question["sourceUuid"], question["sourceNumber"]) = (ALICE_ACI.into(), ALICE.into());
    w.say(&question);
    until(|| log.text().contains("the ACI of Kuang is not known")).await;
    assert_eq!(w.saved().await, []);
}

#[tokio::test]
async fn whoever_is_in_a_list_is_told_that_a_message_has_an_unknown_form() {
    let odd = "I could not read a message, because it is written in a form that I do not know. Please send it again in \
               another way.";
    let w = world().await;
    let strange = |mut envelope: Value| {
        envelope["dataMessage"]["message"] = json!({"new": "form"});
        envelope
    };
    let eve = envelope(Some(EVE_ACI), None, SENT_AT + 2, json!({}));
    let mentioned = json!({"groupInfo": garden(), "mentions": [mention(KUANG_ACI, 0)]});
    let made = w
        .made_of(&[
            strange(bob(SENT_AT, json!({}))),
            // The chat knows it already.
            strange(bob(SENT_AT + 1, json!({}))),
            strange(eve),
            strange(bob(SENT_AT + 3, json!({"reaction": {"emoji": "x"}}))),
            strange(bob(SENT_AT + 4, json!({"groupInfo": garden()}))),
            strange(bob(SENT_AT + 5, mentioned)),
        ])
        .await;
    let addresses: Vec<&str> = made.iter().map(|message| message.address.as_str()).collect();
    let of_bob = format!("user:{BOB_ACI}");
    assert_eq!(addresses, [of_bob.as_str(), &of_bob, &format!("group:{GARDEN}")]);
    let told: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.address, o.content ->> '$.text.markdown' FROM outbox o JOIN chats c ON c.id = o.chat_id ORDER BY o.id",
    )
    .fetch_all(&w.f.store.pool)
    .await
    .unwrap();
    assert_eq!(told, [(of_bob, odd.to_owned()), (format!("group:{GARDEN}"), odd.to_owned())]);
}

#[tokio::test]
async fn what_waited_and_cannot_be_read_is_put_aside() {
    let aside = |w: &World| {
        let names = fs::read_dir(w.data().join("signal")).unwrap().map(|entry| entry.unwrap().file_name());
        names.map(|name| name.into_string().unwrap()).find(|name| name.starts_with("waiting.unreadable-"))
    };
    let mut w = quiet().await;
    let file = w.data().join("signal/waiting.jsonl");
    fs::create_dir_all(&file).unwrap();
    w.start();
    w.connected().await;
    assert!(w.data().join("signal").join(aside(&w).unwrap()).is_dir());

    let mut w = quiet().await;
    let file = w.data().join("signal/waiting.jsonl");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let content = format!("damaged\n{}\n", line(&hidden(SENT_AT, json!({"message": "one"}))));
    fs::write(&file, &content).unwrap();
    w.start();
    assert_eq!(texts(&w.arrived(1).await), ["one"]);
    assert_eq!(fs::read_to_string(w.data().join("signal").join(aside(&w).unwrap())).unwrap(), content);
}

#[tokio::test]
async fn thumbs_and_their_removal_are_saved_as_of_the_message_that_they_are_at() {
    let w = world().await;
    let garden = |text: &str| {
        json!({"message": format!("\u{fffc} {text}"), "mentions": [mention(KUANG_ACI, 0)],
                                     "groupInfo": garden()})
    };
    w.made_of(&[alice(SENT_AT, garden("Hello"))]).await;
    let mut sent = Vec::new();
    for (at, (address, kind)) in w.chats().await.into_iter().enumerate() {
        let known = "INSERT INTO outbox (chat_id, kind, content, state, created_at)
                     SELECT id, 'reply', '{}', 'sending', '2027-01-01T00:00:00Z' FROM chats WHERE address = ? RETURNING id";
        let parcel: i64 = sqlx::query_scalar(known).bind(&address).fetch_one(&w.f.store.pool).await.unwrap();
        w.answer(&json!({"method": "send", "result": {"timestamp": 1_798_000_500_000_i64 + at as i64, "results": []}}));
        let kind = if kind == "group" { ChatKind::Group } else { ChatKind::Owner };
        let event = w.signal().send(&chat(&address, kind), &format!("k{at}"), Part::Text("Moss.")).await.unwrap();
        assert!(w.f.store.store.sent_part(parcel, event.as_deref()).await.unwrap());
        // Or a reaction at anything could be at what is on its way.
        assert!(w.f.store.store.sent(parcel).await.unwrap());
        sent.push((address, event.unwrap().parse::<i64>().unwrap()));
    }
    let to = |is_group: bool| sent.iter().find(|(address, _)| address.starts_with("group:") == is_group).unwrap().1;
    let (home, group) = (to(false), to(true));
    let react = |emoji: &str, author: &str, at: i64, is_remove: bool| {
        json!({"message": null, "reaction": {"emoji": emoji, "targetAuthor": author, "targetAuthorNumber": null,
               "targetAuthorUuid": author, "targetSentTimestamp": at, "isRemove": is_remove}})
    };
    let in_group = |mut data: Value| {
        data["groupInfo"] = self::garden();
        data
    };
    let made = w
        .made_of(&[
            alice(SENT_AT + 1, react("👍", KUANG_ACI, home, false)),
            alice(SENT_AT + 2, react("👎🏿", KUANG_ACI, home, false)),
            alice(SENT_AT + 3, react("👎🏿", KUANG_ACI, home, true)),
            // Signal keeps one reaction of each person, so this one has taken the place of a thumb.
            alice(SENT_AT + 4, react("🎉", KUANG_ACI, home, false)),
            alice(SENT_AT + 5, react("👍", ALICE_ACI, home, false)),
            alice(SENT_AT + 6, react("👍", KUANG_ACI, 77, false)),
            bob(SENT_AT + 7, react("👍", KUANG_ACI, home, false)),
            bob(SENT_AT + 8, in_group(react("👍", KUANG_ACI, group, false))),
            alice(SENT_AT + 9, in_group(react("👍", KUANG_ACI, group, false))),
            alice(SENT_AT + 10, json!({"message": null, "reaction": {"emoji": 7}})),
        ])
        .await;
    let given = |to: i64, up| Reaction::Given { to: to.to_string(), up };
    let taken = |to: i64| Reaction::Taken { to: to.to_string() };
    let reactions: Vec<_> = made.iter().filter_map(|arrived| arrived.reaction.clone()).collect();
    assert_eq!(reactions, [given(home, true), given(home, false), taken(home), taken(home), given(group, true)]);
    assert_eq!(made.len(), reactions.len());
    assert!(made.iter().all(|arrived| arrived.text.is_empty()));
    assert_eq!((made[0].kind, made[4].kind), (ChatKind::Owner, ChatKind::Group));
}
