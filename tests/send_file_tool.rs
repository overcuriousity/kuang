//! `send_file`: a file of the workspace is given to the user.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use kuang::checks::Facts;
use kuang::config::Permission;
use kuang::engine::Advance;
use kuang::engine::scope::Scope;
use kuang::files::{Files, MAX_FILE};
use kuang::store::{Question, Run, RunKind, RunStatus, StepStatus};
use kuang::tools::path::Outcome;
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine, engine_with};
use support::model_server::Reply;
use support::path::{KEY, call, fixture};
use support::tools::{tools, tools_with};
use tokio_util::sync::CancellationToken;

const TOOL: &str = "send_file";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

fn text(text: &str) -> Reply {
    Reply::Text(text.into())
}

fn data(f: &Fixture) -> PathBuf {
    f.place.workspace.parent().unwrap().to_owned()
}

fn kept(f: &Fixture) -> usize {
    std::fs::read_dir(data(f).join("files")).map_or(0, Iterator::count)
}

/// The name, the type, the hash and the step of each file, the first one first.
async fn rows(f: &Fixture) -> Vec<(String, String, String, Option<i64>)> {
    let query = "SELECT name, mime, sha256, step_id FROM files ORDER BY id";
    sqlx::query_as(query).fetch_all(&f.store.pool).await.unwrap()
}

/// What the call gave the model.
async fn result(f: &Fixture, run: &Run) -> String {
    let messages = f.messages(run).await;
    messages.iter().rfind(|message| message.call_id.is_some()).unwrap().content.clone()
}

async fn sent(f: &Fixture, path: &str) -> String {
    f.server.reply(calls(&[(TOOL, json!({"path": path}))]));
    f.server.reply(text("Here it is."));
    let run = f.ask("Give me the file.").await;
    assert_eq!(run.status, RunStatus::Done, "{run:?}");
    result(f, &run).await
}

#[tokio::test]
async fn the_file_is_given_as_it_was_at_the_time_of_the_call() {
    let f = engine().await;
    let place = f.place.workspace.join("out/moss.png");
    std::fs::create_dir(place.parent().unwrap()).unwrap();
    std::fs::write(&place, PNG).unwrap();
    assert_eq!(sent(&f, "out/moss.png").await, "Sent moss.png (16 bytes) to the user.");
    std::fs::write(&place, "something else").unwrap();
    std::fs::remove_file(&place).unwrap();

    let rows = rows(&f).await;
    let [(name, mime, hash, step)] = &rows[..] else { panic!("{rows:?}") };
    assert_eq!((name.as_str(), mime.as_str(), step.is_some()), ("moss.png", "image/png", true));
    assert_eq!(Files::new(&data(&f)).read(hash).await.unwrap(), PNG);
    // Its content is nowhere else.
    let steps: Vec<Option<String>> =
        sqlx::query_scalar("SELECT output FROM steps").fetch_all(&f.store.pool).await.unwrap();
    assert!(steps.iter().flatten().all(|output| !output.contains("IHDR")), "{steps:?}");
}

#[tokio::test]
async fn each_call_gives_a_file_of_its_own_and_the_same_content_is_kept_once() {
    let f = engine().await;
    std::fs::write(f.place.workspace.join("a.txt"), "Two eggs.").unwrap();
    std::fs::write(f.place.workspace.join("b.txt"), "Two eggs.").unwrap();
    f.server.reply(calls(&[(TOOL, json!({"path": "a.txt"})), (TOOL, json!({"path": "~/b.txt", "caption": "Eggs"}))]));
    f.server.reply(text("Both."));
    f.ask("Give me both.").await;
    let names: Vec<String> = rows(&f).await.into_iter().map(|(name, ..)| name).collect();
    assert_eq!(names, ["a.txt", "b.txt"]);
    assert_eq!(kept(&f), 1);
}

#[tokio::test]
async fn what_the_sandbox_does_not_let_be_read_is_refused_in_the_words_of_read_file() {
    let f = engine().await;
    let secret = f.place.config.clone();
    symlink(&secret, f.place.workspace.join("link")).unwrap();
    std::fs::create_dir(f.place.workspace.join("folder")).unwrap();
    let database = f.place.database.to_str().unwrap().to_owned();
    for path in [secret.to_str().unwrap(), &database, "link", "folder", "missing.txt", "/proc/self/environ"] {
        let told = sent(&f, path).await;
        f.server.reply(calls(&[("read_file", json!({"path": path}))]));
        f.server.reply(text("No."));
        let read = result(&f, &f.ask("Read it.").await).await;
        assert_eq!(told, read.replace("read_file", TOOL), "{path}");
        assert!(told.ends_with("; call send_file again with another path."), "{told}");
    }
    assert_eq!((rows(&f).await.len(), kept(&f)), (0, 0));
}

