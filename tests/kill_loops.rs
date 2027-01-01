//! The real server, ended by a real SIGKILL in the middle of each thing that it saves about how its work went: what a judge
//! or the owner has said, a test case, a step of a source, what it tells of that, and what is taken back. What the loops do
//! to memories, skills, tasks and judges is in `kill_memory`, thumbs are in `kill_channels`, and the night has `kill_night`.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use axum::Router;
use axum::response::Redirect;
use axum::routing::get;
use futures_util::StreamExt;
use kuang::store::changes::Source;
use kuang::store::memories::{Added, NewMemory};
use kuang::store::{Origin, Store, Verdict, VerdictSource};
use serde_json::{Map, Value, json};
use sqlx::sqlite::SqliteConnectOptions;
use sqlx::{Connection, SqliteConnection, SqlitePool};
use support::model_server::{ModelServer, Reply};
use support::server::{ABREAST, LONGEST, Running, Server, assert_at_rest, database, numbers, texts};
use support::tools::Site;
use time::OffsetDateTime;

/// A place in a transaction: before this happens, if that holds.
type Place = (&'static str, &'static str);

/// Takes longer than the test, in the middle of the transaction. A trigger cannot have the query itself.
fn hold((event, when): Place) -> String {
    format!(
        "CREATE VIEW long_time AS WITH RECURSIVE number(i) AS (
           SELECT 1 UNION ALL SELECT i + 1 FROM number LIMIT 100000000000) SELECT MAX(i) AS i FROM number;
         CREATE TRIGGER hold BEFORE {event} WHEN {when} BEGIN SELECT i FROM long_time; END;"
    )
}

/// So long nobody but the one that is held keeps the database to itself.
const HELD: Duration = Duration::from_millis(500);

