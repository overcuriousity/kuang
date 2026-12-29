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

use kuang::channels::matrix::{Matrix, MatrixParts};
use kuang::channels::{Arrived, Author, Channel, ChannelName, ChatKind, Part, SendError, State};
use kuang::service::Service;
use kuang::store::Chat;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::api::client::room::create_room::v3::{Request, RoomPreset};
use matrix_sdk::ruma::events::room::encrypted::OriginalSyncRoomEncryptedEvent;
use matrix_sdk::ruma::events::room::message::{
    AddMentions, ForwardThread, OriginalSyncRoomMessageEvent, RoomMessageEventContent,
};
use matrix_sdk::ruma::{OwnedEventId, OwnedUserId, UserId};
use matrix_sdk::{Client, Room, RoomMemberships, RoomState};
use serde_json::Value;
use support::engine::{Fixture, engine_with};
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
    task: JoinHandle<()>,
}

impl Person {
    async fn new(name: &str) -> Self {
        let id = register(name);
        let http = matrix_sdk::reqwest::Client::builder().no_proxy().build().unwrap();
        let client = Client::builder().homeserver_url(homeserver()).http_client(http).build().await.unwrap();
        client.matrix_auth().login_username(&id, PASSWORD).send().await.unwrap();
        let (read, unread) = (Arc::<Mutex<Vec<_>>>::default(), Arc::<AtomicUsize>::default());
        let (reading, failing) = (read.clone(), unread.clone());
        client.add_event_handler(move |event: OriginalSyncRoomMessageEvent| {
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
        Self { client, id, read, unread, task }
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
}

impl Kuang {
    async fn new(owners: &[&Person], guests: &[&Person]) -> Self {
        let id = register("kuang");
        let list = |people: &[&Person]| people.iter().map(|person| person.id.clone()).collect::<Vec<_>>();
        let mut config: kuang::config::Matrix =
            toml::from_str(&format!("homeserver = '{}'\nuser_id = '{id}'\npassword = '{PASSWORD}'", homeserver()))
                .unwrap();
        (config.owners, config.guests) = (list(owners), list(guests));
        let f = engine_with(|settings| settings.matrix = Some(config)).await;
        let mut kuang = Self { service: f.service(), f, id, matrix: None };
        kuang.start().await;
        eventually("the recovery key", async || kuang.folder().join("recovery-key").exists()).await;
        kuang
    }

    fn begin(&mut self) {
        let data = self.f.place.workspace.parent().unwrap().to_owned();
        self.matrix = Matrix::start(MatrixParts { service: self.service.clone(), data });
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