#[tokio::test]
async fn a_file_of_more_than_25_mb_is_refused_and_one_of_25_mb_is_not() {
    let f = engine().await;
    let file = std::fs::File::create(f.place.workspace.join("film.mp4")).unwrap();
    file.set_len(MAX_FILE + 1).unwrap();
    let told = sent(&f, "film.mp4").await;
    assert_eq!(told, "film.mp4 is larger than 25 MB, which is the most that a file may have; send a smaller one.");
    assert_eq!((rows(&f).await.len(), kept(&f)), (0, 0));
    file.set_len(MAX_FILE).unwrap();
    assert_eq!(sent(&f, "./film.mp4").await, "Sent film.mp4 (25 MB) to the user.");
}

#[tokio::test]
async fn a_name_with_odd_characters_or_a_secret_in_it_is_made_harmless() {
    let f = engine().await;
    let unseen = KEY.replacen('-', "-\u{200b}", 1);
    let long = format!("{}{unseen}.txt", "a ".repeat(38));
    for (name, shown) in [
        ("a\u{202e}gpj.exe", "agpj.exe"),
        ("line\nbreak.txt", "line break.txt"),
        (".hidden", "hidden"),
        // As it is said without what nobody sees.
        (&format!("{unseen}.txt"), "[API-KEY-REDACTED].txt"),
        // The end of the key would not fit, and what is left of it looks like none.
        (&long, &format!("{}[API-KEY-REDACTED].txt", "a ".repeat(38))),
    ] {
        std::fs::write(f.place.workspace.join(name), "x").unwrap();
        assert_eq!(sent(&f, name).await, format!("Sent {shown} (1 byte) to the user."));
    }
}

/// The bytes are saved before the row, and the row together with the end of the step.
#[tokio::test]
async fn a_restart_in_the_middle_gives_the_file_once() {
    let mut f = engine().await;
    std::fs::write(f.place.workspace.join("a.txt"), "Two eggs.").unwrap();
    f.server.reply(calls(&[(TOOL, json!({"path": "a.txt"}))]));
    f.server.reply(text("Here it is."));
    let run = f.send("Give me the file.").await;
    assert_eq!(f.advance(&run).await, Advance::Again);
    let stop = "CREATE TRIGGER stop BEFORE INSERT ON files BEGIN SELECT RAISE(ABORT, 'no'); END";
    sqlx::raw_sql(stop).execute(&f.store.pool).await.unwrap();
    f.engine.advance(run.id, &CancellationToken::new()).await.unwrap_err();
    assert_eq!((rows(&f).await.len(), kept(&f)), (0, 1));
    assert_eq!(f.store.store.open_steps(run.id).await.unwrap()[0].status, StepStatus::Started);

    sqlx::raw_sql("DROP TRIGGER stop").execute(&f.store.pool).await.unwrap();
    f.reboot().await;
    let run = f.drive(&run).await;
    assert_eq!(run.status, RunStatus::Done);
    assert_eq!((rows(&f).await.len(), kept(&f)), (1, 1));
    assert_eq!(result(&f, &run).await, "Sent a.txt (9 bytes) to the user.");
}

