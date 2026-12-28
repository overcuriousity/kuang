//! The real server, ended by a real SIGKILL at any moment, or by `/restart`.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Deref, DerefMut};
use std::path::Path;
use std::process::{Child, Command, Stdio};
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

struct Server {
    address: String,
    token: String,
    dir: tempfile::TempDir,
}

impl Server {
    /// With an account for the owner, but not started.
    async fn new(model: &ModelServer) -> Self {
        Self::with(model, "").await
    }

    /// With more of the configuration.
    async fn with(model: &ModelServer, more: &str) -> Self {
        // Not in /tmp, where commands may do as they like.
        let dir = tempfile::tempdir_in("/var/tmp").unwrap();
        let address = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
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
[app.checks]
answers = false
workers = false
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
        let server = server
            .env("KUANG__DATA_DIR", self.dir.path().join("data"))
            .arg("--config")
            .arg(self.dir.path().join("etc/config.toml"))
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut server = Running(server);
        let start = Instant::now();
        while std::net::TcpStream::connect(&self.address).is_err() {
            assert_eq!(server.try_wait().unwrap(), None);
            assert!(start.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(20)).await;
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

    /// The database as a kill has left it. A copy, so that the next start finds it untouched.
    async fn left_behind(&self) -> SqlitePool {
        let copy = self.dir.path().join("copy");
        std::fs::create_dir(&copy).unwrap();
        for suffix in ["", "-wal"] {
            let name = format!("kuang.sqlite{suffix}");
            std::fs::copy(self.dir.path().join("data").join(&name), copy.join(&name)).unwrap();
        }
        database(&copy.join("kuang.sqlite"), false).await
    }

    /// Until this query gives 1.
    async fn until(&self, sql: &'static str) {
        let pool = database(&self.file(), true).await;
        let start = Instant::now();
        while numbers(&pool, sql).await != [1] {
            assert!(start.elapsed() < Duration::from_secs(30), "not yet: {sql}");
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
    let server = Server::with(&model, &format!("[app.workers]\nparallel = {parallel}")).await;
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
    // Close together where it fires, which takes a few milliseconds.
    let offsets = [-300, -100, -30, -10, -3, 0, 2, 4, 6, 8, 11, 15, 25, 60, 200];
    let had_come: Vec<bool> =
        futures_util::stream::iter(offsets).map(reminder).buffer_unordered(ABREAST).collect().await;
    let before = had_come.iter().filter(|had_come| !**had_come).count();
    assert!((1..offsets.len()).contains(&before), "every kill came on the same side of the reminder: {before}");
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
