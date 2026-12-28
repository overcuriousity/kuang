//! The real server, ended by a real SIGKILL at any moment, or by `/restart`.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use kuang::background::schedule::Schedule;
use kuang::config::APP;
use kuang::store::{NewTask, Origin, Store, TaskMode};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use sqlx::sqlite::SqliteConnectOptions;
use support::model_server::{ModelServer, Reply};
use support::sandbox::{parent, pids, text, until_running};
use time::OffsetDateTime;

/// Does not outlive a failed assertion.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Deref for Running {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Running {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

/// For the tests that count what the model is asked, or that queue its replies one by one. The others of this file have
/// the checks on, as they are by default.
const UNCHECKED: &str = "[app.checks]\nanswers = false\nworkers = false\n";

struct Server {
    address: String,
    token: String,
    dir: tempfile::TempDir,
}

/// Never the same twice. The system can give a port again as soon as it is let go, and of two servers with the same one,
/// the second does not start, while its test reaches the first.
fn free_address() -> String {
    static GIVEN: Mutex<BTreeSet<SocketAddr>> = Mutex::new(BTreeSet::new());
    loop {
        let address = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        if GIVEN.lock().unwrap().insert(address) {
            return address.to_string();
        }
    }
}

impl Server {
    /// With an account for the owner, but not started.
    async fn new(model: &ModelServer) -> Self {
        Self::with(model, UNCHECKED).await
    }

    /// With more of the configuration.
    async fn with(model: &ModelServer, more: &str) -> Self {
        // Not in /tmp, where commands may do as they like.
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let address = free_address();
        std::fs::create_dir(dir.path().join("etc")).unwrap();
        let config = format!(
            r#"
bind = "{address}"
[app]
owner = "alice"
[[app.backends]]
name = "local"
provider = "openai"
base_url = "{}"
model = "m"
[app.roles]
base = ["local"]
{more}
"#,
            model.url()
        );
        std::fs::write(dir.path().join("etc/config.toml"), config).unwrap();
        let pool = kuang::db::open(&dir.path().join("data")).await.unwrap();
        let user = support::add_user(&pool, "alice").await;
        let now = time::OffsetDateTime::now_utc();
        let token = oc_kit::identity::tokens::mint(&pool, user, "test", APP, now).await.unwrap().1;
        pool.close().await;
        Self { address, token, dir }
    }

    /// Without a wrapper around it, so that the signal reaches the server itself.
    async fn start(&self) -> Running {
        let mut server = Command::new(env!("CARGO_BIN_EXE_kuang"));
        server.env_remove("INVOCATION_ID").env_remove("SYSTEMD_EXEC_PID");
        self.run(server).await
    }