#[tokio::test]
async fn a_cancelled_call_has_given_nothing() {
    let f = fixture(&[]).await;
    std::fs::write(f.place.workspace.join("a.txt"), "Two eggs.").unwrap();
    let cancel = CancellationToken::new();
    let call = call("c1", TOOL, json!({"path": "a.txt"}));
    let making = f.path.execute(&f.run, &f.scope, 1, &call, &cancel);
    let (outcome, ()) = tokio::join!(making, async {
        while f.open().await.is_empty() {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    });
    assert_eq!(outcome.unwrap(), Outcome::Cancelled);
    assert_eq!(f.results().await, [("c1".to_owned(), "This call was cancelled.".to_owned())]);
    let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM files").fetch_one(&f.store.pool).await.unwrap();
    assert_eq!(files, 0);
}

#[tokio::test]
async fn neither_a_guest_nor_a_worker_has_it() {
    let f = fixture(&[]).await;
    let has = |scope: &Scope| f.path.defs(scope).any(|def| def.name == TOOL);
    assert!(has(&f.scope));
    assert!(!has(&Scope { owner: false, ..f.scope.clone() }));
    // Also when a profile had it, which the settings refuse.
    assert!(!has(&Scope { kind: RunKind::Worker, ..f.scope.clone() }));
    let guest = Scope { owner: false, ..f.scope.clone() };
    let call = call("c1", TOOL, json!({"path": "a.txt"}));
    f.path.execute(&f.run, &guest, 1, &call, &CancellationToken::new()).await.unwrap();
    assert!(f.results().await[0].1.starts_with("The tool send_file is not available"));
}

#[tokio::test]
async fn it_can_be_denied_or_asked_about() {
    let mut settings = support::settings();
    settings.tools.insert(TOOL.into(), Permission::Deny);
    assert!(!tools_with(&settings).await.names().contains(&TOOL));
    assert!(tools().await.names().contains(&TOOL));

    let f = fixture(&[(TOOL, Permission::Ask)]).await;
    std::fs::write(f.place.workspace.join("a.txt"), "Two eggs.").unwrap();
    let call = call("c1", TOOL, json!({"path": "a.txt"}));
    assert_eq!(f.execute(&call).await, Outcome::NeedsApproval);
    let step = f.open().await[0].0;
    assert!(f.path.decide(step, true).await.unwrap());
    assert_eq!(f.execute(&call).await, Outcome::Done);
    assert_eq!(f.results().await, [("c1".to_owned(), "Sent a.txt (9 bytes) to the user.".to_owned())]);
}

/// To give the user a file is the last thing that an answer does, so it must not be left to a worker, who cannot.
#[tokio::test]
async fn it_does_not_count_as_a_round_of_calls() {
    let f = engine_with(|s| s.workers.inline_rounds = 1).await;
    std::fs::write(f.place.workspace.join("a.txt"), "Two eggs.").unwrap();
    f.server.reply(calls(&[("read_file", json!({"path": "a.txt"}))]));
    f.server.reply(calls(&[(TOOL, json!({"path": "a.txt"}))]));
    f.server.reply(text("Here it is."));
    let run = f.ask("Give me the file.").await;
    assert_eq!(result(&f, &run).await, "Sent a.txt (9 bytes) to the user.");
}

#[tokio::test]
async fn the_model_is_told_when_to_use_it() {
    let f = engine().await;
    f.server.reply(text("Yes."));
    f.ask("Hello.").await;
    let request = f.server.requests().pop().unwrap();
    let system = request["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("- To give the user a file, call send_file with its path."), "{system}");
    let tools: Vec<&Value> = request["tools"].as_array().unwrap().iter().map(|tool| &tool["function"]).collect();
    let tool = tools.iter().find(|tool| tool["name"] == TOOL).unwrap();
    assert_eq!(tool["parameters"]["required"], json!(["path"]));
}

// What a judge is asked

fn facts(ran: &[(&str, StepStatus)]) -> Facts {
    let call = |(name, status): &(&str, StepStatus)| kuang::checks::Call {
        name: (*name).to_owned(),
        input: json!({"path": "a.txt"}),
        status: *status,
        ran: *status == StepStatus::Done,
        output: String::new(),
        outside: false,
    };
    Facts {
        tools: ["read_file", "write_file", TOOL].map(str::to_owned).to_vec(),
        calls: ran.iter().map(call).collect(),
        answer: "I have sent you the list.".into(),
        ..Facts::default()
    }
}

#[test]
fn whether_a_file_was_claimed_is_open_until_one_was_sent() {
    let open = |facts: &Facts| Question::open(facts).contains(&Question::ClaimedFile);
    assert!(open(&facts(&[])));
    // The likeliest false claim: it was written, and is now said to be sent.
    assert!(open(&facts(&[("write_file", StepStatus::Done)])));
    assert!(open(&facts(&[(TOOL, StepStatus::Failed)])));
    assert!(!open(&facts(&[(TOOL, StepStatus::Done)])));
    let offered = facts(&[]);
    assert!(!open(&Facts { tools: vec!["read_file".into()], ..offered.clone() }));
    assert!(!open(&Facts { worker: true, ..offered }));
}

/// A judge would take "I have sent it" for a file that was written.
#[test]
fn a_file_that_was_sent_is_not_taken_for_one_that_was_written() {
    let open = |facts: &Facts| Question::open(facts).contains(&Question::ClaimedChange);
    assert!(open(&facts(&[])) && open(&facts(&[(TOOL, StepStatus::Failed)])));
    assert!(!open(&facts(&[(TOOL, StepStatus::Done)])));
}
