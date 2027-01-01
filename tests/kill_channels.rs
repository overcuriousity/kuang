//! The real server with both messengers, ended by a real SIGKILL while it takes, answers and sends their messages.
//!
//! The messengers are stand-ins outside of the server: a homeserver in this process, and a program in the place of
//! `signal-cli`. Both keep what they were given to send. `KUANG_KILLS=5` makes five times as many kills at random.

#![cfg(feature = "matrix")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::BuildHasher;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use support::homeserver::{Download, Homeserver, KUANG, PASSWORD, event, joined, said};
use support::model_server::{ModelServer, Reply};
use support::server::{ABREAST, LONGEST, Server, UNCHECKED, assert_at_rest, database, numbers, texts};

const ALICE: &str = "@alice:test";
const BOB: &str = "@bob:test";
const EVE: &str = "@eve:test";
const HOME: &str = "!home:test";
/// Where a voice message waits behind an answer that never ends.
const STUDY: &str = "!study:test";
/// Where a voice message is stopped before anybody has heard it.
const CELLAR: &str = "!cellar:test";
/// Which somebody else comes into while the answer is made.
const OFFICE: &str = "!office:test";
/// Where the first message is `/new`.
const PORCH: &str = "!porch:test";
/// Where a message comes that cannot be read. It is saved before all others of its sync, because it is first by name.
const ATTIC: &str = "!attic:test";
const GARDEN: &str = "!garden:test";
const BOBS: &str = "!bob:test";

const KUANG_NUMBER: &str = "+4915100000000";
const KUANG_ACI: &str = "00000000-0000-4000-8000-000000000000";
const ALICE_NUMBER: &str = "+4915111111111";
const ALICE_ACI: &str = "11111111-1111-4111-8111-111111111111";
const BOB_NUMBER: &str = "+4915122222222";
const BOB_ACI: &str = "22222222-2222-4222-8222-222222222222";
const ALICE_IN_SIGNAL: &str = "user:11111111-1111-4111-8111-111111111111";
const CHOIR: &str = "Y2hvaXI=";
const CHOIR_IN_SIGNAL: &str = "group:Y2hvaXI=";

const NOT_FOR_GUESTS: &str = "plan.txt was not taken, because only the owner can send files here.";
const ODD: &str = "I could not read a message, because it is written in a form that I do not know. Please send it again \
                   in another way.";
/// How long before a kill a line of Signal may have come that is lost with it. Saving takes milliseconds.
const JUST_NOW: Duration = Duration::from_secs(2);
/// More bytes than one recording has in any form, and fewer than the next longer one.
const BETWEEN_RECORDINGS: [usize; 2] = [30_000, 150_000];
const DROPPED: &str = "Stopped. The message that I was still reading gets no answer.";

/// Several paragraphs of about 500 bytes, each unlike all others.
fn long(about: &str, paragraphs: usize) -> String {
    let paragraph = |n| format!("{n}. {}", format!("What there is to say about {about}, part {n}. ").repeat(9));
    (1..=paragraphs).map(|n| paragraph(n).trim_end().to_owned()).collect::<Vec<_>>().join("\n\n")
}

/// In one piece. Split into words, a long text would take most of the time of the test.
fn whole(delta: &Value, reason: &str) -> Reply {
    let events = [
        json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]}),
    ];
    Reply::Status(200, events.map(|event| format!("data: {event}\n\n")).concat() + "data: [DONE]\n\n")
}

/// What the model says to whom. It goes only by what it is asked, because it is asked again after a kill.
fn model(request: &Value, homeserver: &Homeserver) -> (Duration, Reply) {
    let messages = request["messages"].as_array().unwrap();
    let last = messages.iter().rposition(|message| message["role"] == "user").unwrap();
    let asked = messages[last]["content"].as_str().unwrap();
    let has_sent = messages[last..].iter().any(|message| message["role"] == "tool");
    let sends = |path: &str, caption: String| {
        let args = json!({"path": path, "caption": caption}).to_string();
        let call = json!({"index": 0, "id": path, "type": "function",
                          "function": {"name": "send_file", "arguments": args}});
        whole(&json!({"tool_calls": [call]}), "tool_calls")
    };
    let says = |text: &str| whole(&json!({"content": text}), "stop");
    let answer = match asked {
        // Together with the question before it, which was stopped.
        _ if asked.ends_with("Water the roses.") => says("The roses are watered."),
        _ if asked.starts_with("Count all the stars.") => return (Duration::from_secs(600), Reply::Empty),
        _ if asked.starts_with("Is the office ours?") => {
            homeserver.room(OFFICE, &[(KUANG, "join"), (ALICE, "join"), (EVE, "join")]);
            says("Only you can read this.")
        }
        _ if asked.starts_with("Send me the report.") && !has_sent => sends("report.txt", long("the report", 60)),
        _ if asked.starts_with("Send me the list.") && !has_sent => sends("list.txt", long("the list", 15)),
        _ if asked.starts_with("Tell me all about Bonn.") => says(&long("Bonn", 140)),
        _ if asked.starts_with("Tell me all about Cologne.") => says(&long("Cologne", 30)),
        _ => {
            let (_, answer) = ANSWERS.iter().find(|(question, _)| asked.starts_with(question)).expect(asked);
            says(answer)
        }
    };
    (Duration::from_millis(60), answer)
}

const ANSWERS: [(&str, &str); 10] = [
    ("[SYSTEM EVENT] New conversation started.", "I am ready."),
    ("Hello from Matrix.", "Hello Alice, in Matrix."),
    ("Read my notes.", "I have read the notes."),
    ("Send me the report.", "That was the report."),
    ("@kuang:test what is two and two?", "It is four."),
    ("Hello from Signal.", "Hello Alice, in Signal."),
    ("Read my recipe.", "I have read the recipe."),
    ("[Voice message] Feed the cat.", "The cat is fed."),
    ("Send me the list.", "That was the list."),
    ("who sings?", "Everybody sings."),
];

/// Mono, 8000 samples a second.
fn recording(seconds: f32) -> Vec<u8> {
    let samples = (0..(seconds * 8000.0) as u32).map(|n| ((n as f32 / 3.0).sin() * 9000.0) as i16);
    let samples: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
    let length = samples.len() as u32;
    let mut wave = b"RIFF".to_vec();
    wave.extend((36 + length).to_le_bytes());
    wave.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    wave.extend(8000_u32.to_le_bytes());
    wave.extend(16000_u32.to_le_bytes());
    wave.extend(b"\x02\0\x10\0data");
    wave.extend(length.to_le_bytes());
    wave.extend(samples);
    wave
}

/// The server that transcribes. It says nothing about the long recording before Kuang has stopped the answer before it,
/// and nothing about the longest before that itself is stopped.
struct Ears {
    homeserver: Arc<Homeserver>,
    /// How often it was asked about each recording, the shortest first.
    asked: Mutex<[usize; 3]>,
}