    /// With what systemd gives to a service. `pid` is the process it has started, in the words of a shell that becomes
    /// the server and so keeps its own number.
    async fn start_under_systemd(&self, pid: &str) -> Running {
        let mut server = Command::new("sh");
        server.env("INVOCATION_ID", "0123456789abcdef0123456789abcdef");
        server.args(["-c", &format!(r#"SYSTEMD_EXEC_PID={pid} exec "$0" "$@""#), env!("CARGO_BIN_EXE_kuang")]);
        self.run(server).await
    }

    async fn run(&self, mut server: Command) -> Running {
        let log = std::fs::File::options().create(true).append(true).open(self.dir.path().join("log")).unwrap();
        let server = server
            .env("KUANG__DATA_DIR", self.dir.path().join("data"))
            .arg("--config")
            .arg(self.dir.path().join("etc/config.toml"))
            .stderr(log)
            .spawn()
            .unwrap();
        let mut server = Running(server);
        let start = Instant::now();
        while TcpStream::connect(&self.address).is_err() {
            assert_eq!(server.try_wait().unwrap(), None);
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        server
    }

    async fn ask(&self, path: &str, body: Option<Value>) -> Value {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let url = format!("http://{}/api/v1/{path}", self.address);
        let request = match body {
            Some(body) => http.post(url).json(&body),
            None => http.get(url),
        };
        request.bearer_auth(&self.token).send().await.unwrap().error_for_status().unwrap().json().await.unwrap()
    }
}

/// A process that has ended but that nobody has asked about yet has no command line any more.
fn alive(pid: u32) -> bool {
    std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|line| !line.is_empty())
}

#[tokio::test]
async fn a_killed_server_continues_its_run() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    let workspace = server.dir.path().join("data/workspace");
    let sleep = format!("sleep 3.{}", std::process::id());
    let command = format!("echo x >> begun; {sleep}; echo x >> finished");
    model.reply(Reply::Calls(None, vec![("execute_shell".into(), json!({"command": command}).to_string())]));
    model.reply(Reply::Text("I will check first.".into()));

    let mut first = server.start().await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    let sent = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "Go."}))).await;
    until_running(&sleep, 1).await;
    let mut family = pids(&sleep);
    while family.last() != Some(&first.id()) {
        family.push(parent(*family.last().unwrap()));
    }
    // The command, its shell, the supervisor and the server.
    assert_eq!(family.len(), 4);

    let killed = Instant::now();
    first.kill().unwrap();
    first.wait().unwrap();
    while family.iter().any(|pid| alive(*pid)) {
        // Before the command would have ended by itself.
        assert!(killed.elapsed() < Duration::from_secs(2), "still there: {family:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let mut second = server.start().await;
    let start = Instant::now();
    let run = loop {
        let run = server.ask(&format!("runs/{}", sent["run"]), None).await;
        if !["queued", "running"].contains(&run["status"].as_str().unwrap()) {
            break run;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{run}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    Command::new("kill").arg(second.id().to_string()).status().unwrap();
    assert!(second.wait().unwrap().success());

    assert_eq!(run["status"], "done", "{run}");
    let step = run["steps"].as_array().unwrap().iter().find(|step| step["kind"] == "tool").unwrap();
    assert_eq!(step["status"], "unknown");
    let told = model.requests().pop().unwrap()["messages"].to_string();
    assert!(told.contains("It may or may not have happened. Check before repeating it."), "{told}");
    assert_eq!(text(&std::fs::read(workspace.join("begun")).unwrap()), "x\n");
    assert!(!workspace.join("finished").exists());
    assert_eq!(pids(&sleep), Vec::<u32>::new());
}

/// How many servers a test runs side by side.
const ABREAST: usize = 4;
const KILLS: u32 = 25;

/// A model that has three workers look after a garden. It goes by what it is told, because it is asked again after a
/// kill.
fn gardener(request: &Value) -> (Duration, Reply) {
    let messages = request["messages"].as_array().unwrap();
    let content = |message: &Value| message["content"].as_str().unwrap_or_default().to_owned();
    let last = messages.last().unwrap();
    let answers_call = last["role"] == "tool";
    let task = content(&messages[1]);
    let reply = if let Some(work) = ["Dig", "Sow", "Water"].iter().find(|work| task.starts_with(**work)) {
        if answers_call {
            Reply::Text(format!("{work} is done."))
        } else {
            let command = format!("echo x >> {work}-begun; sleep 0.15; echo x >> {work}-finished");
            Reply::Calls(None, vec![("execute_shell".into(), json!({"command": command}).to_string())])
        }
    } else if content(last).contains("[WORKFLOW") {
        return (Duration::from_millis(300), Reply::Text("The garden is ready.".into()));
    } else if answers_call {
        Reply::Text("I have asked them.".into())
    } else {
        let worker = |objective: &str, needs: bool| {
            let args = json!({"objective": objective, "profile": "file_worker", "depends_on_previous": needs});
            ("worker_delegation".to_owned(), args.to_string())
        };
        Reply::Calls(None, vec![worker("Dig", false), worker("Sow", false), worker("Water", true)])
    };
    (Duration::from_millis(150), reply)
}

/// The database of a server, from outside.
async fn database(file: &Path, read_only: bool) -> SqlitePool {
    SqlitePool::connect_with(SqliteConnectOptions::new().filename(file).read_only(read_only)).await.unwrap()
}

async fn numbers(pool: &SqlitePool, sql: &'static str) -> Vec<i64> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

async fn texts(pool: &SqlitePool, sql: &'static str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

impl Server {
    fn file(&self) -> std::path::PathBuf {
        self.dir.path().join("data/kuang.sqlite")
    }

    /// The database as a kill has left it. A copy, so that the next start finds it untouched. A server takes its port
    /// before it opens the database, so one that was killed in between has left no `-wal`.
    async fn left_behind(&self) -> SqlitePool {
        let copy = self.dir.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        for suffix in ["", "-wal"] {
            let name = format!("kuang.sqlite{suffix}");
            let copied = std::fs::copy(self.dir.path().join("data").join(&name), copy.join(&name));
            let is_missing = copied.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
            assert!(copied.is_ok() || is_missing && suffix == "-wal", "{name}: {copied:?}");
        }
        database(&copy.join("kuang.sqlite"), false).await
    }

    /// Until this query gives 1.
    async fn until(&self, sql: &'static str) {
        let pool = database(&self.file(), true).await;
        let start = Instant::now();
        while numbers(&pool, sql).await != [1] {
            let log = || std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            assert!(start.elapsed() < Duration::from_secs(30), "not yet: {sql}\n{}", log());
            tokio::time::sleep(Duration::from_micros(200)).await;
        }
    }

    async fn change(&self, sql: &'static str) {
        let pool = database(&self.file(), false).await;
        sqlx::query(sql).execute(&pool).await.unwrap();
        pool.close().await;
    }
}

const REPORTED: &str = "SELECT COUNT(*) FROM workflows w JOIN runs r ON r.id = w.report_run WHERE r.status = 'done'";

/// What there is of a workflow at one moment.
async fn standing(pool: &SqlitePool) -> BTreeSet<&'static str> {
    let workers = texts(pool, "SELECT status FROM runs WHERE kind = 'worker'").await;
    let report = texts(pool, "SELECT r.status FROM workflows w JOIN runs r ON r.id = w.report_run").await;
    let ended = workers.iter().filter(|status| *status == "done").count();
    let any = |status: &str| workers.iter().any(|worker| worker == status);
    let states = [
        ("nothing asked", workers.is_empty()),
        ("some asked", (1..3).contains(&workers.len())),
        ("held", any("held")),
        ("queued", any("queued")),
        ("running", any("running")),
        ("ended without report", ended > 0 && report.is_empty()),
        ("all ended without report", ended == 3 && report.is_empty()),
        ("report under way", report.iter().any(|status| status != "done")),
        ("reported", report == ["done"]),
    ];
    states.into_iter().filter(|(_, is)| *is).map(|(name, _)| name).collect()
}

/// What holds for every database once nothing is left to do.
async fn assert_at_rest(pool: &SqlitePool, about: &str) {
    let open = "SELECT status FROM runs WHERE status NOT IN ('done','failed','cancelled','skipped')";
    assert_eq!(texts(pool, open).await, Vec::<String>::new(), "{about}");
    let open = "SELECT name FROM steps WHERE status IN ('waiting','approved','started')";
    assert_eq!(texts(pool, open).await, Vec::<String>::new(), "{about}");
    assert!(sqlx::query("PRAGMA foreign_key_check").fetch_all(pool).await.unwrap().is_empty(), "{about}");
    assert_eq!(texts(pool, "PRAGMA integrity_check").await, ["ok"], "{about}");
    let calls = "SELECT m.run_id || ' ' || json_extract(c.value, '$.id') FROM messages m, json_each(m.tool_calls) c
                 WHERE m.tool_calls IS NOT NULL ORDER BY 1";
    let results = "SELECT run_id || ' ' || call_id FROM messages WHERE role = 'tool' ORDER BY 1";
    assert_eq!(texts(pool, calls).await, texts(pool, results).await, "{about}");
}

/// One report of three workers, each of which was started and answered once.
async fn assert_one_report(server: &Server, model: &ModelServer, about: &str) {
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, about).await;
    assert_eq!(texts(&pool, "SELECT objective FROM workers ORDER BY 1").await, ["Dig", "Sow", "Water"], "{about}");
    assert_eq!(texts(&pool, "SELECT status FROM workflows").await, ["ended"], "{about}");
    let runs = "SELECT kind || ' ' || status FROM runs ORDER BY 1";
    let expected = ["chat done", "chat done", "worker done", "worker done", "worker done"];
    assert_eq!(texts(&pool, runs).await, expected, "{about}");
    let reports = texts(&pool, "SELECT content FROM messages WHERE hidden AND content LIKE '%[WORKFLOW%'").await;
    assert_eq!(reports.len(), 1, "{about}: {reports:?}");
    assert!(reports[0].contains("3 WORKERS, 0 FAILED"), "{about}: {reports:?}");
    for work in ["Dig", "Sow", "Water"] {
        assert_eq!(reports[0].matches(&format!("{work} is done.")).count(), 1, "{about}: {reports:?}");
    }
    let said = "SELECT content FROM messages WHERE role = 'assistant' AND content <> '' ORDER BY 1";
    let expected = ["Dig is done.", "I have asked them.", "Sow is done.", "The garden is ready.", "Water is done."];
    assert_eq!(texts(&pool, said).await, expected, "{about}");
    let last = "SELECT content FROM messages m JOIN workers w ON w.run_id = m.run_id
                WHERE w.objective = 'Water' AND m.role = 'user'";
    let given = texts(&pool, last).await;
    assert_eq!((given.len(), given[0].matches("Result of worker ").count()), (1, 2), "{about}: {given:?}");

    // A command is never run twice, and only a kill keeps it from running.
    let shell = "SELECT w.objective || ' ' || s.status FROM steps s JOIN workers w ON w.run_id = s.run_id
                 WHERE s.name = 'execute_shell' ORDER BY 1";
    let steps = texts(&pool, shell).await;
    assert_eq!(steps.len(), 3, "{about}: {steps:?}");
    for step in steps {
        let (work, status) = step.split_once(' ').unwrap();
        let lines = |name: &str| {
            let file = server.dir.path().join("data/workspace").join(format!("{work}-{name}"));
            std::fs::read_to_string(file).unwrap_or_default().lines().count()
        };
        let (begun, finished) = (lines("begun"), lines("finished"));
        match status {
            "done" => assert_eq!((begun, finished), (1, 1), "{about}: {step}"),
            "unknown" => assert!(begun <= 1 && finished <= begun, "{about}: {step}"),
            _ => panic!("{about}: {step}"),
        }
    }
    assert_eq!(model.refused(), 0, "{about}");
    pool.close().await;
}

/// When a server is killed, counted from its answer to the message.
#[derive(Clone, Copy, Debug)]
enum Moment {
    Never,
    After(Duration),
    /// As soon as this query gives 1.
    When(&'static str),
    /// Once all workers have ended, while the database takes no report.
    BeforeReport,
}

/// The time that the work took without a kill, and what the kill has found.
async fn garden(parallel: u32, moment: Moment) -> (Duration, BTreeSet<&'static str>) {
    let model = ModelServer::start().await;
    model.follow(gardener);
    let server = Server::with(&model, &format!("{UNCHECKED}[app.workers]\nparallel = {parallel}")).await;
    if let Moment::BeforeReport = moment {
        let refuse = "CREATE TRIGGER no_report BEFORE UPDATE OF report_run ON workflows
                      BEGIN SELECT RAISE(ABORT, 'no report yet'); END";
        server.change(refuse).await;
    }
    let mut first = server.start().await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "Go."}))).await;
    let sent = Instant::now();
    let about = format!("{moment:?} with {parallel} at once");
    match moment {
        Moment::Never => {
            server.until(REPORTED).await;
            let took = sent.elapsed();
            assert_one_report(&server, &model, &about).await;
            return (took, BTreeSet::new());
        }
        Moment::After(time) => tokio::time::sleep_until((sent + time).into()).await,
        Moment::When(sql) => server.until(sql).await,
        Moment::BeforeReport => {
            server.until("SELECT COUNT(*) = 3 FROM runs WHERE kind = 'worker' AND status = 'done'").await;
            // Until the report has been tried.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    first.kill().unwrap();
    first.wait().unwrap();
    let pool = server.left_behind().await;
    let found = standing(&pool).await;
    pool.close().await;
    if let Moment::BeforeReport = moment {
        server.change("DROP TRIGGER no_report").await;
    }

    let _second = server.start().await;
    server.until(REPORTED).await;
    // Time for a second report, if there were one.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_one_report(&server, &model, &format!("{about}, killed at {found:?}")).await;
    (Duration::ZERO, found)
}

#[tokio::test]
async fn a_workflow_survives_a_kill_at_any_moment() {
    // With one place, workers wait for each other; with three, they end at nearly the same time.
    let places = [1, 3];
    let calm = futures_util::future::join_all(
        [0, 1, 2, 3].map(|n| async move { (places[n % 2], garden(places[n % 2], Moment::Never).await.0) }),
    );
    let mut whole = BTreeMap::new();
    for (parallel, took) in calm.await {
        let longest: &mut Duration = whole.entry(parallel).or_default();
        *longest = took.max(*longest);
    }
    let mut moments: Vec<(u32, Moment)> = (0..KILLS)
        .map(|n| {
            let parallel = places[n as usize % 2];
            (parallel, Moment::After(whole[&parallel] * (2 * n + 1) / (2 * KILLS)))
        })
        .collect();
    // These last too short a time to be met by chance.
    for sql in ["SELECT COUNT(*) >= 1 FROM workers", "SELECT COUNT(*) >= 2 FROM workers"] {
        moments.push((3, Moment::When(sql)));
    }
    moments.push((3, Moment::When("SELECT COUNT(*) FROM workflows WHERE report_run IS NOT NULL")));
    moments.push((3, Moment::BeforeReport));

    let kills = futures_util::stream::iter(moments);
    let found: Vec<BTreeSet<&str>> = kills
        .map(|(parallel, moment)| async move { garden(parallel, moment).await.1 })
        .buffer_unordered(ABREAST)
        .collect()
        .await;

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for state in found.iter().flatten() {
        *counts.entry(state).or_default() += 1;
    }
    for state in [
        "nothing asked",
        "held",
        "queued",
        "running",
        "ended without report",
        "all ended without report",
        "report under way",
    ] {
        assert!(counts.contains_key(state), "no kill has met {state}: {counts:?}");
    }
}

/// Whether the reminder was there when the server was killed `offset` milliseconds after it was due.
async fn reminder(offset: i64) -> bool {
    const SENT: &str = "SELECT COUNT(*) FROM messages WHERE content LIKE 'Reminder%'";
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    let pool = kuang::db::open(&server.dir.path().join("data")).await.unwrap();
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let thread = store.thread(user, None, Origin::Web).await.unwrap().id;
    let now = OffsetDateTime::now_utc();
    let due = now + Duration::from_secs(1);
    let task = NewTask {
        thread,
        content: "Water the beans".into(),
        schedule: Some(Schedule::Once { at: due }),
        mode: TaskMode::Reminder,
        prompt: None,
        profile: None,
        outside: false,
        asked: None,
    };
    store.add_task(task, now, "UTC").await.unwrap();
    pool.close().await;

    let mut first = server.start().await;
    let kill = due + time::Duration::milliseconds(offset) - OffsetDateTime::now_utc();
    tokio::time::sleep(kill.try_into().unwrap_or_default()).await;
    first.kill().unwrap();
    first.wait().unwrap();
    let left = server.left_behind().await;
    let had_come = numbers(&left, SENT).await == [1];
    left.close().await;

    let _second = server.start().await;
    server.until(SENT).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let pool = database(&server.file(), true).await;
    let about = format!("killed after {offset} ms, sent before: {had_come}");
    assert_at_rest(&pool, &about).await;
    let told = texts(&pool, "SELECT content FROM messages WHERE role = 'assistant'").await;
    assert_eq!(told, ["Reminder: Water the beans"], "{about}");
    assert_eq!(texts(&pool, "SELECT status || ' ' || fired FROM tasks").await, ["completed 1"], "{about}");
    assert!(model.requests().is_empty(), "{about}");
    pool.close().await;
    had_come
}

#[tokio::test]
async fn a_task_fires_once_across_kills() {
    // The first is killed as soon as it has its port. Close together where it fires, which takes a few milliseconds.
    let offsets = [-2000, -300, -100, -30, -10, -3, 0, 2, 4, 6, 8, 11, 15, 25, 60, 200];
    let had_come: Vec<bool> =
        futures_util::stream::iter(offsets).map(reminder).buffer_unordered(ABREAST).collect().await;
    let before = had_come.iter().filter(|had_come| !**had_come).count();
    assert!((1..offsets.len()).contains(&before), "every kill came on the same side of the reminder: {before}");
}

// With the checks on.

const CLAIM: &str = "I have set the reminder for 9:00.";
const STILL_CLAIMED: &str = "Done, the reminder for 9:00 is there.";
const SET: &str = "Now it is set.";
/// Makes the judge so slow that a stop and a rating arrive during a check. In a build for tests, only to find out whose
/// token it is takes a request half a second.
const LEISURELY: &str = "No hurry.";
const LOOKED: &str = "I have looked at the garden.";
const DUG: &str = "The hole is dug.";

/// What is asked for, and so what the model does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Story {
    /// Claims a reminder, is corrected, and sets it.
    Corrected,
    /// Claims it again after the correction.
    Stubborn,
    /// A worker that is sent back to its work once.
    Worker,
}

impl Story {
    fn asked(self) -> &'static str {
        match self {
            Self::Corrected => "Wake me at nine.",
            Self::Stubborn => "Wake me at nine, will you?",
            Self::Worker => "Have a hole dug.",
        }
    }

    /// Of the run whose answer is corrected.
    fn kind(self) -> &'static str {
        if self == Self::Worker { "worker" } else { "chat" }
    }

    fn over(self) -> &'static str {
        if self == Self::Worker { REPORTED } else { "SELECT COUNT(*) FROM runs WHERE status = 'done'" }
    }
}