/// Until the server is in the middle of the transaction. The connection is open until after the kill, because the last one to
/// leave would put the log of the database in order.
async fn held(outside: &mut SqliteConnection, about: &str) {
    let started = Instant::now();
    let mut free = Instant::now();
    while free.elapsed() < HELD {
        assert!(started.elapsed() < LONGEST, "nothing is held: {about}");
        if sqlx::raw_sql("BEGIN IMMEDIATE").execute(&mut *outside).await.is_ok() {
            sqlx::raw_sql("ROLLBACK").execute(&mut *outside).await.unwrap();
            free = Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Lets the server work until it is in this place, and kills it there. Gives the database as that has left it.
async fn killed_in(server: &Server, place: Place, work: impl Future<Output = ()>) -> SqlitePool {
    let pool = database(&server.file(), false).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(hold(place))).execute(&pool).await.unwrap();
    pool.close().await;
    killed_while_held(server, place, server.start().await, work).await
}

async fn killed_while_held(
    server: &Server,
    place: Place,
    mut running: Running,
    work: impl Future<Output = ()>,
) -> SqlitePool {
    let about = format!("{place:?}");
    let options = SqliteConnectOptions::new().filename(server.file()).busy_timeout(Duration::ZERO);
    let mut outside = SqliteConnection::connect_with(&options).await.unwrap();
    tokio::select! {
        () = held(&mut outside, &about) => {}
        () = work => panic!("all was done, and nothing was held: {about}"),
    }
    outside.close().await.unwrap();
    running.kill().unwrap();
    running.wait().unwrap();
    let left = server.left_behind(true).await;
    let pool = database(&server.file(), false).await;
    sqlx::raw_sql("DROP TRIGGER hold; DROP VIEW long_time").execute(&pool).await.unwrap();
    pool.close().await;
    left
}

/// What there must never be, whenever the server is killed.
const HALF_DONE: [(&str, &str); 10] = [
    (
        "a run whose verdict is not that of the highest source",
        "SELECT 'run ' || id FROM runs r WHERE (verdict, verdict_source) IS NOT (
           SELECT COALESCE(MAX(verdict), 'unknown'), MAX(source) FROM (
             SELECT verdict, source FROM verdicts WHERE run_id = r.id
             ORDER BY instr('owner code follow_up model', source) LIMIT 1))",
    ),
    (
        "a question about a run that is done without its answer, or the reverse",
        "SELECT topic || ' ' || run_id FROM asked_runs a WHERE topic IN ('follow_up','answered') AND done <> (
           SELECT COUNT(*) FROM decisions WHERE about = 'run' AND item = a.run_id AND question = a.topic)",
    ),
    (
        "an answer about a run without its verdict, or the reverse",
        "WITH said(run, source) AS (
           SELECT item, CASE question WHEN 'answered' THEN 'model' ELSE 'follow_up' END FROM decisions
           WHERE about = 'run' AND question IN ('answered','follow_up')),
         given(run, source) AS (SELECT run_id, source FROM verdicts WHERE source IN ('model','follow_up'))
         SELECT 'run ' || run FROM (SELECT * FROM said UNION ALL SELECT * FROM given)
         GROUP BY run, source HAVING COUNT(*) <> 2",
    ),
    (
        "a run with what it did with one of its two memories, or with that although it is still to be asked",
        "SELECT 'run ' || run_id FROM asked_runs a WHERE topic = 'used' AND 2 * done <> (
           SELECT COUNT(*) FROM effects WHERE run_id = a.run_id)
         UNION ALL SELECT 'run ' || run_id FROM effects
         WHERE run_id NOT IN (SELECT run_id FROM asked_runs WHERE topic = 'used' AND done)",
    ),
    (
        "a word of the owner that counts for nothing, or the reverse",
        "SELECT 'run ' || run_id FROM (SELECT run_id, verdict FROM owner_words
           UNION ALL SELECT run_id, verdict FROM verdicts WHERE source = 'owner') GROUP BY run_id, verdict HAVING COUNT(*) <> 2",
    ),
    (
        "a case without the work that it is of, or of a run that is still to be asked about",
        "SELECT 'case ' || id FROM cases c WHERE NOT EXISTS (SELECT 1 FROM case_works WHERE case_id = c.id)
           OR NOT EXISTS (SELECT 1 FROM asked_runs WHERE topic = 'case' AND run_id = c.run_id AND done)
           OR (spec ->> '$.name') <> 'run ' || run_id OR sealed <> (id % 4 = 0)",
    ),
    (
        "an act without its change, or the reverse",
        "SELECT 'act ' || id FROM acts WHERE change_id IS NULL
         UNION ALL SELECT 'change ' || id FROM changes h WHERE by = 'regulator' AND (
           SELECT COUNT(*) FROM acts WHERE change_id = h.id) <> 1
         UNION ALL SELECT 'change ' || id FROM changes WHERE id NOT IN (SELECT change_id FROM changed)",
    ),
    (
        "a source that is as strict as no act says",
        "SELECT source FROM stricter s WHERE steps <> COALESCE((
           SELECT measured ->> 'steps' FROM acts WHERE loop = 'sources' AND item = s.id ORDER BY id DESC LIMIT 1), 0)
           OR steps <> COALESCE((SELECT after ->> 'steps' FROM changed WHERE kind = 'source' AND item = s.id
                                 ORDER BY change_id DESC LIMIT 1), 0)",
    ),
    (
        "a recipe that came without the other one going, or a dream that is retired and not judged, or the reverse",
        "SELECT 'phase ' || phase FROM recipes GROUP BY phase HAVING SUM(state = 'active') <> 3
         UNION ALL SELECT 'recipe ' || id FROM recipes r WHERE parent IS NOT NULL AND NOT EXISTS (
           SELECT 1 FROM acts WHERE loop = 'dreams' AND act = 'replace' AND item = r.id)
         UNION ALL SELECT 'memory ' || id FROM memories m JOIN dreamt w ON w.kind = 'memory' AND w.item = m.id
         WHERE (m.state = 'deleted') <> (w.useful IS 0)
           OR (m.state = 'deleted') <> (SELECT COUNT(*) FROM acts WHERE loop = 'dreams' AND act = 'retire' AND item = m.id)",
    ),
    (
        "a message about the loops of which it is not noted how far it goes, or the reverse",
        "SELECT 'run ' || run FROM (
           SELECT run_id AS run FROM told_acts WHERE run_id IS NOT NULL
           UNION ALL SELECT run_id FROM messages WHERE role = 'assistant' AND content LIKE 'I have changed this %')
         GROUP BY run HAVING COUNT(*) <> 2",
    ),
];