async fn listen(State(ears): State<Arc<Ears>>, body: Bytes) -> String {
    let place = BETWEEN_RECORDINGS.iter().filter(|size| body.len() > **size).count();
    ears.asked.lock().unwrap()[place] += 1;
    if let Some(room) = [None, Some(STUDY), Some(CELLAR)][place] {
        while !gone_in_matrix(&ears.homeserver, room).iter().any(|text| text.starts_with("Stopped.")) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let text = ["Feed the cat.", "Water the roses.", "Nobody hears this."][place];
    json!({"text": text}).to_string()
}

fn matrix_file(id: &str, sender: &str, name: &str, text: &str) -> Value {
    let content = json!({"msgtype": "m.file", "body": text, "filename": name, "url": format!("mxc://test/{id}"),
                         "info": {"mimetype": "text/plain", "size": 5}});
    event(&format!("${id}"), sender, content)
}

/// What Alice does with the first answer once it is there, each in a sync of its own: two thumbs, of which she takes the
/// second one away.
const REACTIONS: [&str; 3] = ["$up", "$down", "$undone"];

fn reaction(id: &str, answer: &str) -> Value {
    let thumb = |key: &str| {
        ("m.reaction", json!({"m.relates_to": {"rel_type": "m.annotation", "event_id": answer, "key": key}}))
    };
    let (kind, content) = match id {
        "$up" => thumb("👍"),
        "$down" => thumb("👎"),
        _ => ("m.room.redaction", json!({"redacts": "$down"})),
    };
    let mut made = event(id, ALICE, content);
    made["type"] = kind.into();
    made
}

/// What each sync of Matrix brings, by room.
fn syncs() -> [Vec<(&'static str, Value)>; 4] {
    let voice = |name: &str| {
        json!({"msgtype": "m.audio", "body": format!("{name}.wav"), "url": format!("mxc://test/{name}"),
               "info": {"mimetype": "audio/wav", "size": 5}, "org.matrix.msc3245.voice": {}})
    };
    let mention = json!({"msgtype": "m.text", "body": format!("{KUANG} what is two and two?"),
                         "m.mentions": {"user_ids": [KUANG]}});
    [
        vec![
            (HOME, said("$hello", ALICE, "Hello from Matrix.")),
            (STUDY, said("$count", ALICE, "Count all the stars.")),
            (OFFICE, said("$office", ALICE, "Is the office ours?")),
            (PORCH, said("$new", ALICE, "/new")),
        ],
        vec![
            (HOME, matrix_file("notes", ALICE, "notes.txt", "Read my notes.")),
            (STUDY, event("$voice", ALICE, voice("roses"))),
            (CELLAR, event("$hum", ALICE, voice("hum"))),
            (GARDEN, event("$sum", BOB, mention)),
            (ATTIC, event("$odd", ALICE, json!({"msgtype": "m.file", "body": "odd.txt", "url": 7}))),
        ],
        vec![
            (HOME, said("$report", ALICE, "Send me the report.")),
            (STUDY, said("$stop", ALICE, "/stop")),
            (CELLAR, said("$hush", ALICE, "/stop")),
        ],
        vec![
            (HOME, said("$bonn", ALICE, "Tell me all about Bonn.")),
            (BOBS, matrix_file("plan", BOB, "plan.txt", "plan.txt")),
        ],
    ]
}

fn signal_line((number, aci, name): (&str, &str, &str), at: i64, more: Value) -> String {
    let mut data = json!({"timestamp": at});
    data.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    let envelope = json!({"source": number, "sourceNumber": number, "sourceUuid": aci, "sourceName": name,
                          "sourceDevice": 1, "timestamp": at, "dataMessage": data});
    let params = json!({"subscription": 0, "result": {"envelope": envelope, "account": KUANG_NUMBER}});
    json!({"jsonrpc": "2.0", "method": "receive", "params": params}).to_string() + "\n"
}

fn attachment(id: &str, mime: &str, is_voice: bool) -> Value {
    json!({"contentType": mime, "filename": id, "id": id, "size": 5, "isVoiceNote": is_voice})
}

/// What Signal brings, each with the name under which it is saved.
fn lines() -> Vec<(String, String)> {
    let alice = (ALICE_NUMBER, ALICE_ACI, "Alice");
    let file = |id: &str, mime: &str, is_voice: bool| json!([attachment(id, mime, is_voice)]);
    let mention = json!([{"name": KUANG_NUMBER, "number": KUANG_NUMBER, "uuid": KUANG_ACI, "start": 0, "length": 1}]);
    let of_alice = [
        json!({"message": "Hello from Signal."}),
        json!({"message": "Read my recipe.", "attachments": file("recipe.txt", "text/plain", false)}),
        json!({"message": null, "attachments": file("cat.wav", "audio/wav", true)}),
        json!({"message": "Send me the list."}),
        json!({"message": "Tell me all about Cologne."}),
    ];
    let at = |n: usize| 1_798_000_000_000 + n as i64;
    let mut lines: Vec<_> = of_alice
        .into_iter()
        .enumerate()
        .map(|(n, data)| (format!("{ALICE_ACI}:{}", at(n)), signal_line(alice, at(n), data)))
        .collect();
    let in_group = json!({"message": "\u{fffc} who sings?", "mentions": mention,
                          "groupInfo": {"groupId": CHOIR, "groupName": "Choir", "type": "DELIVER"}});
    lines.insert(2, (format!("{BOB_ACI}:{}", at(9)), signal_line((BOB_NUMBER, BOB_ACI, "Bob"), at(9), in_group)));
    lines
}

/// The files that the owner has sent, all of which are put into the workspace.
const OF_OWNER: [&str; 4] = ["cat.wav", "notes.txt", "recipe.txt", "roses.wav"];

/// What each chat is told, message by message. A file is its name and what stands under it.
fn expected() -> Vec<(&'static str, Vec<String>)> {
    use kuang::channels::format::{cut_for_matrix, cut_for_signal};
    let file = |name: &str, captions: Vec<String>| {
        let mut captions = captions.into_iter();
        std::iter::once(format!("[{name}] {}", captions.next().unwrap())).chain(captions).collect::<Vec<_>>()
    };
    let one = |text: &str| vec![text.to_owned()];
    let (report, list) = (cut_for_matrix(&long("the report", 60)), cut_for_signal(&long("the list", 15)));
    let (bonn, cologne) = (cut_for_matrix(&long("Bonn", 140)), cut_for_signal(&long("Cologne", 30)));
    assert_eq!([report.len(), list.len(), bonn.len(), cologne.len()], [2, 2, 3, 3]);
    let home = [
        one("Hello Alice, in Matrix."),
        one("I have read the notes."),
        file("report.txt", report),
        one("That was the report."),
        bonn,
    ];
    let signal = [
        one("Hello Alice, in Signal."),
        one("I have read the recipe."),
        one("The cat is fed."),
        file("list.txt", list),
        one("That was the list."),
        cologne,
    ];
    vec![
        (HOME, home.concat()),
        (STUDY, [one("Stopped."), one("The roses are watered.")].concat()),
        (CELLAR, one(DROPPED)),
        (OFFICE, Vec::new()),
        (PORCH, one("I am ready.")),
        (ATTIC, one(ODD)),
        (GARDEN, one("It is four.")),
        (BOBS, one(NOT_FOR_GUESTS)),
        (ALICE_IN_SIGNAL, signal.concat()),
        (CHOIR_IN_SIGNAL, one("Everybody sings.")),
    ]
}

/// Each message that the homeserver was given, once for each time: the room, the transaction and the content.
fn given_to_matrix(homeserver: &Homeserver) -> Vec<(String, String, Value)> {
    let sent = homeserver.asked("/send/").into_iter().map(|asked| {
        let parts: Vec<&str> = asked.path.split('/').collect();
        let ["rooms", room, "send", _, transaction] = parts[..] else { panic!("{asked:?}") };
        (room.to_owned(), transaction.to_owned(), asked.body)
    });
    sent.collect()
}

fn text_of(content: &Value) -> String {
    let body = content["body"].as_str().unwrap();
    content["filename"].as_str().map_or_else(|| body.to_owned(), |name| format!("[{name}] {body}"))
}

/// What the room shows. The same transaction is shown once.
fn gone_in_matrix(homeserver: &Homeserver, room: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let sent = given_to_matrix(homeserver).into_iter();
    let shown = sent.filter(|(of, transaction, _)| of == room && seen.insert(transaction.clone()));
    shown.map(|(_, _, content)| text_of(&content)).collect()
}

/// A server with both messengers, which stay when it is killed.
struct World {
    homeserver: Arc<Homeserver>,
    ears: Arc<Ears>,
    model: ModelServer,
    /// Of the program in the place of `signal-cli`.
    signal: tempfile::TempDir,
    server: Server,
    /// How many lines the program had printed at the last kill.
    printed: usize,
    /// How often a kill has cost what `signal-cli` had handed over and Kuang had not saved.
    lost: usize,
    /// How long before the kill the oldest of those lines was printed.
    oldest: Duration,
}

async fn world() -> World {
    let homeserver = Arc::new(Homeserver::start().await);
    for room in [HOME, STUDY, CELLAR, OFFICE, PORCH, ATTIC] {
        homeserver.room(room, &[(KUANG, "join"), (ALICE, "join")]);
    }
    homeserver.room(BOBS, &[(KUANG, "join"), (BOB, "join")]);
    homeserver.room(GARDEN, &[(KUANG, "join"), (ALICE, "join"), (BOB, "join"), (EVE, "join")]);
    for (number, events) in syncs().into_iter().enumerate() {
        let next = format!("s{}", number + 1);
        let mut sync = joined(&next, HOME, &[], json!({"limited": false}));
        for (room, event) in events {
            sync["rooms"]["join"][room] = json!({"timeline": {"limited": false, "events": [event]},
                                                 "state": {"events": []}});
        }
        homeserver.give(&format!("s{number}"), sync);
    }
    let first = syncs().len();
    let server = homeserver.clone();
    tokio::spawn(async move {
        let answer = loop {
            if let Some(answer) = server.event_of("Hello Alice, in Matrix.") {
                break answer;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        for (number, id) in (first..).zip(REACTIONS) {
            let events = [reaction(id, &answer)];
            server.give_events(&format!("s{number}"), &format!("s{}", number + 1), HOME, &events);
        }
    });
    for (id, bytes) in [
        ("notes", b"Milk and bread.".to_vec()),
        ("roses", recording(3.0)),
        ("hum", recording(12.0)),
        ("plan", b"A plan.".to_vec()),
    ] {
        homeserver.media(id, Download::Bytes(bytes));
    }

    let ears = Arc::new(Ears { homeserver: homeserver.clone(), asked: Mutex::default() });
    let app = Router::new().fallback(listen).with_state(ears.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.2:0").await.unwrap();
    let transcription = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let signal = tempfile::tempdir().unwrap();
    let program = signal.path().join("signal-cli");
    symlink(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_signal_cli.py"), &program).unwrap();
    let numbers = json!({ALICE_NUMBER: ALICE_ACI, BOB_NUMBER: BOB_ACI, KUANG_NUMBER: KUANG_ACI});
    fs::write(signal.path().join("numbers"), numbers.to_string()).unwrap();
    fs::write(signal.path().join("say"), lines().into_iter().map(|(_, line)| line).collect::<String>()).unwrap();

    let model = ModelServer::start().await;
    let asked = homeserver.clone();
    model.follow_with(move |request| self::model(request, &asked));
    let more = format!(
        "{UNCHECKED}[app.matrix]\nhomeserver = '{}'\nuser_id = '{KUANG}'\npassword = '{PASSWORD}'\n\
         owners = ['{ALICE}']\nguests = ['{BOB}']\ngroups = ['{GARDEN}']\n[app.signal]\naccount = '{KUANG_NUMBER}'\n\
         owners = ['{ALICE_NUMBER}']\nguests = ['{BOB_NUMBER}']\ngroups = ['{CHOIR}']\ncommand = '{}'\n\
         [app.transcription]\nbase_url = '{transcription}'\nmodel = 'w'\n",
        homeserver.url(),
        program.display()
    );
    let server = Server::with(&model, &more).await;
    let data = server.dir.path().join("data");
    let (workspace, attachments) = (data.join("workspace"), data.join("signal/attachments"));
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&attachments).unwrap();
    fs::write(workspace.join("report.txt"), "All is well.\n").unwrap();
    fs::write(workspace.join("list.txt"), "Milk.\n").unwrap();
    fs::write(attachments.join("recipe.txt"), "Flour and water.\n").unwrap();
    fs::write(attachments.join("cat.wav"), recording(0.5)).unwrap();
    World { homeserver, ears, model, signal, server, printed: 0, lost: 0, oldest: Duration::ZERO }
}

impl World {
    /// Until nothing is left to do.
    async fn settled(&self) {
        let pool = database(&self.server.file(), true).await;
        let start = Instant::now();
        while numbers(&pool, SETTLED).await != [1] {
            if start.elapsed() > LONGEST {
                panic!("not settled: {:#?}", texts(&pool, OPEN).await);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        pool.close().await;
    }

    /// Each message that Signal was given, once for each time.
    fn gone_in_signal(&self, address: &str) -> Vec<String> {
        let log = fs::read_to_string(self.signal.path().join("log")).unwrap_or_default();
        let entries = log.lines().map(|line| serde_json::from_str::<Value>(line).unwrap());
        let params = entries.filter(|entry| entry["request"]["method"] == "send");
        let params = params.map(|entry| entry["request"]["params"].clone());
        let to = |params: &Value| match params["groupId"].as_str() {
            Some(group) => format!("group:{group}"),
            None => format!("user:{}", params["recipient"][0].as_str().unwrap()),
        };
        let text = |params: Value| {
            let text = params["message"].as_str().unwrap_or_default();
            let Some(file) = params["attachment"][0].as_str() else { return text.to_owned() };
            let name = file.split_once("filename=").unwrap().1.split_once(';').unwrap().0;
            format!("[{}] {text}", percent_encoding::percent_decode_str(name).decode_utf8().unwrap())
        };
        params.filter(|params| to(params) == address).map(text).collect()
    }

    /// How many different messages each chat has got. They are the first ones of what it is to be told, in that order.
    /// One comes a second time only in Signal, right behind the first time, and at most `again` times in each chat,
    /// once for each kill.
    fn gone(&self, again: usize, about: &str) -> BTreeMap<&'static str, usize> {
        let mut contents: BTreeMap<String, Value> = BTreeMap::new();
        for (_, transaction, mut content) in given_to_matrix(&self.homeserver) {
            // A file is uploaded again, and what comes second is not shown.
            content.as_object_mut().unwrap().remove("url");
            let first = contents.entry(transaction).or_insert_with(|| content.clone());
            assert_eq!(*first, content, "another message under the same name: {about}");
        }
        let mut counts = BTreeMap::new();
        for (address, expected) in expected() {
            let gone = if address.starts_with('!') {
                gone_in_matrix(&self.homeserver, address)
            } else {
                self.gone_in_signal(address)
            };
            let (mut count, mut repeated) = (0, 0);
            for text in gone {
                if !address.starts_with('!') && count > 0 && text == expected[count - 1] {
                    repeated += 1;
                    continue;
                }
                assert_eq!(Some(&text), expected.get(count), "number {count} in {address}: {about}");
                count += 1;
            }
            assert!(repeated <= again, "{repeated} messages came twice in {address}: {about}");
            counts.insert(address, count);
        }
        counts
    }

    /// What `signal-cli` has printed and Kuang has not saved is lost, because the program forgets it. So its senders
    /// have to write it again, as they do here. It can only be the last lines, and only what has come just now.
    async fn write_again_in_signal(&mut self, pool: &SqlitePool, killed_at: SystemTime, about: &str) {
        let printed = fs::read_to_string(self.signal.path().join("said")).unwrap_or_default().len();
        let all = fs::read_to_string(self.signal.path().join("say")).unwrap();
        let saved = texts(pool, "SELECT event FROM received WHERE channel = 'signal'").await;
        let events: BTreeMap<String, String> = lines().into_iter().map(|(event, line)| (line, event)).collect();
        let is_saved = |line: &str| saved.contains(&events[&format!("{line}\n")]);
        let mut lines: Vec<&str> = all.lines().collect();
        let since_start = &lines[self.printed..printed];
        let lost: Vec<&str> = since_start.iter().copied().skip_while(|line| is_saved(line)).collect();
        assert!(!lost.iter().any(|line| is_saved(line)), "one was saved before those that came earlier: {about}");
        if let Some(first) = printed.checked_sub(lost.len()).filter(|_| !lost.is_empty()) {
            let times = fs::read_to_string(self.signal.path().join("printed")).unwrap();
            let at = UNIX_EPOCH + Duration::from_secs_f64(times.lines().nth(first).unwrap().parse().unwrap());
            // Until it has noticed the kill, the program can print more.
            let before = killed_at.duration_since(at).unwrap_or_default();
            assert!(before < JUST_NOW, "a line of Signal was not saved {before:?} after it had come: {about}");
            self.lost += 1;
            self.oldest = self.oldest.max(before);
        }
        self.printed = printed;
        // Before the others, or a later message of a chat would come before an earlier one.
        lines.splice(printed..printed, lost);
        fs::write(self.signal.path().join("say"), lines.join("\n") + "\n").unwrap();
    }
}

const SETTLED: &str = "SELECT 23 = (SELECT COUNT(*) FROM received)
    AND NOT EXISTS (SELECT 1 FROM received WHERE state = 'new')
    AND NOT EXISTS (SELECT 1 FROM runs WHERE ended_at IS NULL)
    AND 20 = (SELECT COUNT(*) FROM outbox)
    AND NOT EXISTS (SELECT 1 FROM outbox WHERE state IN ('waiting','sending'))";

/// All that there is, for a failure.
const OPEN: &str = "SELECT 'received ' || event || ' ' || state || ' ' || tries FROM received
    UNION ALL SELECT 'run ' || id || ' ' || status || ' ' || COALESCE(error, '') FROM runs
    UNION ALL SELECT 'outbox ' || o.id || ' ' || c.address || ' ' || o.kind || ' ' || o.state || ' ' || o.part || ' '
                     || COALESCE(o.error, '') FROM outbox o JOIN chats c ON c.id = o.chat_id";

/// What there must never be, whenever the server is killed. Each gives the rows that are half there.
const HALF_DONE: [(&str, &str); 17] = [
    (
        "a chat without a message",
        "SELECT address FROM chats c WHERE NOT EXISTS (SELECT 1 FROM received WHERE chat_id = c.id)",
    ),
    (
        "a thread without its chat",
        "SELECT name FROM threads WHERE origin IN ('matrix','signal') AND id NOT IN (SELECT thread_id FROM chats)",
    ),
    (
        "a question that no message is done with",
        "SELECT content FROM messages m WHERE role = 'user' AND NOT hidden
           AND 1 <> (SELECT COUNT(*) FROM received WHERE message_id = m.id AND state = 'done')",
    ),
    (
        "a message that is done with, but has neither a run nor an answer",
        "SELECT address FROM chats c
         WHERE (SELECT COUNT(*) FROM received WHERE chat_id = c.id AND state <> 'new' AND message_id IS NULL
                  AND event NOT IN ('$new','$hum','$up','$down','$undone'))
            <> (SELECT COUNT(*) FROM outbox WHERE chat_id = c.id AND kind = 'reply')",
    ),
    (
        "a message that was dropped by a command that is not done with, or the other way round",
        "SELECT 'the voice message' WHERE EXISTS (SELECT 1 FROM received WHERE event = '$hum' AND state = 'declined')
           <> EXISTS (SELECT 1 FROM received WHERE event = '$hush' AND state = 'done')",
    ),
    (
        "a new start that is not noted, or is noted but not made",
        "SELECT r.state || ' ' || COUNT(m.id) FROM received r JOIN chats c ON c.id = r.chat_id
         LEFT JOIN messages m ON m.thread_id = c.thread_id AND m.role = 'user'
         WHERE r.event = '$new' GROUP BY r.id HAVING COUNT(m.id) <> (r.state = 'done')",
    ),
    (
        "a question without all of its files",
        "SELECT r.event FROM received r WHERE r.state = 'done' AND r.message_id IS NOT NULL
           AND json_array_length(r.content, '$.media') <> (SELECT COUNT(*) FROM files WHERE message_id = r.message_id)",
    ),
    ("a file of nothing", "SELECT name FROM files WHERE (message_id IS NULL) = (step_id IS NULL)"),
    (
        "a call that has sent its file, but not all of it is noted",
        "SELECT s.input ->> '$.path' || ' ' || s.status FROM steps s WHERE s.name = 'send_file'
           AND ((s.status = 'done') <> EXISTS (SELECT 1 FROM files WHERE step_id = s.id)
             OR s.status = 'done' AND NOT EXISTS
                (SELECT 1 FROM messages WHERE run_id = s.run_id AND call_id = s.call_id AND role = 'tool'))
         UNION ALL SELECT m.call_id FROM messages m WHERE m.role = 'tool' AND NOT EXISTS
           (SELECT 1 FROM steps WHERE run_id = m.run_id AND call_id = m.call_id AND status = 'done')",
    ),
    (
        "an answer that its chat was told, but is not told",
        "SELECT m.content FROM messages m JOIN chats c ON c.thread_id = m.thread_id
         WHERE m.role = 'assistant' AND m.tool_calls IS NULL AND m.id <= c.told_message
           AND NOT EXISTS (SELECT 1 FROM outbox WHERE chat_id = c.id AND kind = 'answer' AND item = m.id)",
    ),
    (
        "a file that its chat was told of, but is not sent",
        "SELECT f.name FROM files f JOIN steps s ON s.id = f.step_id JOIN chats c ON c.thread_id = f.thread_id
         JOIN messages m ON m.run_id = s.run_id AND m.call_id = s.call_id
         WHERE m.id <= c.told_message
           AND NOT EXISTS (SELECT 1 FROM outbox WHERE chat_id = c.id AND kind = 'file' AND item = f.id)",
    ),
    (
        "what goes out to a chat that is not noted as told",
        "SELECT o.kind || ' ' || o.item FROM outbox o JOIN chats c ON c.id = o.chat_id
         WHERE o.kind = 'answer' AND o.item > c.told_message
            OR o.kind = 'file' AND (SELECT MAX(m.id) FROM files f JOIN steps s ON s.id = f.step_id
                                    JOIN messages m ON m.run_id = s.run_id AND m.call_id = s.call_id
                                    WHERE f.id = o.item) > c.told_message",
    ),
    (
        "a text of a recording that nobody needs any more",
        "SELECT event FROM received WHERE state <> 'new' AND heard IS NOT NULL",
    ),
    (
        "what has gone in part, but is not noted as begun",
        "SELECT kind || ' ' || item FROM outbox WHERE part > 0 AND state = 'waiting' AND tries = 0",
    ),
    (
        "a thumb that is dealt with, but neither counts nor waits for its message to be noted",
        "SELECT event FROM received r WHERE event = '$up' AND state = 'done'
           AND NOT EXISTS (SELECT 1 FROM thumbs t JOIN runs ON runs.id = t.run_id
                           WHERE t.received_id = r.id AND runs.verdict_source = 'owner')
           AND NOT EXISTS (SELECT 1 FROM early_reactions WHERE received_id = r.id)",
    ),
    (
        "a thumb that is still there after it was taken away, or that waits for nothing",
        "SELECT 'the second thumb' FROM received d JOIN received u ON u.event = '$undone' AND u.state = 'done'
         WHERE d.event = '$down' AND (EXISTS (SELECT 1 FROM thumbs WHERE received_id = d.id)
                                      OR EXISTS (SELECT 1 FROM early_reactions WHERE received_id = d.id))
         UNION ALL SELECT 'one that waits' FROM early_reactions e
         WHERE EXISTS (SELECT 1 FROM sent_parts s WHERE s.chat_id = e.chat_id AND s.event = e.event)",
    ),
    (
        "a part whose event is not known, so that a thumb at it would say nothing",
        "SELECT o.kind || ' ' || o.item FROM outbox o JOIN chats c ON c.id = o.chat_id
         WHERE c.channel = 'matrix' AND o.part <> (SELECT COUNT(*) FROM sent_parts WHERE outbox_id = o.id)",
    ),
];

/// What holds at every moment.
async fn assert_nothing_half_done(pool: &SqlitePool, world: &World, again: usize, about: &str) {
    for (what, sql) in HALF_DONE {
        assert_eq!(texts(pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    // The position and what is before it.
    let position = texts(pool, "SELECT position FROM channel_state WHERE channel = 'matrix'").await;
    let read: usize = position.first().map_or(0, |at| at.rsplit_once(" s").unwrap().1.parse().unwrap());
    let (syncs, last) = (syncs(), read.saturating_sub(syncs().len()));
    let messages = syncs.iter().take(read).flatten().map(|(_, event)| event["event_id"].as_str().unwrap());
    let brought: BTreeSet<String> = messages.chain(REACTIONS.into_iter().take(last)).map(str::to_owned).collect();
    let mut saved = texts(pool, "SELECT event FROM received WHERE channel = 'matrix'").await;
    // One that cannot be read is saved before the others, and comes again with them.
    saved.retain(|event| event != "$odd" || brought.contains(event));
    assert_eq!(saved.into_iter().collect::<BTreeSet<_>>(), brought, "up to {position:?}: {about}");

    // What has gone is noted, but for the last part, and that is noted as on its way, or as tried before: after a kill
    // it waits for another try if the messenger is not connected yet.
    let counts = world.gone(again, about);
    let noted: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT c.address, SUM(o.part), SUM(o.state = 'sending' OR o.state = 'waiting' AND o.tries > 0)
         FROM outbox o JOIN chats c ON c.id = o.chat_id
         GROUP BY c.id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    for (address, count) in counts {
        let noted = noted.iter().find(|(of, ..)| of == address);
        let (parts, sending) = noted.map_or((0, 0), |(_, parts, sending)| (*parts as usize, *sending as usize));
        assert!((parts..=parts + sending).contains(&count), "{count} of {parts} in {address}, {sending}: {about}");
    }
    for (_, transaction, _) in given_to_matrix(&world.homeserver) {
        let id: i64 = transaction.split('-').nth(1).unwrap().parse().unwrap();
        let begun = "SELECT state IN ('sending','sent') OR tries > 0 FROM outbox WHERE id = ?";
        let is_begun: Option<bool> = sqlx::query_scalar(begun).bind(id).fetch_optional(pool).await.unwrap();
        assert_eq!(is_begun, Some(true), "{transaction} has gone, but was not begun: {about}");
    }
}

/// Everything was done once.
async fn assert_done_once(pool: &SqlitePool, world: &World, kills: usize, about: &str) {
    // Once a message has gone, the session is saved together with its keys, and no kill costs it.
    let asked = world.homeserver.asked("").into_iter().map(|asked| (asked.method, asked.path));
    let after_first = asked.skip_while(|(_, path)| !path.contains("/send/"));
    let signed_in = after_first.filter(|(method, path)| method == "POST" && path == "login").count();
    assert_eq!(signed_in, 0, "signed in to Matrix again: {about}");
    assert_at_rest(pool, about).await;
    assert_nothing_half_done(pool, world, kills, about).await;
    let counts = world.gone(kills, about);
    for (address, expected) in expected() {
        assert_eq!(counts[address], expected.len(), "{address}: {about}");
    }
    let received = "SELECT state || ' ' || COUNT(*) FROM received GROUP BY state ORDER BY 1";
    assert_eq!(texts(pool, received).await, ["declined 3", "done 20"], "{about}");
    let judged =
        "SELECT r.verdict || ' ' || r.verdict_source || ' ' || (SELECT COUNT(*) FROM thumbs) || ' ' || m.content
                  FROM runs r JOIN messages m ON m.run_id = r.id AND m.role = 'assistant' WHERE r.verdict <> 'unknown'";
    assert_eq!(texts(pool, judged).await, ["met owner 1 Hello Alice, in Matrix."], "{about}");
    let runs = "SELECT status || ' ' || COUNT(*) FROM runs GROUP BY status ORDER BY 1";
    assert_eq!(texts(pool, runs).await, ["cancelled 1", "done 14"], "{about}");
    let parcels = "SELECT c.address || ' ' || o.state FROM outbox o JOIN chats c ON c.id = o.chat_id
                   WHERE o.state <> 'sent'";
    assert_eq!(texts(pool, parcels).await, [format!("{OFFICE} failed")], "{about}");
    let why = "SELECT error FROM outbox WHERE state = 'failed'";
    let why = texts(pool, why).await.remove(0);
    assert_eq!(why, "Others can read in this room now, and it is not in app.matrix.groups.", "{about}");
    let files = "SELECT name FROM files ORDER BY name";
    let names = ["cat.wav", "list.txt", "notes.txt", "recipe.txt", "report.txt", "roses.wav"];
    assert_eq!(texts(pool, files).await, names, "{about}");
    let data = world.server.dir.path().join("data");
    // Nothing besides, of a recording that was kept and then heard again.
    let known = texts(pool, "SELECT sha256 FROM files").await.into_iter().collect::<BTreeSet<_>>();
    assert_eq!(kept(&data.join("files")).into_keys().collect::<BTreeSet<_>>(), known, "{about}");
    // Also those that were put there before a kill and again after it.
    let inbox = fs::read_dir(data.join("workspace/inbox")).unwrap();
    let mut inbox: Vec<String> = inbox
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.'))
        .map(|name| name.splitn(4, '-').nth(3).unwrap().to_owned())
        .collect();
    inbox.sort();
    assert_eq!(inbox, OF_OWNER, "{about}");
    // A kill can come just before one is deleted.
    let attachments = kept(&data.join("signal/attachments"));
    assert!(attachments.len() <= kills, "{:?}: {about}", attachments.keys());
}

/// The files of a folder by their names, without those that were cut off while they were written.
fn kept(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let files = fs::read_dir(folder).into_iter().flatten().map(|entry| entry.unwrap());
    let named = files.map(|file| (file.file_name().into_string().unwrap(), file.path()));
    named.filter(|(name, _)| !name.starts_with('.')).map(|(name, path)| (name, fs::read(path).unwrap())).collect()
}

/// When a server is killed, counted from its start.
#[derive(Clone, Copy, Debug)]
enum Kill {
    After(Duration),
    /// As soon as this query gives 1.
    When(&'static str),
    /// Once the server that transcribes was asked about the recording that waits for the `/stop`.
    WhileItListens,
    /// Once the first room has shown so many messages, which Kuang may not know yet.
    Shown(usize),
    /// Once this line is in the log.
    Logged(&'static str),
    /// The same, because the database refuses the last part of what is saved. That is how a kill
    /// between two parts would leave it if they were not one transaction.
    Refused(&'static [&'static str], &'static str),
}

const NOT_SAVED: &str = "messages from Matrix could not be saved";
const NOT_SAVED_IN_SIGNAL: &str = "a message from Signal could not be saved";
const NOT_DONE: &str = "the work for this chat has failed";
const NOT_TOLD: &str = "this chat cannot be told what is new";

const NO_POSITION: &str = "CREATE TRIGGER refuse BEFORE INSERT ON channel_state WHEN NEW.position LIKE '% s2'
                           BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_MESSAGE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON received WHEN NEW.channel = 'matrix'
                          BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_MESSAGE_IN_SIGNAL: &str = "CREATE TRIGGER refuse BEFORE INSERT ON received WHEN NEW.channel = 'signal'
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NOT_ACCEPTED: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF state ON received
                              WHEN NEW.state = 'done' AND NEW.message_id IS NOT NULL
                            BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_RUN_OF_VOICE: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF state ON received
                                 WHEN NEW.state = 'done' AND OLD.heard IS NOT NULL
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_FILE_OF_MESSAGE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON files WHEN NEW.message_id IS NOT NULL
                                  BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_REASON: &str = "CREATE TRIGGER refuse BEFORE INSERT ON outbox
                           WHEN NEW.kind = 'reply' AND (SELECT kind FROM chats WHERE id = NEW.chat_id) = 'guest'
                         BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_TO_STOP: &str = "CREATE TRIGGER refuse BEFORE INSERT ON outbox
                                   WHEN NEW.kind = 'reply'
                                     AND (SELECT address FROM chats WHERE id = NEW.chat_id) = '!study:test'
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NOTHING_DROPPED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON outbox
                                 WHEN (SELECT address FROM chats WHERE id = NEW.chat_id) = '!cellar:test'
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_SENTENCE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON outbox
                             WHEN (SELECT address FROM chats WHERE id = NEW.chat_id) = '!attic:test'
                           BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NEW_NOT_DONE: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF state ON received WHEN NEW.event = '$new'
                            BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NOT_NOTED_WHAT_STOPS: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF message_id ON received
                                      WHEN NEW.event = '$stop' AND NEW.message_id IS NOT NULL
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
/// The recording is kept then.
const NOT_HEARD: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF heard ON received WHEN NEW.heard IS NOT NULL
                         BEGIN SELECT RAISE(ABORT, 'not yet'); END";
/// Not already when the chat has a new question, because then there is nothing to tell it yet.
const NOT_NOTED_AS_TOLD: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF told_message ON chats
                                   WHEN EXISTS (SELECT 1 FROM outbox WHERE chat_id = NEW.id AND item IS NOT NULL)
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_TO_SEND: &str = "CREATE TRIGGER refuse BEFORE INSERT ON outbox WHEN NEW.kind = 'answer'
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_FILE_TO_SEND: &str = "CREATE TRIGGER refuse BEFORE INSERT ON outbox WHEN NEW.kind = 'file'
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NOT_BEGUN: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF state ON outbox WHEN NEW.state = 'sending'
                         BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_PART: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF part ON outbox
                         WHEN (SELECT channel FROM chats WHERE id = NEW.chat_id) = 'matrix'
                       BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_PART_IN_SIGNAL: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF part ON outbox
                                   WHEN (SELECT channel FROM chats WHERE id = NEW.chat_id) = 'signal'
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_EVENT_OF_PART: &str = "CREATE TRIGGER refuse BEFORE INSERT ON sent_parts
                                BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_THUMB: &str = "CREATE TRIGGER refuse BEFORE INSERT ON thumbs
                        BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_VERDICT_OF_THUMB: &str =
    "CREATE TRIGGER refuse BEFORE UPDATE OF verdict ON runs WHEN NEW.verdict_source = 'owner'
                                   BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NOT_UNDONE: &str = "CREATE TRIGGER refuse BEFORE DELETE ON thumbs BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_PART_OF_FILE: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF part ON outbox WHEN NEW.kind = 'file'
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_SECOND_PART: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF part ON outbox WHEN NEW.part = 2
                              BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NOT_SENT: &str = "CREATE TRIGGER refuse BEFORE UPDATE OF state ON outbox WHEN NEW.state = 'sent'
                        BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_FILE_OF_CALL: &str = "CREATE TRIGGER refuse BEFORE INSERT ON files WHEN NEW.step_id IS NOT NULL
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
/// Nor may the run fail because of that, or the call is not made again.
const NO_END_OF_CALLER: &str = "CREATE TRIGGER refuse_end BEFORE UPDATE OF ended_at ON runs
                                  WHEN EXISTS (SELECT 1 FROM steps WHERE run_id = NEW.id AND name = 'send_file')
                                BEGIN SELECT RAISE(ABORT, 'not yet'); END";

const REFUSED: [(&[&str], &str); 27] = [
    (&[NOTHING_DROPPED], NOT_DONE),
    (&[NO_SENTENCE], NOT_SAVED),
    (&[NEW_NOT_DONE], NOT_DONE),
    (&[NOT_NOTED_WHAT_STOPS], NOT_DONE),
    (&[NOT_HEARD], NOT_DONE),
    (&[NO_POSITION], NOT_SAVED),
    (&[NO_MESSAGE], NOT_SAVED),
    (&[NO_MESSAGE_IN_SIGNAL], NOT_SAVED_IN_SIGNAL),
    (&[NOT_ACCEPTED], NOT_DONE),
    (&[NO_RUN_OF_VOICE], NOT_DONE),
    (&[NO_FILE_OF_MESSAGE], NOT_DONE),
    (&[NO_REASON], NOT_DONE),
    (&[NO_ANSWER_TO_STOP], NOT_DONE),
    (&[NOT_NOTED_AS_TOLD], NOT_TOLD),
    (&[NO_ANSWER_TO_SEND], NOT_TOLD),
    (&[NO_FILE_TO_SEND], NOT_TOLD),
    (&[NOT_BEGUN], NOT_DONE),
    (&[NO_PART], NOT_DONE),
    (&[NO_PART_IN_SIGNAL], NOT_DONE),
    (&[NO_EVENT_OF_PART], NOT_DONE),
    (&[NO_THUMB], NOT_DONE),
    (&[NO_VERDICT_OF_THUMB], NOT_DONE),
    (&[NOT_UNDONE], NOT_DONE),
    (&[NO_PART_OF_FILE], NOT_DONE),
    (&[NO_SECOND_PART], NOT_DONE),
    (&[NOT_SENT], NOT_DONE),
    (&[NO_FILE_OF_CALL, NO_END_OF_CALLER], "the run cannot be ended"),
];

/// The first moment of each step, which is what chance meets least. Each stays true, so that a slow machine at most
/// meets it late.
const STEPS: [&str; 18] = [
    "SELECT COUNT(*) >= 1 FROM received WHERE channel = 'matrix'",
    "SELECT COUNT(*) >= 1 FROM received WHERE channel = 'signal'",
    "SELECT COUNT(*) >= 1 FROM runs",
    "SELECT COUNT(*) >= 1 FROM files WHERE message_id IS NOT NULL",
    "SELECT COUNT(*) >= 1 FROM received
     WHERE content ->> '$.media[0].kind' = 'voice' AND (heard IS NOT NULL OR state = 'done')",
    "SELECT COUNT(*) FROM received WHERE event = '$stop' AND (message_id IS NOT NULL OR state = 'done')",
    "SELECT COUNT(*) FROM received WHERE event = '$hum' AND state = 'declined'",
    "SELECT COUNT(*) >= 1 FROM runs WHERE status = 'cancelled'",
    "SELECT COUNT(*) >= 1 FROM outbox WHERE kind = 'reply'",
    "SELECT COUNT(*) >= 1 FROM received WHERE state = 'declined'",
    "SELECT COUNT(*) >= 1 FROM steps WHERE name = 'send_file'",
    "SELECT COUNT(*) >= 1 FROM files WHERE step_id IS NOT NULL",
    "SELECT COUNT(*) >= 1 FROM outbox WHERE kind = 'file' AND state IN ('sending','sent')",
    "SELECT COUNT(*) >= 1 FROM outbox WHERE kind = 'file' AND part >= 1",
    "SELECT COUNT(*) >= 1 FROM outbox WHERE part >= 2",
    "SELECT COUNT(*) >= 1 FROM outbox WHERE state = 'sent'",
    "SELECT COUNT(*) FROM outbox WHERE chat_id = (SELECT id FROM chats WHERE address = '!office:test')",
    "SELECT COUNT(*) >= 1 FROM outbox WHERE state = 'failed'",
];

/// Between these, a kill leaves a session without all of its keys.
const SIGNED_IN: [&str; 2] = ["Kuang has signed in to Matrix", "the recovery key of Kuang for Matrix is saved"];

/// What the kills have to have met, all together.
const STAGES: [&str; 6] =
    ["nothing received", "some received", "a run at work", "a recording waits", "some has gone", "a part has gone"];

async fn standing(pool: &SqlitePool) -> BTreeSet<&'static str> {
    let count = async |sql: &'static str| numbers(pool, sql).await[0];
    let received = count("SELECT COUNT(*) FROM received").await;
    let voice = "SELECT COUNT(*) FROM received WHERE state = 'new' AND content ->> '$.media[0].kind' = 'voice'";
    let states = [
        ("nothing received", received == 0),
        ("some received", (1..23).contains(&received)),
        ("a run at work", count("SELECT COUNT(*) FROM runs WHERE ended_at IS NULL").await > 0),
        ("a recording waits", count(voice).await > 0),
        ("some has gone", (1..18).contains(&count("SELECT COUNT(*) FROM outbox WHERE state = 'sent'").await)),
        ("a part has gone", count("SELECT COUNT(*) FROM outbox WHERE state = 'sending' AND part > 0").await > 0),
    ];
    states.into_iter().filter(|(_, is)| *is).map(|(name, _)| name).collect()
}

/// The time that all took without a kill, what the kills have found, how many of them have cost lines of Signal, and how
/// old the oldest of these was.
async fn killed(kills: &[Kill]) -> (Duration, BTreeSet<&'static str>, usize, Duration) {
    let mut world = world().await;
    let (mut found, mut known) = (BTreeSet::new(), Vec::new());
    let mut about = format!("{kills:?}");
    for (number, kill) in kills.iter().enumerate() {
        let refusing: &[&'static str] = if let Kill::Refused(triggers, _) = kill { triggers } else { &[] };
        for trigger in refusing {
            world.server.change(trigger).await;
        }
        let mut running = world.server.start().await;
        let started = Instant::now();
        let moment = async {
            match kill {
                Kill::After(time) => tokio::time::sleep_until((started + *time).into()).await,
                Kill::When(sql) => world.server.until(sql).await,
                Kill::Logged(line) | Kill::Refused(_, line) => world.server.until_logged(line).await,
                Kill::WhileItListens => {
                    while world.ears.asked.lock().unwrap()[1] == 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                }
                Kill::Shown(count) => {
                    while gone_in_matrix(&world.homeserver, HOME).len() < *count {
                        tokio::time::sleep(Duration::from_micros(200)).await;
                    }
                }
            }
        };
        let is_over = tokio::select! {
            biased;
            () = moment => false,
            () = world.settled() => true,
        };
        let killed_at = SystemTime::now();
        running.kill().unwrap();
        running.wait().unwrap();
        // A server that was killed at once has perhaps not opened the database.
        let pool = world.server.left_behind(false).await;
        let standing = standing(&pool).await;
        about = format!("{about}, killed at {standing:?}");
        assert_nothing_half_done(&pool, &world, number + 1, &about).await;
        let heard = "SELECT content ->> '$.media[0].name' FROM received WHERE heard IS NOT NULL";
        let heard = texts(&pool, heard).await;
        world.write_again_in_signal(&pool, killed_at, &about).await;
        pool.close().await;
        found.extend(standing);
        if !refusing.is_empty() {
            assert!(!is_over, "{about}");
            if refusing.contains(&NOT_HEARD) {
                let files = kept(&world.server.dir.path().join("data/files"));
                let is_kept = [0.5, 3.0].iter().any(|seconds| files.values().any(|file| *file == recording(*seconds)));
                assert!(is_kept && heard.is_empty(), "{heard:?}: {about}");
            }
            world.server.change("DROP TRIGGER refuse").await;
            world.server.change("DROP TRIGGER IF EXISTS refuse_end").await;
        }
        let asked = *world.ears.asked.lock().unwrap();
        for (place, name) in ["cat.wav", "roses.wav"].into_iter().enumerate() {
            if heard.iter().any(|heard| heard == name) {
                known.push((place, asked[place]));
            }
        }
    }

    let mut last = world.server.start().await;
    let started = Instant::now();
    world.settled().await;
    let took = started.elapsed();
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let status = world.server.ask("status", None).await;
    let states: Vec<&Value> = status["messengers"].as_array().unwrap().iter().map(|one| &one["state"]).collect();
    assert_eq!(states, ["connected", "connected"], "{status}: {about}");
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&world.server.file(), true).await;
    assert_done_once(&pool, &world, kills.len(), &about).await;
    pool.close().await;
    assert_eq!(world.model.refused(), 0, "{about}");
    let asked = *world.ears.asked.lock().unwrap();
    for (place, times) in known {
        assert_eq!(asked[place], times, "a recording whose text was saved was transcribed again: {about}");
    }
    (took, found, world.lost, world.oldest)
}

/// From 0 to 1, another one each time.
fn chance() -> f64 {
    let random = std::hash::RandomState::new().hash_one(0);
    f64::from(u32::try_from(random >> 32).unwrap()) / f64::from(u32::MAX)
}

#[tokio::test]
async fn messages_and_answers_survive_a_kill_at_any_moment() {
    let times: u32 = std::env::var("KUANG_KILLS").map_or(1, |times| times.parse().unwrap());
    let (once, three_times) = (10 * times, 3 * times);
    let whole = killed(&[]).await.0;
    // One in each part of the time, so that all of it is covered in each run of this test.
    let mut at_random: Vec<Vec<Kill>> =
        (0..once).map(|n| vec![Kill::After(whole.mul_f64((f64::from(n) + chance()) / f64::from(once)))]).collect();
    at_random.extend((0..three_times).map(|_| (0..3).map(|_| Kill::After(whole.mul_f64(chance() / 1.5))).collect()));
    let mut at_steps: Vec<Vec<Kill>> = STEPS.map(|sql| vec![Kill::When(sql)]).into();
    at_steps.extend([vec![Kill::After(Duration::ZERO)], vec![Kill::WhileItListens]]);
    at_steps.extend(SIGNED_IN.map(|line| vec![Kill::Logged(line)]));
    at_steps.extend([1, 3, 6].map(|count| vec![Kill::Shown(count)]));
    at_steps.extend(REFUSED.map(|(triggers, line)| vec![Kill::Refused(triggers, line)]));

    // More than elsewhere, because much of the time goes by while Kuang waits before another try.
    let found: Vec<(BTreeSet<&str>, usize, Duration)> =
        futures_util::stream::iter(at_random.into_iter().chain(at_steps))
            .map(|kills| async move {
                let (_, found, lost, oldest) = killed(&kills).await;
                (found, lost, oldest)
            })
            .buffer_unordered(2 * ABREAST)
            .collect()
            .await;

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for state in found.iter().flat_map(|(found, ..)| found) {
        *counts.entry(state).or_default() += 1;
    }
    let lost: usize = found.iter().map(|(_, lost, _)| lost).sum();
    let oldest = found.iter().map(|(.., oldest)| oldest).max().unwrap();
    println!(
        "{} times killed, met {counts:?}; {lost} kills have cost lines of signal-cli, at most {oldest:?} old",
        found.len()
    );
    for state in STAGES {
        assert!(counts.contains_key(state), "no kill has met {state}: {counts:?}");
    }
}