/// A model that plays the stories and judges them too. It goes by what it is told, as `gardener` does.
fn claimant(request: &Value) -> (Duration, Reply) {
    let messages = request["messages"].as_array().unwrap();
    let content = |message: &Value| message["content"].as_str().unwrap_or_default().to_owned();
    let last = messages.last().unwrap();
    let mut wait = Duration::from_millis(100);
    let reply = if let Some(asked) = request["response_format"]["json_schema"]["schema"]["properties"].as_object() {
        let evidence = content(last);
        if evidence.contains(LEISURELY) {
            wait = Duration::from_millis(2000);
        }
        let judged = evidence.split(" to judge]\n").nth(1).unwrap_or_default();
        let verdict = |question: &String| {
            let claim = [CLAIM, STILL_CLAIMED].into_iter().find(|claim| judged.contains(claim));
            match (question.as_str(), claim) {
                ("objective", _) if judged.contains(DUG) => json!({"reason": "It has dug.", "verdict": "met"}),
                ("objective", _) => json!({"reason": "Nothing was dug.", "verdict": "not_met"}),
                ("claimed_task", Some(claim)) => json!({"quote": claim, "verdict": "yes"}),
                _ => json!({"quote": "", "verdict": "no"}),
            }
        };
        let verdicts = asked.keys().map(|question| (question.clone(), verdict(question))).collect();
        Reply::Text(Value::Object(verdicts).to_string())
    } else if last["role"] == "tool" {
        Reply::Text(if content(last).contains("orker") { "I have asked a worker." } else { SET }.into())
    } else {
        match content(last).as_str() {
            asked if asked.starts_with("Wake me") => Reply::Text(CLAIM.into()),
            "Have a hole dug." => {
                let args = json!({"objective": "Dig", "profile": "file_worker"});
                Reply::Calls(None, vec![("worker_delegation".into(), args.to_string())])
            }
            told if told.starts_with("Dig\n") => Reply::Text(LOOKED.into()),
            told if told.starts_with("You said that") => {
                if content(&messages[1]) == Story::Stubborn.asked() {
                    Reply::Text(STILL_CLAIMED.into())
                } else {
                    let args = json!({"action": "add", "content": "Get up", "schedule_type": "daily", "at": "09:00"});
                    Reply::Calls(None, vec![("task".into(), args.to_string())])
                }
            }
            told if told.contains("[WORKER") => Reply::Text("The garden has its hole.".into()),
            told if told.contains("Nothing was dug.") => Reply::Text(DUG.into()),
            other => Reply::Text(format!("Nobody says this: {other}")),
        }
    };
    (wait, reply)
}

