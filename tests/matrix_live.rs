//! Matrix with a real homeserver and real keys. `scripts/test-matrix.sh` starts one and runs these.

#![cfg(feature = "matrix")]
#![recursion_limit = "256"]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kuang::channels::courier::Courier;
use kuang::channels::inbox::Inbox;
use kuang::channels::matrix::{KEY_LIMIT, Matrix, MatrixParts};
use kuang::channels::{
    Arrived, Author, Channel, ChannelName, ChannelParts, ChatKind, MediaKind, Part, SendError, State,
};
use kuang::service::Service;
use kuang::store::Chat;
use matrix_sdk::attachment::{AttachmentConfig, AttachmentInfo, BaseAudioInfo, BaseFileInfo};
use matrix_sdk::config::SyncSettings;
use matrix_sdk::media::{MediaFormat, MediaRequestParameters};
use matrix_sdk::ruma::api::client::room::create_room::v3::{Request, RoomPreset};
use matrix_sdk::ruma::api::client::state::get_state_events;
use matrix_sdk::ruma::events::receipt::SyncReceiptEvent;
use matrix_sdk::ruma::events::room::MediaSource;
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::events::room::message::{
    AddMentions, ForwardThread, MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
    TextMessageEventContent,
};
use matrix_sdk::ruma::events::typing::SyncTypingEvent;
use matrix_sdk::ruma::serde::Raw;
use matrix_sdk::ruma::{OwnedEventId, OwnedUserId, UserId};
use matrix_sdk::{Client, Room, RoomMemberships, RoomState};
use matrix_sdk_crypto::CollectStrategy;
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine_with};
use support::model_server::Reply;
use tokio::task::JoinHandle;

const PASSWORD: &str = "pw-of-the-live-test";
const PATIENCE: Duration = Duration::from_secs(60);

fn homeserver() -> String {
    std::env::var("KUANG_TEST_HOMESERVER").expect("run scripts/test-matrix.sh")
}