async fn assert_whole(pool: &SqlitePool, about: &str) {
    for (what, sql) in HALF_DONE {
        assert_eq!(texts(pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
}

/// Everything else that asks a model is off. Night is when this test is not, because nothing is told then.
fn quiet(more: &str) -> String {
    let hour = OffsetDateTime::now_utc().hour();
    format!(
        "[app.checks]\nworkers = false\n{more}[app.memory]\nharvest = false\nmerge = false\n[app.skills]\ndraft = false\n\
         [app.evolution]\nnight = \"{:02}:00-{:02}:00\"\n",
        (hour + 10) % 24,
        (hour + 12) % 24
    )
}

fn deciding(endpoint: &ModelServer) -> String {
    format!("[app.decision]\nformat = \"systemone\"\nbase_url = \"{}\"\nmodel = \"kev-4b\"\n", endpoint.url())
}

/// Says this in the thread unless it was said before a kill. `/good` is kept as a word of the owner, and not as a message.
async fn say(server: &Server, thread: &str, text: &'static str) {
    let pool = database(&server.file(), true).await;
    let sql = "SELECT t.id, CASE ?2 WHEN '/good' THEN EXISTS (
                 SELECT 1 FROM owner_words w JOIN runs r ON r.id = w.run_id WHERE r.thread_id = t.id)
               ELSE EXISTS (SELECT 1 FROM messages WHERE thread_id = t.id AND content = ?2) END
               FROM threads t WHERE name = ?1";
    let (thread, was_said): (i64, bool) = sqlx::query_as(sql).bind(thread).bind(text).fetch_one(&pool).await.unwrap();
    pool.close().await;
    if !was_said {
        server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": text}))).await;
    }
}

const OPEN: &str = "When does the museum open?";
const MONDAY: &str = "No, I mean on Monday.";
const LARGER: &str = "Which is larger, seven or ten?";

/// How many runs there are in the end about which each of these is asked.
const ASKED: [(&str, usize); 4] = [("answered", 4), ("follow_up", 1), ("used", 4), ("case", 1)];

/// The names of the questions in a request, to the decision model or to the language model.
fn names(request: &Value) -> Vec<String> {
    let form = &request["response_format"]["json_schema"]["schema"]["properties"];
    [&request["questions"], form].into_iter().filter_map(Value::as_object).flat_map(Map::keys).cloned().collect()
}

fn topic(request: &Value) -> Option<&'static str> {
    let names = names(request);
    let topics = [("answered", "answered"), ("follow_up", "follow_up"), ("relied_1", "used"), ("expect", "case")];
    topics.into_iter().find(|(name, _)| names.iter().any(|asked| asked == name)).map(|(_, topic)| topic)
}

fn judge_of_answers(request: &Value) -> (Duration, Reply) {
    let wait = Duration::from_millis(20);
    if request["questions"].is_object() {
        let answer = |name: &String| match name.as_str() {
            "follow_up" => {
                let probabilities = json!({"accepts": 0.02, "corrects": 0.94, "repeats": 0.02, "other": 0.02});
                json!({"type": "choice", "choice": "corrects", "confidence": 0.94, "probabilities": probabilities})
            }
            name => json!({"type": "noul", "noul": if name == "answered" { 0.95 } else { 0.05 }}),
        };
        let answers: Map<String, Value> = names(request).iter().map(|name| (name.clone(), answer(name))).collect();
        let body = json!({"answers": answers, "usage": {"input_tokens": 1, "output_tokens": 0}});
        return (wait, Reply::Status(200, body.to_string()));
    }
    let names = names(request);
    if names.is_empty() {
        let asked = request["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        return (wait, Reply::Text(if asked.contains(LARGER) { "Ten is." } else { "At nine." }.into()));
    }
    if topic(request) == Some("case") {
        let expect = json!([{"answer_contains": {"any_of": ["Ten is"], "ignore_case": true}}]);
        return (wait, Reply::Text(json!({"depends_on_time": false, "expect": expect}).to_string()));
    }
    let answer = |name: &String| match name.as_str() {
        "answered" => json!({"reason": "It says so.", "verdict": "yes"}),
        "follow_up" => json!({"reason": "The user meant another day.", "verdict": "corrects"}),
        name if name.starts_with("relied_") || name.starts_with("misled_") => "no".into(),
        _ => json!({"quote": "", "verdict": "no"}),
    };
    let answers: Map<String, Value> = names.iter().map(|name| (name.clone(), answer(name))).collect();
    (wait, Reply::Text(Value::Object(answers).to_string()))
}

const FIRST_CASE: &str =
    "SELECT COUNT(*) FROM cases c JOIN runs r ON r.id = c.run_id JOIN threads t ON t.id = r.thread_id
                          WHERE t.name = 'first' OR t.name = 'second'";
const SECOND_CASE: &str =
    "SELECT COUNT(*) FROM cases c JOIN runs r ON r.id = c.run_id JOIN threads t ON t.id = r.thread_id
                           WHERE t.name = 'second'";

/// Two questions of which the second corrects the answer to the first, and twice the same one, each time with `/good`.
async fn ask_and_rate(server: &Server) {
    say(server, "museum", OPEN).await;
    server.until("SELECT NOT EXISTS (SELECT 1 FROM runs WHERE ended_at IS NULL)").await;
    say(server, "museum", MONDAY).await;
    server.until("SELECT 5 <= (SELECT COUNT(*) FROM asked_runs WHERE topic <> 'case' AND done)").await;
    for (thread, case) in [("first", FIRST_CASE), ("second", SECOND_CASE)] {
        say(server, thread, LARGER).await;
        server.until("SELECT NOT EXISTS (SELECT 1 FROM runs WHERE ended_at IS NULL)").await;
        say(server, thread, "/good").await;
        server.until(case).await;
    }
    server.until("SELECT 9 = COUNT(*) FROM asked_runs WHERE topic <> 'case' AND done").await;
}

/// Places in which only the language model answers, and those in which the decision model does.
const SAID: [Place; 13] = [
    ("INSERT ON asked_runs", "NEW.topic = 'follow_up'"),
    ("UPDATE OF last_message ON followed", "EXISTS (SELECT 1 FROM asked_runs WHERE topic = 'follow_up')"),
    ("INSERT ON decisions", "NEW.question = 'follow_up'"),
    ("INSERT ON verdicts", "NEW.source = 'follow_up'"),
    ("UPDATE OF verdict ON runs", "NEW.verdict_source = 'follow_up'"),
    ("INSERT ON verdicts", "NEW.source = 'model'"),
    ("UPDATE OF verdict ON runs", "NEW.verdict_source = 'model'"),
    ("INSERT ON effects", "EXISTS (SELECT 1 FROM effects WHERE run_id = NEW.run_id)"),
    ("INSERT ON verdicts", "NEW.source = 'owner'"),
    ("UPDATE OF verdict ON runs", "NEW.verdict_source = 'owner'"),
    ("UPDATE OF sealed ON cases", "1"),
    ("INSERT ON case_works", "NOT EXISTS (SELECT 1 FROM case_works)"),
    // The second case is in the row of the first by then.
    ("INSERT ON case_works", "EXISTS (SELECT 1 FROM case_works)"),
];
const DECIDED: [Place; 3] = [
    ("INSERT ON asked_runs", "NEW.topic = 'answered' AND NEW.done"),
    ("INSERT ON decisions", "NEW.question = 'answered'"),
    ("UPDATE OF verdict ON runs", "NEW.verdict_source = 'model'"),
];

async fn counted(pool: &SqlitePool, sql: &'static str) -> BTreeMap<String, i64> {
    sqlx::query_as::<_, (String, i64)>(sql).fetch_all(pool).await.unwrap().into_iter().collect()
}

async fn killed_while_judging(place: Place, decides: bool) {
    let about = format!("{place:?}, with a decision model: {decides}");
    let model = ModelServer::start().await;
    model.follow(judge_of_answers);
    let more = if decides { deciding(&model) } else { String::new() };
    let server = Server::with(&model, &quiet(&more)).await;
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    for name in ["museum", "first", "second"] {
        store.thread(user, Some(name), Origin::Web).await.unwrap();
    }
    for content in ["The user likes paintings.", "The user lives in Bonn."] {
        put(&store, content, Source::Owner).await;
    }
    pool.close().await;

    let pool = killed_in(&server, place, ask_and_rate(&server)).await;
    assert_whole(&pool, &about).await;
    let saved = counted(&pool, "SELECT topic, COUNT(*) FROM asked_runs WHERE done GROUP BY topic").await;
    pool.close().await;

    let before = model.requests().len();
    let mut last = server.start().await;
    ask_and_rate(&server).await;
    // Time for something to be asked a second time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_whole(&pool, &about).await;
    assert_at_rest(&pool, &about).await;
    let asked = model.requests().split_off(before);
    for (topic, runs) in ASKED {
        let again = asked.iter().filter(|request| self::topic(request) == Some(topic)).count();
        // The two runs with the same request have a case one after the other.
        let runs = if topic == "case" { 2 } else { runs };
        let saved = saved.get(topic).map_or(0, |saved| usize::try_from(*saved).unwrap());
        assert_eq!(again, runs - saved, "{topic} was asked about what is saved, or was not asked: {about}");
    }
    let verdicts = "SELECT run_id || ' ' || source || ' ' || verdict FROM verdicts ORDER BY run_id, source";
    let expected = [
        "1 follow_up not_met",
        "1 model met",
        "2 model met",
        "3 model met",
        "3 owner met",
        "4 model met",
        "4 owner met",
    ];
    assert_eq!(texts(&pool, verdicts).await, expected, "{about}");
    let tries =
        "SELECT DISTINCT topic || ' ' || tries FROM asked_runs WHERE done AND (topic <> 'answered' OR ?) ORDER BY 1";
    // One that was asked in its check has no try.
    let tries: Vec<String> = sqlx::query_scalar(tries).bind(!decides).fetch_all(&pool).await.unwrap();
    let expected: &[&str] =
        if decides { &["case 1", "follow_up 1", "used 1"] } else { &["answered 1", "case 1", "follow_up 1", "used 1"] };
    assert_eq!(tries, expected, "{about}");
    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM effects").await, [8], "{about}");
    let cases = "SELECT run_id || ' ' || state || ' ' || judged || ' ' || (spec ->> '$.messages[0]') FROM cases";
    assert_eq!(texts(&pool, cases).await, [format!("4 active 0 {LARGER}")], "{about}");
    pool.close().await;
    assert_eq!(model.refused(), 0, "{about}");
}

#[tokio::test]
async fn what_is_said_of_a_run_survives_a_kill_in_each_place() {
    let places = SAID.map(|place| (place, false)).into_iter().chain(DECIDED.map(|place| (place, true)));
    let killed = futures_util::stream::iter(places).map(|(place, decides)| killed_while_judging(place, decides));
    killed.buffer_unordered(ABREAST).collect::<Vec<()>>().await;
}

async fn put(store: &Store, content: &str, source: Source) -> i64 {
    let stated = source == Source::Owner;
    let memory = NewMemory { content: content.into(), source, stated, outside: false, quote: None, asked: None };
    match store.add_memory(memory, OffsetDateTime::now_utc()).await.unwrap() {
        Added::New(memory) => memory.id,
        Added::Known(memory) => panic!("known: {memory:?}"),
    }
}

/// Runs of which those with something from finished conversations failed, and those without it did not.
async fn harmed(server: &Server) {
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let thread = store.thread(user, Some("home"), Origin::Web).await.unwrap().id;
    let memory = put(&store, "The user has a boat.", Source::Harvest).await;
    for at in 0..16 {
        let (is_left_out, now) = (at % 2 == 0, OffsetDateTime::now_utc());
        let sql =
            "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?1, 'chat', 'done', ?2, ?2)";
        let run = sqlx::query(sql).bind(thread).bind(now).execute(&pool).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, 'user', 'Hi', ?)";
        sqlx::query(sql).bind(thread).bind(run).bind(now).execute(&pool).await.unwrap();
        let verdict = if is_left_out { Verdict::Met } else { Verdict::NotMet };
        store.judge_run(run, VerdictSource::Owner, Some(verdict), None, None, now).await.unwrap();
        // After the verdict, so that no judge is asked about it.
        let sql = "INSERT INTO shown (run_id, kind, item, place, could_be_withheld, withheld, source_withheld)
                   VALUES (?1, 'memory', ?2, 0, 1, ?3, ?3)";
        sqlx::query(sql).bind(run).bind(memory).bind(is_left_out).execute(&pool).await.unwrap();
    }
    // A whole window has passed since the last look.
    let begun = OffsetDateTime::now_utc() - Duration::from_secs(57 * 24 * 60 * 60);
    let sql = "INSERT INTO stricter (source, steps, looked_at) VALUES ('harvest', 0, ?)";
    sqlx::query(sql).bind(begun).execute(&pool).await.unwrap();
    sqlx::query("UPDATE asked_runs SET done = 1").execute(&pool).await.unwrap();
    pool.close().await;
}

const ACTED: [Place; 6] = [
    ("INSERT ON changed", "NEW.kind = 'source'"),
    ("UPDATE OF steps ON stricter", "1"),
    ("INSERT ON acts", "NEW.loop = 'sources'"),
    ("INSERT ON messages", "NEW.role = 'assistant' AND NEW.content LIKE 'I have changed this %'"),
    ("INSERT ON told_acts", "1"),
    // The message is there by then, and the thread is about to be moved up in the list.
    ("UPDATE OF updated_at ON threads", "EXISTS (SELECT 1 FROM messages WHERE content LIKE 'I have changed this %')"),
];

async fn killed_while_acting(place: Place) {
    let about = format!("{place:?}");
    let model = ModelServer::start().await;
    model.follow(|_| (Duration::from_millis(10), Reply::Status(500, "{}".into())));
    let server = Server::with(&model, &quiet(&format!("answers = false\n{}", deciding(&model)))).await;
    harmed(&server).await;
    let told = "SELECT COUNT(*) FROM told_acts WHERE run_id IS NOT NULL";
    let pool = killed_in(&server, place, server.until(told)).await;
    assert_whole(&pool, &about).await;
    pool.close().await;

    let mut last = server.start().await;
    server.until(told).await;
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_whole(&pool, &about).await;
    assert_at_rest(&pool, &about).await;
    assert_eq!(texts(&pool, "SELECT source || ' ' || steps FROM stricter WHERE steps").await, ["harvest 1"], "{about}");
    assert_eq!(texts(&pool, "SELECT loop || ' ' || act FROM acts").await, ["sources stricter"], "{about}");
    assert_eq!(numbers(&pool, told).await, [1], "{about}");
    pool.close().await;
}

#[tokio::test]
async fn a_step_of_a_source_is_taken_once_and_told_once() {
    futures_util::stream::iter(ACTED).map(killed_while_acting).buffer_unordered(ABREAST).collect::<Vec<()>>().await;
}

/// A dream that nothing has used for long enough, and results by which the first recipe is worse than the second.
async fn dreamt(server: &Server) {
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let now = OffsetDateTime::now_utc();
    let day = Duration::from_secs(24 * 60 * 60);
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let thread = store.thread(user, Some("home"), Origin::Web).await.unwrap().id;
    let other = put(&store, "The user has a boat.", Source::Harvest).await;
    let dream = support::dream_in(&store, &pool, "The user rows before work.", &[], now - 40 * day).await;
    for ago in 1..=35 {
        let at = now - ago * day;
        let sql =
            "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?1, 'chat', 'done', ?2, ?2)";
        let run = sqlx::query(sql).bind(thread).bind(at).execute(&pool).await.unwrap().last_insert_rowid();
        for memory in [other, dream] {
            let sql =
                "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, 0, 0, 'm w')";
            sqlx::query(sql).bind(run).bind(memory).execute(&pool).await.unwrap();
        }
        sqlx::query("INSERT INTO asked_runs (topic, run_id, done) VALUES ('used', ?, 1)")
            .bind(run)
            .execute(&pool)
            .await
            .unwrap();
        let sql = "INSERT INTO dream_nights (night, drawn) VALUES (?, '[]')";
        sqlx::query(sql).bind(at.date().to_string()).execute(&pool).await.unwrap();
    }
    for at in 0..40 {
        let (recipe, is_useful) = (1 + at % 2, at % 2 == 1);
        let sql =
            "INSERT INTO dreams (id, recipe_id, night, status, created_at) VALUES (?, ?, '2026-01-01', 'done', ?)";
        // Before the one that is still open.
        let query = sqlx::query(sql).bind(at - 100).bind(recipe).bind(now - 50 * day);
        query.execute(&pool).await.unwrap();
        let sql = "INSERT INTO dreamt (dream_id, kind, item, useful, judged_at) VALUES (?1, 'experiment', ?1, ?2, ?3)";
        sqlx::query(sql).bind(at - 100).bind(is_useful).bind(now - day).execute(&pool).await.unwrap();
    }
    sqlx::query("UPDATE asked_runs SET done = 1").execute(&pool).await.unwrap();
    pool.close().await;
}

const DREAMT: [Place; 7] = [
    ("UPDATE OF state ON memories", "NEW.state = 'deleted'"),
    ("INSERT ON changed", "NEW.kind = 'memory' AND NEW.after ->> 'state' = 'deleted'"),
    ("UPDATE OF judged_at ON dreamt", "1"),
    ("INSERT ON recipes", "NEW.parent IS NOT NULL"),
    ("UPDATE OF state ON recipes", "NEW.state = 'replaced'"),
    ("INSERT ON changed", "NEW.kind = 'recipe'"),
    ("INSERT ON acts", "NEW.loop = 'dreams' AND NEW.act = 'replace'"),
];

async fn killed_while_dreaming(place: Place) {
    let about = format!("{place:?}");
    let model = ModelServer::start().await;
    // No other words for a task, so a number moves.
    model.follow(|_| (Duration::from_millis(10), Reply::Text(json!({"text": ""}).to_string())));
    let server = Server::with(&model, &quiet("answers = false\n")).await;
    dreamt(&server).await;
    let done = "SELECT COUNT(*) = 2 FROM acts WHERE loop = 'dreams'";
    let pool = killed_in(&server, place, server.until(done)).await;
    assert_whole(&pool, &about).await;
    pool.close().await;

    let mut last = server.start().await;
    server.until(done).await;
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_whole(&pool, &about).await;
    assert_at_rest(&pool, &about).await;
    assert_eq!(texts(&pool, "SELECT act FROM acts ORDER BY act").await, ["replace", "retire"], "{about}");
    let recipes = "SELECT id || ' ' || parent FROM recipes WHERE parent IS NOT NULL";
    assert_eq!(texts(&pool, recipes).await, ["10 2"], "{about}");
    assert_eq!(numbers(&pool, "SELECT id FROM recipes WHERE state = 'replaced'").await, [1], "{about}");
    pool.close().await;
}

#[tokio::test]
async fn a_dream_is_judged_and_a_recipe_replaced_whole_or_not_at_all() {
    let killed = futures_util::stream::iter(DREAMT).map(killed_while_dreaming);
    killed.buffer_unordered(ABREAST).collect::<Vec<()>>().await;
}

const READ: &str = "Read gate.txt and the page, and write down what they say.";
const MORE: &str = "And what about the shed?";

/// Reads a file and a page and saves something of each kind from there.
fn learner(request: &Value, page: &str) -> (Duration, Reply) {
    let wait = Duration::from_millis(20);
    let names = names(request);
    if !names.is_empty() {
        let answers: Map<String, Value> = names.iter().map(|name| (name.clone(), "no".into())).collect();
        return (wait, Reply::Text(Value::Object(answers).to_string()));
    }
    let messages = request["messages"].as_array().unwrap();
    let said = messages.iter().rposition(|message| message["role"] == "user").unwrap();
    let rounds = messages[said..].iter().filter(|message| message["tool_calls"].is_array()).count();
    let call = |name: &str, args: Value| (name.to_owned(), args.to_string());
    let memory = |entry: &str| call("append_memory", json!({"entry": entry}));
    let is_more = messages[said]["content"].as_str().unwrap().contains(MORE);
    let calls = match (is_more, rounds) {
        (false, 0) => vec![call("read_file", json!({"path": "gate.txt"})), call("fetch_url", json!({"url": page}))],
        (false, 1) => vec![
            memory("The garden gate opens at nine."),
            memory("The fence is two metres high."),
            call(
                "skill",
                json!({"action": "add", "skill_name": "open-gate", "summary": "Opens it", "documentation": "1. Turn the key."}),
            ),
            call("task", json!({"action": "add", "content": "Oil the gate"})),
        ],
        (true, 0) => vec![memory("The shed is green.")],
        _ => return (wait, Reply::Text("It is written down.".into())),
    };
    (wait, Reply::Calls(None, calls))
}

/// In one transaction all of it goes, with the note that nothing is learned from there again.
const HALF_TAKEN: [(&str, &str); 2] = [
    (
        "something that was taken back, and something that was not",
        "SELECT kind || ' ' || item || ' ' || gone FROM (
           SELECT 'memory' AS kind, id AS item, state <> 'active' AS gone FROM memories WHERE source <> 'owner'
           UNION ALL SELECT 'skill', id, version_id IS NULL OR state <> 'active' FROM skills
           UNION ALL SELECT 'task', id, status <> 'active' FROM tasks)
         WHERE gone <> EXISTS (SELECT 1 FROM taken_back) OR gone <> EXISTS (SELECT 1 FROM unlearned_runs)
            OR gone <> (2 = (SELECT COUNT(*) FROM unlearned_runs))",
    ),
    (
        "a page that is known by one of its two addresses",
        "SELECT 'run ' || run_id FROM readings WHERE kind = 'page' GROUP BY run_id HAVING COUNT(*) <> 2",
    ),
];