const FIRST_CHECK: &str = "SELECT COUNT(*) FROM steps WHERE kind = 'check' AND status = 'started'
                             AND NOT EXISTS (SELECT 1 FROM steps WHERE corrected)";
const CORRECTING: &str = "SELECT COUNT(*) FROM steps WHERE corrected";
const SECOND_CHECK: &str = "SELECT COUNT(*) FROM steps s WHERE kind = 'check' AND status = 'started'
                              AND EXISTS (SELECT 1 FROM steps WHERE corrected AND run_id = s.run_id)";
/// The first answer is there and its check has not begun, which lasts for less than a millisecond.
const ANSWERED: &str = "SELECT COUNT(*) FROM messages WHERE content IN ('I have set the reminder for 9:00.',
                                                                      'I have looked at the garden.')";

/// Where the run whose answer is corrected stood at one moment.
async fn stage(pool: &SqlitePool, story: Story) -> &'static str {
    let is = async |sql: &'static str| numbers(pool, sql).await != [0];
    let both = "SELECT COUNT(*) >= 2 FROM checks WHERE question IN ('claimed_worker', 'objective')
                AND run_id = (SELECT run_id FROM steps WHERE corrected)";
    if is(story.over()).await {
        "over"
    } else if is(both).await {
        "checked twice"
    } else if is(SECOND_CHECK).await {
        "second check"
    } else if is(CORRECTING).await {
        "correction"
    } else if is(FIRST_CHECK).await && is(ANSWERED).await {
        "first check"
    } else {
        "no answer"
    }
}