fn control(args: &[&str]) {
    let program = std::env::var("KUANG_TEST_SYNAPSE").expect("run scripts/test-matrix.sh");
    let done = Command::new(program).args(args).output().unwrap();
    assert!(done.status.success(), "{args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

/// An account that nobody had before.
fn register(name: &str) -> String {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let name = format!("{name}{}x{}", std::process::id(), COUNT.fetch_add(1, Ordering::SeqCst));
    control(&["register", &name, PASSWORD]);
    format!("@{name}:test")
}

async fn eventually(what: &str, reached: impl AsyncFn() -> bool) {
    let start = Instant::now();
    while !reached().await {
        assert!(start.elapsed() < PATIENCE, "it did not happen: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Somebody with a client of their own.
struct Person {
    client: Client,
    id: String,
    /// Sender and text of what they have read.
    read: Arc<Mutex<Vec<(String, String)>>>,
    /// Messages that they could not decrypt.
    unread: Arc<AtomicUsize>,
    /// The files that have come to them.
    files: Arc<Mutex<Vec<MessageType>>>,
    /// Who was seen writing, and the messages of which somebody has said that they were read.
    typing: Arc<Mutex<Vec<String>>>,
    receipts: Arc<Mutex<Vec<(String, String)>>>,
    task: JoinHandle<()>,
}

impl Person {
    async fn new(name: &str) -> Self {
        Self::sharing(name, CollectStrategy::AllDevices).await
    }

    /// Whose client gives its keys only to some devices.
    async fn sharing(name: &str, keys: CollectStrategy) -> Self {
        let id = register(name);
        let http = matrix_sdk::reqwest::Client::builder().no_proxy().build().unwrap();
        let client = Client::builder().homeserver_url(homeserver()).http_client(http);
        let client = client.with_room_key_recipient_strategy(keys).build().await.unwrap();
        client.matrix_auth().login_username(&id, PASSWORD).send().await.unwrap();
        let (read, unread) = (Arc::<Mutex<Vec<_>>>::default(), Arc::<AtomicUsize>::default());
        let (reading, failing) = (read.clone(), unread.clone());
        let (files, typing, receipts) =
            (Arc::<Mutex<Vec<_>>>::default(), Arc::<Mutex<Vec<_>>>::default(), Arc::<Mutex<Vec<_>>>::default());
        let (filing, watching, noting) = (files.clone(), typing.clone(), receipts.clone());
        client.add_event_handler(move |event: SyncTypingEvent| {
            watching.lock().unwrap().extend(event.content.user_ids.iter().map(ToString::to_string));
            async {}
        });
        client.add_event_handler(move |event: SyncReceiptEvent| {
            for (event, receipts) in event.content.iter() {
                let who = receipts.values().flat_map(|who| who.keys());
                noting.lock().unwrap().extend(who.map(|who| (event.to_string(), who.to_string())));
            }
            async {}
        });
        client.add_event_handler(move |event: OriginalSyncRoomMessageEvent| {
            let kind = &event.content.msgtype;
            if !matches!(kind, MessageType::Text(_)) {
                filing.lock().unwrap().push(kind.clone());
            }
            reading.lock().unwrap().push((event.sender.to_string(), event.content.body().to_owned()));
            async {}
        });
        client.add_event_handler(move |_: OriginalSyncRoomEncryptedEvent| {
            failing.fetch_add(1, Ordering::SeqCst);
            async {}
        });
        let syncing = client.clone();
        let task = tokio::spawn(async move {
            loop {
                _ = syncing.sync(SyncSettings::new().timeout(Duration::from_secs(5))).await;
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
        Self { client, id, read, unread, files, typing, receipts, task }
    }

    async fn room(&self, with: &[&str], is_direct: bool, is_encrypted: bool) -> Room {
        let mut request = Request::new();
        request.invite = with.iter().map(|who| OwnedUserId::try_from(*who).unwrap()).collect();
        request.is_direct = is_direct;
        request.preset = Some(RoomPreset::TrustedPrivateChat);
        let room = self.client.create_room(request).await.unwrap();
        if is_encrypted {
            room.enable_encryption().await.unwrap();
        }
        room
    }

    async fn joined_by(&self, room: &Room, who: &str) {
        let who = UserId::parse(who).unwrap();
        eventually("somebody joins", async || {
            let members = room.members(RoomMemberships::JOIN).await.unwrap();
            members.iter().any(|member| member.user_id() == who)
        })
        .await;
    }

    async fn say(&self, room: &Room, text: &str) -> OwnedEventId {
        room.send(RoomMessageEventContent::text_plain(text)).await.unwrap().response.event_id
    }

    async fn attach(&self, room: &Room, name: &str, mime: &str, bytes: &[u8], info: AttachmentInfo, caption: &str) {
        let caption = Some(caption).filter(|text| !text.is_empty()).map(TextMessageEventContent::plain);
        let config = AttachmentConfig::new().info(info).caption(caption);
        room.send_attachment(name, &mime.parse().unwrap(), bytes.to_vec(), config).await.unwrap();
    }

    /// The bytes of a file that has come, by its name.
    async fn opens(&self, name: &str) -> Vec<u8> {
        let of = |kind: &MessageType| {
            let (found, source) = match kind {
                MessageType::Image(it) => (it.filename(), &it.source),
                MessageType::File(it) => (it.filename(), &it.source),
                MessageType::Audio(it) => (it.filename(), &it.source),
                MessageType::Video(it) => (it.filename(), &it.source),
                _ => return None,
            };
            (found == name).then(|| source.clone())
        };
        eventually(name, async || self.files.lock().unwrap().iter().any(|kind| of(kind).is_some())).await;
        let source = self.files.lock().unwrap().iter().find_map(of).unwrap();
        assert!(matches!(source, MediaSource::Encrypted(_)));
        let request = MediaRequestParameters { source, format: MediaFormat::File };
        self.client.media().get_media_content(&request, false).await.unwrap()
    }

    fn count(&self, text: &str) -> usize {
        self.read.lock().unwrap().iter().filter(|(_, read)| read == text).count()
    }

    async fn reads(&self, text: &str) {
        eventually(text, async || self.count(text) > 0).await;
    }
}

impl Drop for Person {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Kuang {
    f: Fixture,
    service: Service,
    id: String,
    matrix: Option<Arc<Matrix>>,
    key_limit: Duration,
    loops: Option<(Inbox, Courier)>,
}

impl Kuang {
    async fn new(owners: &[&Person], guests: &[&Person]) -> Self {
        Self::with(owners, guests, &[], KEY_LIMIT).await
    }

    async fn with(owners: &[&Person], guests: &[&Person], groups: &[&Room], key_limit: Duration) -> Self {
        let id = register("kuang");
        let list = |people: &[&Person]| people.iter().map(|person| person.id.clone()).collect::<Vec<_>>();
        let mut config: kuang::config::Matrix =
            toml::from_str(&format!("homeserver = '{}'\nuser_id = '{id}'\npassword = '{PASSWORD}'", homeserver()))
                .unwrap();
        (config.owners, config.guests) = (list(owners), list(guests));
        config.groups = groups.iter().map(|room| room.room_id().to_string()).collect();
        let f = engine_with(|settings| settings.matrix = Some(config)).await;
        let mut kuang = Self { service: f.service(), f, id, matrix: None, key_limit, loops: None };
        kuang.start().await;
        eventually("the recovery key", async || kuang.folder().join("recovery-key").exists()).await;
        kuang
    }

    fn begin(&mut self) {
        let data = self.f.place.workspace.parent().unwrap().to_owned();
        self.matrix = Matrix::start(MatrixParts { service: self.service.clone(), data, key_limit: self.key_limit });
    }

    /// Answers from now on.
    async fn answers(&mut self) {
        self.service.resume().await.unwrap();
        let parts = ChannelParts { service: self.service.clone(), channels: vec![self.matrix().clone()] };
        self.loops = Some((Inbox::start(parts.clone()), Courier::start(parts)));
    }

    async fn start(&mut self) {
        self.begin();
        self.connected().await;
    }

    async fn stop(&mut self) {
        self.matrix.take().unwrap().shutdown().await;
    }

    async fn connected(&self) {
        eventually("Kuang is connected", async || matches!(self.matrix().state(), State::Connected { .. })).await;
    }

    async fn failing(&self, part: &str) {
        let is_said = async || matches!(self.matrix().state(), State::Failing(sentence) if sentence.contains(part));
        eventually(part, is_said).await;
    }

    fn matrix(&self) -> &Arc<Matrix> {
        self.matrix.as_ref().unwrap()
    }

    fn folder(&self) -> PathBuf {
        self.f.place.workspace.parent().unwrap().join("matrix")
    }

    fn session(&self) -> Value {
        serde_json::from_str(&fs::read_to_string(self.folder().join("session.json")).unwrap()).unwrap()
    }

    async fn request(&self, method: reqwest::Method, path: &str) -> Value {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("{}/_matrix/client/v3/{path}", homeserver());
        let token = self.session()["access_token"].as_str().unwrap().to_owned();
        http.request(method, url)
            .bearer_auth(token)
            .json(&serde_json::json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn saved(&self) -> Vec<Arrived> {
        let rows: Vec<String> =
            sqlx::query_scalar("SELECT content FROM received ORDER BY id").fetch_all(&self.f.store.pool).await.unwrap();
        rows.iter().map(|row| serde_json::from_str(row).unwrap()).collect()
    }

    async fn gets(&self, text: &str) -> Arrived {
        eventually(text, async || self.saved().await.iter().any(|message| message.text == text)).await;
        self.saved().await.into_iter().find(|message| message.text == text).unwrap()
    }

    async fn send(&self, room: &Room, key: &str, text: &str) -> Result<(), SendError> {
        self.matrix().send(&chat(room), key, Part::Text(text)).await
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement).execute(&self.f.store.pool).await.unwrap();
    }
}

fn chat(room: &Room) -> Chat {
    let address = room.room_id().to_string();
    Chat { id: 1, channel: ChannelName::Matrix, address, kind: ChatKind::Owner, thread: 1 }
}

/// The master key of an account as the server gives it.
async fn identity(asking: &Person, who: &str) -> String {
    let who = UserId::parse(who).unwrap();
    let identity = asking.client.encryption().request_user_identity(&who).await.unwrap().unwrap();
    serde_json::to_string(identity.master_key().as_ref()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn encrypted_text_goes_both_ways_and_on_after_a_restart() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Hello").await;
    let hello = kuang.gets("Hello").await;
    assert_eq!(
        (hello.kind, hello.sender.as_str(), hello.address),
        (ChatKind::Owner, alice.id.as_str(), room.room_id().to_string())
    );
    kuang.send(&room, "kuang-1-0", "Good evening").await.unwrap();
    // Again after a stop, before it was noted that it had gone.
    kuang.send(&room, "kuang-1-0", "Good evening").await.unwrap();
    alice.reads("Good evening").await;
    assert_eq!(kuang.matrix().readers(&chat(&room)).await, Ok(ChatKind::Owner));

    kuang.stop().await;
    let device = kuang.session()["device_id"].clone();
    alice.say(&room, "Are you there?").await;
    kuang.start().await;
    kuang.gets("Are you there?").await;
    eventually("the room is known", async || kuang.send(&room, "kuang-1-0", "Good evening").await.is_ok()).await;
    kuang.send(&room, "kuang-2-0", "Yes").await.unwrap();
    alice.reads("Yes").await;
    assert_eq!(kuang.session()["device_id"], device);
    assert_eq!(alice.count("Good evening"), 1);
    assert_eq!(alice.unread.load(Ordering::SeqCst), 0);
    assert_eq!(kuang.saved().await.len(), 2);

    let id = UserId::parse(&kuang.id).unwrap();
    let devices = alice.client.encryption().get_user_devices(&id).await.unwrap();
    assert!(devices.devices().all(|device| device.is_cross_signed_by_owner()) && devices.devices().count() == 1);
}

/// As many clients do it: the first message goes out right after the invitation.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn what_came_with_the_invitation_is_answered() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    kuang.stop().await;
    let rooms = [alice.room(&[&kuang.id], true, false).await, alice.room(&[&kuang.id], true, true).await];
    for (room, text) in rooms.iter().zip(["Open", "Locked"]) {
        alice.say(room, text).await;
    }
    kuang.start().await;
    for (room, text) in rooms.iter().zip(["Open", "Locked"]) {
        assert_eq!(kuang.gets(text).await.address, room.room_id().to_string());
        alice.say(room, &format!("{text} again")).await;
        kuang.gets(&format!("{text} again")).await;
    }
    assert_eq!(kuang.saved().await.len(), 4);
}

/// As after a kill between the sync and saving: the SDK has seen all of it, the keys among it too.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn the_keys_survive_a_repeated_sync() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    kuang.sql("CREATE TABLE before AS SELECT * FROM channel_state").await;
    alice.say(&room, "one").await;
    kuang.gets("one").await;
    kuang.stop().await;
    kuang.sql("DELETE FROM received").await;
    kuang.sql("UPDATE channel_state SET position = (SELECT position FROM before)").await;

    kuang.start().await;
    kuang.gets("one").await;
    alice.say(&room, "two").await;
    kuang.gets("two").await;
    kuang.send(&room, "k", "three").await.unwrap();
    alice.reads("three").await;
    assert_eq!(kuang.saved().await.len(), 2);
}

/// Takes the session away from Kuang, and looks whether its keys come back to a new device.
async fn comes_back(lose: impl AsyncFn(&mut Kuang)) {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    let old = alice.say(&room, "The old words").await;
    kuang.gets("The old words").await;
    eventually("the key is in the backup", async || {
        kuang.request(reqwest::Method::GET, "room_keys/version").await["count"].as_u64().unwrap() > 0
    })
    .await;
    let (device, before) = (kuang.session()["device_id"].clone(), identity(&alice, &kuang.id).await);
    lose(&mut kuang).await;
    eventually("a new device", async || {
        kuang.folder().join("session.json").exists() && kuang.session()["device_id"] != device
    })
    .await;
    kuang.connected().await;

    // Whoever has verified Kuang does not have to do it again.
    let id = UserId::parse(&kuang.id).unwrap();
    let new = kuang.session()["device_id"].as_str().unwrap().to_owned();
    eventually("the new device is signed", async || {
        alice.client.encryption().request_user_identity(&id).await.unwrap();
        let device = alice.client.encryption().get_device(&id, new.as_str().into()).await.unwrap();
        device.is_some_and(|device| device.is_cross_signed_by_owner())
    })
    .await;
    assert_eq!(identity(&alice, &kuang.id).await, before);

    let old = room.event(&old, None).await.unwrap();
    let old: OriginalSyncRoomMessageEvent = old.raw().deserialize_as_unchecked().unwrap();
    let old = old.into_full_event(room.room_id().to_owned());
    let answer = RoomMessageEventContent::text_plain("What was that?");
    room.send(answer.make_reply_to(&old, ForwardThread::Yes, AddMentions::No)).await.unwrap();
    let quoted = kuang.gets("What was that?").await.quoted.unwrap();
    assert_eq!((quoted.text.as_str(), quoted.by), ("The old words", Author::User));
    kuang.send(&room, "k", "Old words").await.unwrap();
    alice.reads("Old words").await;
    assert_eq!(kuang.saved().await.len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_revoked_token_with_a_password_leads_to_a_new_device_with_the_old_keys() {
    comes_back(async |kuang| {
        kuang.request(reqwest::Method::POST, "logout").await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_deleted_store_leads_to_a_new_device_with_the_old_keys() {
    comes_back(async |kuang| {
        kuang.stop().await;
        fs::remove_dir_all(kuang.folder().join("store")).unwrap();
        kuang.begin();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_revoked_token_without_a_password_is_said() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    kuang.stop().await;
    kuang.f.restart(|settings| settings.matrix.as_mut().unwrap().password = None);
    kuang.service = kuang.f.service();
    kuang.start().await;
    kuang.request(reqwest::Method::POST, "logout").await;
    kuang.failing("set app.matrix.password and start Kuang again").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn an_identity_without_a_recovery_key_is_replaced() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let before = identity(&alice, &kuang.id).await;
    kuang.stop().await;
    fs::remove_dir_all(kuang.folder()).unwrap();
    kuang.start().await;
    eventually("a new recovery key", async || kuang.folder().join("recovery-key").exists()).await;
    assert_ne!(identity(&alice, &kuang.id).await, before);
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Hello again").await;
    kuang.gets("Hello again").await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn invitations_are_answered_as_decided() {
    let (alice, bob, eve) = (Person::new("alice").await, Person::new("bob").await, Person::new("eve").await);
    let kuang = Kuang::new(&[&alice], &[&bob]).await;
    let accepted = [alice.room(&[&kuang.id], false, false).await, bob.room(&[&kuang.id], true, false).await];
    for (person, room) in [&alice, &bob].into_iter().zip(&accepted) {
        person.joined_by(room, &kuang.id).await;
    }
    for (person, room) in [
        (&bob, bob.room(&[&kuang.id], false, false).await),
        (&bob, bob.room(&[&kuang.id, &eve.id], true, false).await),
        (&eve, eve.room(&[&kuang.id], true, false).await),
    ] {
        let id = UserId::parse(&kuang.id).unwrap();
        eventually("an invitation is declined", async || {
            let left = room.members(RoomMemberships::LEAVE).await.unwrap();
            left.iter().any(|member| member.user_id() == id)
        })
        .await;
        person.say(&room, "Is anybody there?").await;
    }
    bob.say(&accepted[1], "From Bob").await;
    assert_eq!(kuang.gets("From Bob").await.kind, ChatKind::Guest);
    assert_eq!(kuang.saved().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_third_member_ends_what_was_only_for_the_owner() {
    let (alice, eve) = (Person::new("alice").await, Person::new("eve").await);
    let kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Between us").await;
    kuang.gets("Between us").await;
    room.invite_user_by_id(&UserId::parse(&eve.id).unwrap()).await.unwrap();
    // At once, without waiting for a sync, and although Eve has not joined.
    let readers = kuang.matrix().readers(&chat(&room)).await;
    assert!(matches!(&readers, Err(SendError::Never(reason)) if reason.contains("Others can read")), "{readers:?}");

    let invited = eve.client.clone();
    eventually("the invitation", async || {
        invited.get_room(room.room_id()).is_some_and(|r| r.state() == RoomState::Invited)
    })
    .await;
    invited.get_room(room.room_id()).unwrap().join().await.unwrap();
    alice.say(&room, "With Eve").await;
    let second = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&second, &kuang.id).await;
    alice.say(&second, "Later").await;
    kuang.gets("Later").await;
    assert_eq!(kuang.saved().await.iter().filter(|message| message.text == "With Eve").count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn files_and_recordings_go_both_ways_encrypted() {
    let alice = Person::new("alice").await;
    let kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    let (image, file, voice) = (vec![1; 40_000], b"some text".to_vec(), vec![3; 5_000]);
    let info = |bytes: &[u8]| AttachmentInfo::File(BaseFileInfo { size: Some((bytes.len() as u32).into()) });
    alice.attach(&room, "cat.png", "image/png", &image, info(&image), "What is this?").await;
    alice.attach(&room, "a.txt", "text/plain", &file, info(&file), "").await;
    let length = BaseAudioInfo { duration: Some(Duration::from_millis(2_900)), size: None, waveform: Some(vec![0.5]) };
    alice.attach(&room, "Voice message", "audio/ogg", &voice, AttachmentInfo::Voice(length), "").await;
    eventually("all three", async || kuang.saved().await.len() == 3).await;
    let saved = kuang.saved().await;
    assert_eq!(saved[0].text, "What is this?");
    let kinds: Vec<_> = saved.iter().map(|message| (message.media[0].kind, message.media[0].seconds)).collect();
    assert_eq!(kinds, [(MediaKind::Image, None), (MediaKind::File, None), (MediaKind::Voice, Some(2))]);
    assert_eq!(saved[1].media[0].bytes, 9);
    for (message, bytes) in saved.iter().zip([&image, &file, &voice]) {
        assert!(message.media[0].source["file"]["url"].is_string());
        assert_eq!(&kuang.matrix().fetch(&message.media[0], 25_000_000).await.unwrap(), bytes);
    }
    // Exactly as much as there is, and one less.
    kuang.matrix().fetch(&saved[1].media[0], 9).await.unwrap();
    assert!(matches!(kuang.matrix().fetch(&saved[1].media[0], 8).await, Err(SendError::Never(_))));
    let mut exchanged = saved[1].media[0].clone();
    exchanged.source["file"]["url"] = saved[2].media[0].source["file"]["url"].clone();
    let refused = kuang.matrix().fetch(&exchanged, 25_000_000).await;
    assert!(matches!(&refused, Err(SendError::Never(reason)) if reason.contains("damaged")), "{refused:?}");

    for (key, name, mime, bytes) in [
        ("k-1", "b.png", "image/png", &image),
        ("k-2", "b.txt", "text/plain", &file),
        ("k-3", "b.ogg", "audio/ogg", &voice),
    ] {
        let what = Part::File { name, mime, bytes, caption: "For you" };
        kuang.matrix().send(&chat(&room), key, what).await.unwrap();
        assert_eq!(&alice.opens(name).await, bytes);
    }
    assert_eq!(alice.count("For you"), 3);

    // The longest caption with the longest name, which take most of what one event can hold when it is encrypted.
    let long = "\"&\" ".repeat(10_000);
    let (caption, name) = (&kuang.matrix().parts(&long)[0], "\"".repeat(200));
    let what = Part::File { name: &name, mime: "text/plain", bytes: &file, caption };
    kuang.matrix().send(&chat(&room), "k-4", what).await.unwrap();
    assert_eq!(alice.opens(&name).await, file);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_question_is_answered_with_a_file_while_it_shows_what_goes_on() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    fs::write(kuang.f.place.workspace.join("report.txt"), "All is well.").unwrap();
    kuang.f.server.reply(calls(&[("send_file", json!({"path": "report.txt", "caption": "The report"}))]));
    kuang.f.server.reply(Reply::Slow(Duration::from_secs(3)));
    kuang.answers().await;
    let question = alice.say(&room, "Send me the report").await.to_string();
    assert_eq!(alice.opens("report.txt").await, b"All is well.");
    eventually("the answer", async || {
        alice.read.lock().unwrap().iter().filter(|(who, _)| *who == kuang.id).count() == 2
    })
    .await;
    assert_eq!(alice.count("The report"), 1);
    assert!(alice.typing.lock().unwrap().contains(&kuang.id));
    let read = (question, kuang.id.clone());
    eventually("the receipt", async || alice.receipts.lock().unwrap().contains(&read)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_file_that_is_too_large_for_the_server_is_not_sent() {
    let alice = Person::new("alice").await;
    let kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Hello").await;
    kuang.gets("Hello").await;
    let large = vec![7; 2_000_001];
    let what = |bytes| Part::File { name: "large.bin", mime: "application/octet-stream", bytes, caption: "" };
    let refused = kuang.matrix().send(&chat(&room), "k-1", what(&large)).await;
    assert!(matches!(&refused, Err(SendError::Never(reason)) if reason.contains("too large")), "{refused:?}");
    kuang.matrix().send(&chat(&room), "k-1", what(&large[1..])).await.unwrap();
    assert_eq!(alice.opens("large.bin").await.len(), 2_000_000);
    assert_eq!(alice.files.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn an_upload_that_is_broken_off_is_sent_once() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Hello").await;
    kuang.gets("Hello").await;
    let bytes = vec![7; 1_900_000];
    let what = Part::File { name: "a.bin", mime: "application/octet-stream", bytes: &bytes, caption: "" };
    let (home, mut broken_off) = (chat(&room), 0);
    for pause in [1, 30, 100, 200, 400, 800] {
        let sending = tokio::time::timeout(Duration::from_millis(pause), kuang.matrix().send(&home, "kuang-5-0", what));
        broken_off += usize::from(sending.await.is_err());
        kuang.stop().await;
        kuang.start().await;
        eventually("the room is known", async || kuang.matrix().readers(&home).await.is_ok()).await;
    }
    assert!(broken_off > 1);
    kuang.matrix().send(&home, "kuang-5-0", what).await.unwrap();
    assert_eq!(alice.opens("a.bin").await, bytes);
    kuang.send(&room, "kuang-6-0", "The end").await.unwrap();
    alice.reads("The end").await;
    assert_eq!(alice.files.lock().unwrap().len(), 1);
}

/// It comes through the backup, where another device of the account has put it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_message_whose_key_comes_late_is_answered_once() {
    let alice = Person::sharing("alice", CollectStrategy::OnlyTrustedDevices).await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "one").await;
    alice.say(&room, "two").await;
    let other = alice.room(&[&kuang.id], true, false).await;
    alice.joined_by(&other, &kuang.id).await;
    alice.say(&other, "elsewhere").await;
    kuang.gets("elsewhere").await;
    assert_eq!(kuang.saved().await.len(), 1);
    kuang.stop().await;
    kuang.start().await;

    let keys = tempfile::tempdir().unwrap();
    let file = keys.path().join("keys");
    alice.client.encryption().export_room_keys(file.clone(), "p", |_| true).await.unwrap();
    let http = matrix_sdk::reqwest::Client::builder().no_proxy().build().unwrap();
    let device = Client::builder().homeserver_url(homeserver()).http_client(http).build().await.unwrap();
    device.matrix_auth().login_username(&kuang.id, PASSWORD).send().await.unwrap();
    device.encryption().wait_for_e2ee_initialization_tasks().await;
    let recovery_key = fs::read_to_string(kuang.folder().join("recovery-key")).unwrap();
    device.encryption().recovery().recover(recovery_key.trim()).await.unwrap();
    device.encryption().import_room_keys(file, "p").await.unwrap();
    device.encryption().backups().wait_for_steady_state().await.unwrap();

    kuang.gets("two").await;
    let texts: Vec<_> = kuang.saved().await.into_iter().map(|message| message.text).collect();
    assert_eq!(texts, ["elsewhere", "one", "two"]);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_message_whose_key_never_comes_is_named_to_its_sender_once() {
    let alice = Person::sharing("alice", CollectStrategy::OnlyTrustedDevices).await;
    let mut kuang = Kuang::with(&[&alice], &[], &[], Duration::from_secs(4)).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    kuang.answers().await;
    let sentence = "I could not decrypt a message, because its key has not arrived. Please send it again.";
    alice.say(&room, "one").await;
    alice.reads(sentence).await;
    alice.say(&room, "two").await;
    eventually("both are given up", async || kuang.saved().await.len() == 2).await;
    kuang.send(&room, "kuang-900-0", "The end").await.unwrap();
    alice.reads("The end").await;
    assert_eq!(alice.count(sentence), 1);
    assert_eq!(kuang.f.server.requests().len(), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn in_a_group_only_a_mention_counts_and_others_are_not_quoted() {
    let (alice, bob) = (Person::new("alice").await, Person::new("bob").await);
    let room = alice.room(&[&bob.id], false, true).await;
    eventually("the invitation", async || bob.client.get_room(room.room_id()).is_some()).await;
    let of_bob = bob.client.get_room(room.room_id()).unwrap();
    of_bob.join().await.unwrap();
    let kuang = Kuang::with(&[&alice], &[&bob], &[&room], KEY_LIMIT).await;
    room.invite_user_by_id(&UserId::parse(&kuang.id).unwrap()).await.unwrap();
    alice.joined_by(&room, &kuang.id).await;
    bob.joined_by(&of_bob, &kuang.id).await;
    let secret = bob.say(&of_bob, "What only the others may know").await;
    alice.reads("What only the others may know").await;
    let pill = format!("<a href=\"https://matrix.to/#/{}\">Kuang</a>", kuang.id);
    let say = async |room: &Room, content: Value| {
        room.send_raw("m.room.message", content).await.unwrap();
    };
    let html = |body: &str, html: String| json!({"msgtype": "m.text", "body": body, "format": "org.matrix.custom.html", "formatted_body": html});
    say(&of_bob, html("Kuang: by pill", format!("{pill}: by pill"))).await;
    say(&of_bob, html("quoted", format!("<blockquote>{pill} old</blockquote>quoted"))).await;
    let body = format!("> <{}> What only the others may know\n\nWhat do you say?", bob.id);
    say(
        &room,
        json!({"msgtype": "m.text", "body": body, "m.mentions": {"user_ids": [kuang.id]},
               "m.relates_to": {"m.in_reply_to": {"event_id": secret}}}),
    )
    .await;
    kuang.gets("What do you say?").await;
    let saved = kuang.saved().await;
    let texts: Vec<_> = saved.iter().map(|message| message.text.as_str()).collect();
    assert_eq!(texts, ["Kuang: by pill", "What do you say?"]);
    assert!(saved.iter().all(|message| message.kind == ChatKind::Group && message.quoted.is_none()));
    let elsewhere = Chat { address: "!elsewhere:test".into(), kind: ChatKind::Group, ..chat(&room) };
    assert!(matches!(kuang.matrix().readers(&elsewhere).await, Err(SendError::Never(_))));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn a_gap_longer_than_a_sync_is_filled() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "0").await;
    kuang.gets("0").await;
    kuang.stop().await;
    let numbers: Vec<_> = (0..=170).map(|number| number.to_string()).collect();
    for number in &numbers[1..] {
        alice.say(&room, number).await;
    }
    kuang.start().await;
    kuang.gets("170").await;
    let texts: Vec<_> = kuang.saved().await.into_iter().map(|message| message.text).collect();
    assert_eq!(texts, numbers);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn the_homeserver_is_stopped_for_a_while() {
    let alice = Person::new("alice").await;
    let kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Before").await;
    kuang.gets("Before").await;
    control(&["stop"]);
    kuang.failing("The homeserver cannot be reached").await;
    let sent = kuang.send(&room, "kuang-9-0", "Still here").await;
    assert!(matches!(sent, Err(SendError::Later { .. })), "{sent:?}");
    tokio::time::sleep(Duration::from_secs(10)).await;
    control(&["start"]);
    kuang.connected().await;
    kuang.send(&room, "kuang-9-0", "Still here").await.unwrap();
    alice.reads("Still here").await;
    alice.say(&room, "After").await;
    kuang.gets("After").await;
}

/// With a type that is no text, the SDK gives up the whole sync.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn the_homeserver_is_stopped_and_has_an_odd_message_for_the_device_then() {
    let alice = Person::new("alice").await;
    let mut kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "Before").await;
    kuang.gets("Before").await;
    kuang.stop().await;
    control(&["stop"]);
    let odd = serde_json::json!({"type": 7, "sender": "@eve:elsewhere", "content": {}});
    control(&["to-device", &kuang.id, &odd.to_string()]);
    control(&["start"]);
    let passed_on = kuang.request(reqwest::Method::GET, "sync").await["to_device"]["events"].clone();
    assert!(passed_on.as_array().unwrap().contains(&odd), "{passed_on}");
    // Its key comes in the same sync.
    room.discard_room_key().await.unwrap();
    alice.say(&room, "Together with it").await;
    kuang.start().await;
    kuang.gets("Together with it").await;
    alice.say(&room, "After").await;
    kuang.gets("After").await;
    kuang.send(&room, "kuang-10-0", "Still here").await.unwrap();
    alice.reads("Still here").await;
}

/// The SDK keeps the first one, and fails at the next one because of it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn odd_invitations_cost_no_message() {
    let (alice, eve) = (Person::new("alice").await, Person::new("eve").await);
    let kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    let trap = eve.room(&[], false, false).await;
    for text in ["one", "two", "three"] {
        // The second one mostly comes before the first one is declined.
        for number in 0..2 {
            let odd = serde_json::json!({"membership": "invite", "is_direct": "yes", "number": number});
            trap.send_state_event_raw("m.room.member", &kuang.id, odd).await.unwrap();
            alice.say(&room, &format!("{text} {number}")).await;
            kuang.gets(&format!("{text} {number}")).await;
        }
        eventually("the invitation is declined", async || {
            let state = eve.client.send(get_state_events::v3::Request::new(trap.room_id().to_owned())).await.unwrap();
            let state: Vec<Value> =
                state.room_state.iter().map(|event| event.deserialize_as_unchecked().unwrap()).collect();
            state.iter().any(|event| event["state_key"] == *kuang.id && event["content"]["membership"] == "leave")
        })
        .await;
    }
}

/// What a room names as the one before it is in the invitation, and a homeserver takes for it whatever is written.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs scripts/test-matrix.sh"]
async fn an_invitation_that_names_a_room_of_kuang_costs_only_itself() {
    let (alice, eve) = (Person::new("alice").await, Person::new("eve").await);
    let kuang = Kuang::new(&[&alice], &[]).await;
    let room = alice.room(&[&kuang.id], true, true).await;
    alice.joined_by(&room, &kuang.id).await;
    alice.say(&room, "one").await;
    kuang.gets("one").await;
    for number in 0..2 {
        let mut request = Request::new();
        request.invite = vec![OwnedUserId::try_from(kuang.id.as_str()).unwrap()];
        let before = json!({"predecessor": {"room_id": room.room_id(), "event_id": "$last"}});
        request.creation_content = Some(Raw::new(&before).unwrap().cast_unchecked());
        let trap = eve.client.create_room(request).await.unwrap();
        eventually("the invitation is declined", async || {
            let state = eve.client.send(get_state_events::v3::Request::new(trap.room_id().to_owned())).await.unwrap();
            let state: Vec<Value> =
                state.room_state.iter().map(|event| event.deserialize_as_unchecked().unwrap()).collect();
            state.iter().any(|event| event["state_key"] == *kuang.id && event["content"]["membership"] == "leave")
        })
        .await;
        alice.say(&room, &format!("after {number}")).await;
        kuang.gets(&format!("after {number}")).await;
    }
    let id = UserId::parse(&kuang.id).unwrap();
    let joined = room.members(RoomMemberships::JOIN).await.unwrap();
    assert!(joined.iter().any(|member| member.user_id() == id));
    kuang.send(&room, "kuang-1-0", "Still here").await.unwrap();
    alice.reads("Still here").await;
}