const UNDONE: [Place; 9] = [
    ("INSERT ON readings", "EXISTS (SELECT 1 FROM readings WHERE kind = 'page')"),
    ("INSERT ON taken_back", "1"),
    ("INSERT ON changed", "NEW.kind = 'memory' AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'owner'"),
    (
        "INSERT ON changed",
        "NEW.kind = 'memory' AND (SELECT COUNT(*) FROM memories WHERE state = 'deleted') >= 2
         AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'owner'",
    ),
    (
        "INSERT ON changed",
        "NEW.kind IN ('skill','version') AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'owner'",
    ),
    ("UPDATE OF status ON tasks", "NEW.status = 'deleted'"),
    ("INSERT ON changed", "NEW.kind = 'task' AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'owner'"),
    ("INSERT ON unlearned_runs", "1"),
    ("INSERT ON unlearned_runs", "EXISTS (SELECT 1 FROM unlearned_runs)"),
];

const ALL_SAVED: &str = "SELECT NOT EXISTS (SELECT 1 FROM runs WHERE ended_at IS NULL)";

async fn learn_and_take_back(server: &Server) {
    say(server, "garden", READ).await;
    server.until(ALL_SAVED).await;
    say(server, "garden", MORE).await;
    server.until(ALL_SAVED).await;
    server.ask("loops/undo", Some(json!({"file": "gate.txt"}))).await;
}