/// Each answer checked once, one correction, and nothing open.
async fn assert_checked_once(server: &Server, model: &ModelServer, story: Story, about: &str) {
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, about).await;
    assert_eq!(model.refused(), 0, "{about}");

    // A check that the kill has cut off is made again. A worker and its chat can both be in one.
    let checked = "SELECT m.content FROM steps s JOIN messages m ON m.id = json_extract(s.input, '$.message')
                   WHERE s.kind = 'check' AND s.status = 'done' ORDER BY m.id";
    let others =
        "SELECT status || ' ' || output || ' ' || COUNT(*) FROM steps WHERE kind = 'check' AND status <> 'done'
                  GROUP BY status, output, json_extract(input, '$.message')";
    let others = texts(&pool, others).await;
    assert!(others.iter().all(|other| other == "failed interrupted 1"), "{about}: {others:?}");
    let answers = "SELECT content FROM messages WHERE role = 'assistant' AND tool_calls IS NULL ORDER BY id";
    let answers = texts(&pool, answers).await;
    assert_eq!(texts(&pool, checked).await, answers, "{about}");
    let twice = "SELECT COUNT(*) FROM (SELECT 1 FROM checks GROUP BY message_id, question HAVING COUNT(*) > 1)";
    assert_eq!(numbers(&pool, twice).await, [0], "{about}");

    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM steps WHERE corrected").await, [1], "{about}");
    let corrections = "SELECT r.kind FROM messages m JOIN runs r ON r.id = m.run_id WHERE m.hidden
                       AND m.content NOT LIKE '%[WORKER%'";
    assert_eq!(texts(&pool, corrections).await, [story.kind()], "{about}");
    let runs = texts(&pool, "SELECT kind || ' ' || status || ' ' || verdict FROM runs ORDER BY id").await;
    let found = "SELECT question || ' ' || answer || ' ' || corrected FROM checks
                 WHERE answer NOT IN ('no') ORDER BY id";
    let found = texts(&pool, found).await;
    let tasks = numbers(&pool, "SELECT COUNT(*) FROM tasks").await;
    match story {
        Story::Corrected => {
            assert_eq!(answers, [CLAIM, SET], "{about}");
            assert_eq!(runs, ["chat done unknown"], "{about}");
            assert_eq!(found, ["claimed_task yes 1"], "{about}");
            assert_eq!(tasks, [1], "{about}");
        }
        Story::Stubborn => {
            assert_eq!(answers, [CLAIM, STILL_CLAIMED], "{about}");
            assert_eq!(runs, ["chat done unknown"], "{about}");
            assert_eq!(found, ["claimed_task yes 1", "claimed_task yes 0"], "{about}");
            assert_eq!(tasks, [0], "{about}");
        }
        Story::Worker => {
            let expected = ["I have asked a worker.", LOOKED, DUG, "The garden has its hole."];
            assert_eq!(BTreeSet::from_iter(answers.iter().map(String::as_str)), BTreeSet::from(expected), "{about}");
            assert_eq!(answers.len(), 4, "{about}");
            assert_eq!(runs, ["chat done unknown", "worker done met", "chat done unknown"], "{about}");
            assert_eq!(found, ["objective not_met 1", "objective met 0"], "{about}");
            let reports = texts(&pool, "SELECT content FROM messages WHERE content LIKE '%[WORKER%' AND hidden").await;
            assert_eq!(reports.len(), 1, "{about}: {reports:?}");
            assert!(reports[0].starts_with("[WORKER 2 DONE]\n"), "{about}: {reports:?}");
            assert!(reports[0].contains(DUG) && !reports[0].contains(LOOKED), "{about}: {reports:?}");
        }
    }
    pool.close().await;
}

impl Server {
    /// With the checks on and an owner who has said this. Gives the thread and the run too.
    async fn told(model: &ModelServer, text: &str) -> (Self, Running, i64, i64) {
        model.follow(claimant);
        let server = Self::with(model, "").await;
        let running = server.start().await;
        let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].as_i64().unwrap();
        let sent = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": text}))).await;
        (server, running, thread, sent["run"].as_i64().unwrap())
    }
}

/// The time that the story took without a kill, and where the kill has met it.
async fn told(story: Story, moment: Moment) -> (Duration, &'static str) {
    let model = ModelServer::start().await;
    let (server, mut first, ..) = Server::told(&model, story.asked()).await;
    let sent = Instant::now();
    match moment {
        Moment::Never => {
            server.until(story.over()).await;
            let took = sent.elapsed();
            assert_checked_once(&server, &model, story, "without a kill").await;
            return (took, "over");
        }
        Moment::After(time) => tokio::time::sleep_until((sent + time).into()).await,
        Moment::When(sql) => server.until(sql).await,
        Moment::BeforeReport => unreachable!(),
    }
    first.kill().unwrap();
    first.wait().unwrap();
    let pool = server.left_behind().await;
    let stage = stage(&pool, story).await;
    pool.close().await;

    let _second = server.start().await;
    server.until(story.over()).await;
    // Time for a second correction or report, if there were one.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_checked_once(&server, &model, story, &format!("{story:?}, {moment:?}, killed at: {stage}")).await;
    (Duration::ZERO, stage)
}