async fn assert_taken_whole(pool: &SqlitePool, about: &str) {
    assert_whole(pool, about).await;
    for (what, sql) in HALF_TAKEN {
        assert_eq!(texts(pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
}

async fn killed_while_taking_back(place: Place) {
    let about = format!("{place:?}");
    let model = ModelServer::start().await;
    let moved = || async { Redirect::temporary("/page") };
    let pages = Router::new().route("/page", get(|| async { "The fence is high." })).route("/old", get(moved));
    let site = Site::start(pages).await;
    let page = site.url("/old");
    model.follow_with(move |request| learner(request, &page));
    let more = "answers = false\n[app.fetch]\nallow_private = [\"127.0.0.0/8\"]\n";
    let server = Server::with(&model, &quiet(more)).await;
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    store.thread(user, Some("garden"), Origin::Web).await.unwrap();
    put(&store, "The user has a garden.", Source::Owner).await;
    pool.close().await;
    let workspace = server.dir.path().join("data/workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("gate.txt"), "The gate opens at nine.\n").unwrap();

    let pool = killed_in(&server, place, learn_and_take_back(&server)).await;
    assert_taken_whole(&pool, &about).await;
    assert_eq!(numbers(&pool, "SELECT COUNT(*) FROM taken_back").await, [0], "{about}");
    pool.close().await;

    let mut last = server.start().await;
    learn_and_take_back(&server).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_taken_whole(&pool, &about).await;
    assert_at_rest(&pool, &about).await;
    let left = "SELECT content FROM memories WHERE state = 'active' UNION ALL SELECT content FROM tasks WHERE status = 'active'
                UNION ALL SELECT name FROM skills WHERE state = 'active' AND version_id IS NOT NULL";
    assert_eq!(texts(&pool, left).await, ["The user has a garden."], "{about}");
    let gone = "SELECT COUNT(*) FROM memories WHERE state = 'deleted'";
    assert_eq!(numbers(&pool, gone).await, [3], "{about}");
    pool.close().await;
}

#[tokio::test]
async fn what_came_from_one_file_is_taken_back_whole_or_not_at_all() {
    let killed = futures_util::stream::iter(UNDONE).map(killed_while_taking_back);
    killed.buffer_unordered(ABREAST).collect::<Vec<()>>().await;
}

/// The owner turns the questions off while one is open, and the server is killed while it starts with that.
#[tokio::test]
async fn questions_that_are_turned_off_are_all_closed_or_none() {
    let model = ModelServer::start().await;
    model.follow(|_| (Duration::from_millis(10), Reply::Status(500, "{}".into())));
    let server = Server::with(&model, &quiet("")).await;
    harmed(&server).await;
    server.change("UPDATE asked_runs SET done = 0").await;
    server.change("INSERT OR IGNORE INTO asked_runs (run_id, topic) SELECT id, 'answered' FROM runs").await;
    let config = server.dir.path().join("etc/config.toml");
    let text = std::fs::read_to_string(&config).unwrap().replace("[app.checks]\n", "[app.checks]\nanswers = false\n");
    std::fs::write(&config, text).unwrap();

    let place = ("UPDATE OF done ON asked_runs", "EXISTS (SELECT 1 FROM asked_runs WHERE topic = 'answered' AND done)");
    let pool = database(&server.file(), false).await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(hold(place))).execute(&pool).await.unwrap();
    pool.close().await;
    let running = server.start_to_port().await;
    let pool = killed_while_held(&server, place, running, std::future::pending()).await;
    let (on, open) =
        ("SELECT is_on FROM followed", "SELECT COUNT(*) FROM asked_runs WHERE topic = 'answered' AND NOT done");
    assert_eq!((numbers(&pool, on).await, numbers(&pool, open).await), (vec![1], vec![16]));
    pool.close().await;

    let mut last = server.start().await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_eq!((numbers(&pool, on).await, numbers(&pool, open).await), (vec![0], vec![0]));
    pool.close().await;
}