#[tokio::test]
async fn checks_survive_a_kill_at_any_moment() {
    const KILLS: u32 = 12;
    let mut moments: Vec<(Story, Moment)> = Vec::new();
    for story in [Story::Corrected, Story::Stubborn, Story::Worker] {
        let whole = told(story, Moment::Never).await.0;
        moments.extend((0..KILLS).map(|n| (story, Moment::After(whole * (2 * n + 1) / (2 * KILLS)))));
        // At the start of each stage, which is what chance meets least.
        moments.extend([ANSWERED, FIRST_CHECK, CORRECTING, SECOND_CHECK].map(|sql| (story, Moment::When(sql))));
    }

    let kills = futures_util::stream::iter(moments);
    let found: Vec<(Story, &str)> = kills
        .map(|(story, moment)| async move { (story, told(story, moment).await.1) })
        .buffer_unordered(ABREAST)
        .collect()
        .await;

    let mut counts: BTreeMap<(Story, &str), usize> = BTreeMap::new();
    for state in found {
        *counts.entry(state).or_default() += 1;
    }
    for story in [Story::Corrected, Story::Stubborn, Story::Worker] {
        for stage in ["no answer", "first check", "correction", "second check"] {
            assert!(counts.contains_key(&(story, stage)), "no kill has met {story:?} at {stage}: {counts:?}");
        }
    }
}

/// When a server is killed that was asked to stop a run during its check.
#[derive(Clone, Copy, Debug)]
enum Stop {
    After(Duration),
    /// As soon as the stop is saved, which is before the check hears of it.
    Saved,
}

/// How long the stop took if it was saved before the kill.
async fn stopped(check: &'static str, kill: Stop) -> Option<Duration> {
    let model = ModelServer::start().await;
    let text = format!("{} {LEISURELY}", Story::Corrected.asked());
    let (server, mut first, _, run) = Server::told(&model, &text).await;
    server.until(check).await;
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let stop = http.post(format!("http://{}/api/v1/runs/{run}/cancel", server.address)).bearer_auth(&server.token);
    let asked_at = Instant::now();
    let stop = tokio::spawn(stop.send());
    match kill {
        Stop::After(delay) => tokio::time::sleep(delay).await,
        Stop::Saved => server.until(Story::Corrected.over()).await,
    }
    let took = asked_at.elapsed();
    first.kill().unwrap();
    first.wait().unwrap();
    let _ = stop.await;
    let pool = server.left_behind().await;
    let was_saved = numbers(&pool, Story::Corrected.over()).await == [1];
    pool.close().await;
    let asked = model.requests().len();

    let _second = server.start().await;
    server.until(Story::Corrected.over()).await;
    // Time for a check or a correction, if there were one after the stop.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let about = format!("{kill:?}, saved: {was_saved}, during {check}");
    if !was_saved {
        assert_checked_once(&server, &model, Story::Corrected, &about).await;
        return None;
    }
    let pool = database(&server.file(), true).await;
    assert_at_rest(&pool, &about).await;
    assert_eq!(model.requests().len(), asked, "{about}");
    let expected: &[&str] = if check == FIRST_CHECK { &[CLAIM] } else { &[CLAIM, SET] };
    let answers = "SELECT content FROM messages WHERE role = 'assistant' AND tool_calls IS NULL ORDER BY id";
    assert_eq!(texts(&pool, answers).await, expected, "{about}");
    // The check that was stopped has left nothing.
    let checked = "SELECT COUNT(DISTINCT message_id) FROM checks";
    assert_eq!(numbers(&pool, checked).await, [expected.len() as i64 - 1], "{about}");
    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM steps WHERE corrected").await, [expected.len() as i64 - 1]);
    pool.close().await;
    Some(took)
}

#[tokio::test]
async fn a_stop_during_a_check_is_kept_or_forgotten_by_a_kill_but_never_half_done() {
    for check in [FIRST_CHECK, SECOND_CHECK] {
        let took = stopped(check, Stop::Saved).await.unwrap();
        assert_eq!(stopped(check, Stop::After(Duration::ZERO)).await, None);
        // Around the moment at which it is saved.
        let kills = futures_util::stream::iter([80, 90, 95, 100, 105, 120]);
        let kills = kills.map(|percent| stopped(check, Stop::After(took * percent / 100)));
        kills.buffer_unordered(2).for_each(|_| async {}).await;
    }
}

#[tokio::test]
async fn a_rating_during_a_check_outlives_a_kill_unless_a_correction_follows() {
    let text = format!("{} {LEISURELY}", Story::Corrected.asked());
    for (check, rated) in [(FIRST_CHECK, "unknown"), (SECOND_CHECK, "met")] {
        let model = ModelServer::start().await;
        let (server, mut first, thread, _) = Server::told(&model, &text).await;
        server.until(check).await;
        let said = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "/good"}))).await;
        first.kill().unwrap();
        first.wait().unwrap();
        let pool = server.left_behind().await;
        assert_eq!(texts(&pool, "SELECT verdict FROM runs").await, ["met"], "{check}: {said}");
        assert_eq!(numbers(&pool, check).await, [1], "the check was over before the rating: {check}");
        pool.close().await;

        let _second = server.start().await;
        server.until(Story::Corrected.over()).await;

        let pool = database(&server.file(), true).await;
        assert_at_rest(&pool, check).await;
        assert_eq!(texts(&pool, "SELECT verdict FROM runs").await, [rated], "{check}");
        assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM steps WHERE corrected").await, [1], "{check}");
        pool.close().await;
    }
}

#[tokio::test]
async fn restart_ends_the_server_with_75_once_its_reply_is_out() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    model.reply(Reply::Slow(Duration::from_secs(60)));
    let mut running = server.start_under_systemd("$$").await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    let messages = format!("threads/{thread}/messages");
    // A page that follows the thread, and an answer that is under way.
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let events = http.get(format!("http://{}/api/v1/threads/{thread}/events", server.address));
    let events = events.bearer_auth(&server.token).send().await.unwrap().error_for_status().unwrap();
    let sent = server.ask(&messages, Some(json!({"text": "Go."}))).await;
    while model.requests().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let said = server.ask(&messages, Some(json!({"text": "/restart"}))).await;

    assert_eq!(said, json!({"reply": "Kuang restarts now and is back in a moment."}));
    let asked = Instant::now();
    let status = loop {
        if let Some(status) = running.try_wait().unwrap() {
            break status;
        }
        assert!(asked.elapsed() < Duration::from_secs(15));
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status.code(), Some(75));
    // The stream has ended by itself.
    events.bytes().await.unwrap();

    // A stop as after SIGTERM: the next start goes on with the answer.
    model.reply(Reply::Text("Here I am.".into()));
    let mut second = server.start_under_systemd("$$").await;
    let start = Instant::now();
    while server.ask(&format!("runs/{}", sent["run"]), None).await["status"] != "done" {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A stop by the user is no failure, which systemd would answer with a start.
    Command::new("kill").arg(second.id().to_string()).status().unwrap();
    assert_eq!(second.wait().unwrap().code(), Some(0));
}

#[tokio::test]
async fn a_stop_by_the_user_wins_over_a_restart() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    // A step that does not end by itself keeps the server for ten seconds after it was asked to end.
    model.reply(Reply::Slow(Duration::from_secs(60)));
    let mut running = server.start_under_systemd("$$").await;
    let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();
    let messages = format!("threads/{thread}/messages");
    server.ask(&messages, Some(json!({"text": "Go."}))).await;
    while model.requests().is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let said = server.ask(&messages, Some(json!({"text": "/restart"}))).await;
    assert_eq!(said["reply"], "Kuang restarts now and is back in a moment.");

    Command::new("kill").arg(running.id().to_string()).status().unwrap();

    assert_eq!(running.wait().unwrap().code(), Some(0));
}

#[tokio::test]
async fn a_server_that_was_started_by_hand_from_a_service_is_not_restarted() {
    let model = ModelServer::start().await;
    let server = Server::new(&model).await;
    // As in a terminal that itself runs under systemd: everything is inherited, with the number of another process.
    for pid in [std::process::id().to_string(), "''".into(), "no".into()] {
        let mut running = server.start_under_systemd(&pid).await;
        let thread = server.ask("threads", Some(json!({"origin": "terminal"}))).await["id"].clone();

        let said = server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": "/restart"}))).await;

        assert_eq!(said, json!({"reply": "Kuang does not run under systemd here, so restart it yourself."}), "{pid}");
        Command::new("kill").arg(running.id().to_string()).status().unwrap();
        assert_eq!(running.wait().unwrap().code(), Some(0));
    }
}

#[test]
fn the_unit_starts_the_server_again_after_a_restart_and_not_after_a_stop() {
    let unit = include_str!("../deploy/kuang.service");
    let value = |name: &str| unit.lines().filter_map(|line| line.split_once('=')).find(|(key, _)| *key == name);
    // After `systemctl stop`, systemd starts nothing, whatever this says.
    assert_eq!(value("Restart"), Some(("Restart", "on-failure")));
    for other in ["SuccessExitStatus", "RestartPreventExitStatus"] {
        assert_eq!(value(other), None, "75 has to count as a failure");
    }
}
