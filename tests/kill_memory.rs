//! The real server, ended by a real SIGKILL while a chat saves memories, skills and tasks and while the librarian
//! harvests, merges, drafts, acts by itself and puts in use what waited before an update.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::BuildHasher;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use kuang::background::schedule::Schedule;
use kuang::checks::{Matter, Wordings};
use kuang::config::Settings;
use kuang::llm::Pool;
use kuang::memory::words;
use kuang::store::changes::{Source, Undone, What};
use kuang::store::memories::{Added, NewMemory};
use kuang::store::skills::{AddedVersion, NewVersion};
use kuang::store::{Added as AddedTask, NewTask, Origin, Question, Store, TaskMode, Verdict, VerdictSource};
use serde_json::{Map, Value, json};
use sqlx::{Row, SqlitePool};
use support::model_server::{ModelServer, Reply};
use support::server::{ABREAST, Server, assert_at_rest, database, numbers, texts};
use time::OffsetDateTime;

// What the owner says while the server is killed.
const HOME: &str = "Remember that I live in Bonn near the river, and that the heating is checked in May. Write down how to \
                    bleed a radiator, and see what notes.txt says about it.";
const CHOIR: &str = "Remember that I sing in a choir on Fridays, and how to tune a piano.";

const DOG: &str = "The user has a dog called Bello.";
const BELLO: &str = "The dog of the user, Bello, is 7 years old.";
const BOTH: &str = "The user has a dog called Bello, who is 7 years old.";
const NURSE_IN_BONN: &str = "The user works as a nurse at a hospital in Bonn.";
const NURSE: &str = "The user is a nurse.";
const CITY: &str = "The user lives in Bonn.";
const RIVER: &str = "The user lives in Bonn near the river.";
const GREEN: &str = "The user likes green tea.";
const BLACK: &str = "The user likes black tea.";
const HEATING: &str = "The heating of the user is checked in May.";
const KEY_IN_BOX: &str = "The radiator key is in the blue box.";
const SINGS: &str = "The user sings in a choir on Fridays.";

// What waited for the owner before the update.
const BICYCLE: &str = "The user has a bicycle.";
const CANOE: &str = "The user has a canoe.";
const MENDS: [&str; 2] = ["1. Look for the hole.", "1. Look for the hole.\n2. Glue it."];

/// Two that a model has failed with twice before the update: it says that both are needed, and fails to write one sentence.
const CELLOS: [&str; 2] = ["The user plays the cello.", "The user has a cello from 1890."];
/// Work that a model has failed with twice before the update, and does a third time.
const BINDING: &str = "Bind the pages of the old atlas";

/// The first is there and paused, and the chat adds the second and changes that then.
const TASKS: [&str; 2] = ["1 active Read the meter", "2 active Bleed the radiator again"];

/// Confirmed work that a judge says no skill is to be drafted from.
const SPEECH: &str = "Write a speech for the birthday of my mother";

/// The words of the owner in earlier conversations, and what a harvest makes of them.
const FACTS: [(&str, &str); 7] = [
    ("My dog is called Bello and sleeps a lot.", DOG),
    ("I work as a nurse at a hospital in Bonn.", NURSE_IN_BONN),
    ("I always drink green tea in the morning.", GREEN),
    ("Bello, my dog, is 7 years old.", BELLO),
    ("As I said, I am a nurse by profession.", NURSE),
    ("In the evening I like black tea best.", BLACK),
    ("I have lived in Bonn for years now.", CITY),
];

/// How two memories relate of which the first is given first. Of all others the model says that they are different.
const RELATIONS: [(&str, &str, &str); 4] = [
    (DOG, BELLO, "both_needed"),
    (NURSE_IN_BONN, NURSE, "first_says_all"),
    (RIVER, CITY, "first_says_all"),
    (CELLOS[0], CELLOS[1], "both_needed"),
];

/// Every memory there is in the end.
const MEMORIES: [&str; 16] = [
    "active The heating of the user is checked in May.",
    "active The radiator key is in the blue box.",
    "active The user has a bicycle.",
    "active The user has a canoe.",
    "active The user has a cello from 1890.",
    "active The user has a dog called Bello, who is 7 years old.",
    "active The user likes black tea.",
    "active The user likes green tea.",
    "active The user lives in Bonn near the river.",
    "active The user plays the cello.",
    "active The user sings in a choir on Fridays.",
    "active The user works as a nurse at a hospital in Bonn.",
    "replaced The dog of the user, Bello, is 7 years old.",
    "replaced The user has a dog called Bello.",
    "replaced The user is a nurse.",
    "replaced The user lives in Bonn.",
];
const VERSIONS: [&str; 6] = [
    "bleed-radiator 1 approved 0",
    "bleed-radiator 2 approved 1",
    "mend-bicycle 1 rejected 0",
    "mend-bicycle 2 approved 1",
    "save-database 1 approved 1",
    "tune-piano 1 approved 1",
];
const CHANGES: [&str; 9] = [
    "added chat 6",
    "added draft 1",
    "added harvest 7",
    "added import 5",
    "approved update 3",
    "edited chat 1",
    "edited import 1",
    "merged merge 3",
    "rejected update 1",
];

/// The model, and the endpoint for embeddings too. It goes only by what it is asked, because it is asked again after a
/// kill, and in another order.
fn model(request: &Value) -> (Duration, Reply) {
    if let Some(texts) = request["input"].as_array() {
        let vector = |text: &Value| (0..14).map(|axis| f64::from(axis == direction(text.as_str().unwrap()))).collect();
        let vectors = texts.iter().enumerate().map(|(index, text)| {
            let vector: Vec<f64> = vector(text);
            json!({"index": index, "embedding": vector})
        });
        let data: Vec<Value> = vectors.collect();
        return (Duration::from_millis(20), Reply::Status(200, json!({"data": data}).to_string()));
    }
    let messages = request["messages"].as_array().unwrap();
    let content = |message: &Value| message["content"].as_str().unwrap_or_default().to_owned();
    let asked = content(messages.last().unwrap());
    let form = &request["response_format"]["json_schema"]["schema"]["properties"];
    let wait = Duration::from_millis(if form.is_null() { 50 } else { 120 });
    let is_judge = |form: &Map<String, Value>| {
        let matters = ["about_user_", "lasting_", "planted_", "repeatable", "new_skill"];
        form.keys().all(|name| matters.iter().any(|matter| name.starts_with(matter)))
    };
    let answer = if let Some(form) = form.as_object().filter(|form| is_judge(form)) {
        let is_no = |name: &str| name.starts_with("planted_") || name == "repeatable" && asked.contains(SPEECH);
        let answer = |name: &String| (name.clone(), if is_no(name) { "no" } else { "yes" }.into());
        form.keys().map(answer).collect::<Map<_, _>>().into()
    } else if !form["facts"].is_null() {
        json!({"facts": facts(&asked)})
    } else if !form["relation"].is_null() {
        json!({"relation": relation(&asked)})
    } else if !form["text"].is_null() && asked.contains("cello") {
        return (wait, Reply::Status(500, "{}".into()));
    } else if !form["text"].is_null() {
        json!({"text": BOTH})
    } else if !form["documentation"].is_null() && asked.contains(BINDING) {
        return (wait, Reply::Text("I would rather not.".into()));
    } else if !form["documentation"].is_null() {
        if asked.contains("database of the shop") {
            let steps = "1. Run `dump <database>`.\n2. Look at the size of the file.";
            json!({"skill": true, "name": "save-database", "summary": "Saves a database", "documentation": steps})
        } else {
            json!({"skill": false, "name": "", "summary": "", "documentation": ""})
        }
    } else {
        let said = messages.iter().rposition(|message| message["role"] == "user").unwrap();
        let rounds = messages[said..].iter().filter(|message| message["tool_calls"].is_array()).count();
        return (wait, chat(&content(&messages[said]), rounds));
    };
    (wait, Reply::Text(answer.to_string()))
}

/// Two texts are near each other if they have the same direction, and only then.
fn direction(text: &str) -> i32 {
    let about = [
        "who is 7",
        "Bello",
        "nurse",
        " tea",
        "heating",
        "choir",
        "lives in Bonn",
        "database",
        "tomatoes",
        "bicycle",
        "canoe",
        "cello",
        "atlas",
    ];
    about.iter().position(|about| text.contains(about)).map_or(13, |at| i32::try_from(at).unwrap())
}

fn facts(transcript: &str) -> Vec<Value> {
    let said = FACTS.iter().filter(|(words, _)| transcript.contains(words));
    said.map(|(words, fact)| json!({"fact": fact, "quote": words})).collect()
}

fn relation(asked: &str) -> &'static str {
    let given = |label: &str| -> String {
        let line = asked.lines().find_map(|line| line.strip_prefix(label)).unwrap();
        serde_json::from_str(line).unwrap()
    };
    let (first, second) = (given("First: "), given("Second: "));
    let is = |(one, other, _): &&(&str, &str, &str)| {
        [(one, other), (other, one)].iter().any(|(one, other)| (first.as_str(), second.as_str()) == (**one, **other))
    };
    match RELATIONS.iter().find(is) {
        Some((_, _, "both_needed")) => "both_needed",
        Some((one, ..)) if *one == first => "first_says_all",
        Some(_) => "second_says_all",
        None => "different",
    }
}

/// `rounds` is how many answers with calls there were since this was said.
fn chat(said: &str, rounds: usize) -> Reply {
    let call = |name: &str, args: Value| (name.to_owned(), args.to_string());
    let memory = |entry: &str, quote: &str| call("append_memory", json!({"entry": entry, "quote": quote}));
    let skill = |name: &str, steps: &str| {
        call("skill", json!({"action": "add", "skill_name": name, "summary": "How it is done", "documentation": steps}))
    };
    let task = |args: Value| call("task", args);
    let calls = match (said, rounds) {
        (HOME, 0) => vec![
            memory(RIVER, "I live in Bonn near the river"),
            memory(HEATING, ""),
            skill("bleed-radiator", "1. Stop the pump.\n2. Open the valve."),
        ],
        // From here on there is outside content in view, so a judge is asked before anything is saved.
        (HOME, 1) => vec![call("read_file", json!({"path": "notes.txt"}))],
        (HOME, 2) => vec![
            memory(KEY_IN_BOX, ""),
            skill("bleed-radiator", "1. Stop the pump.\n2. Open the valve.\n3. Close it once water comes."),
            task(json!({"action": "add", "content": "Bleed the radiator", "execution_mode": "autonomous_silent",
                        "ai_prompt": "Say how it is done.", "schedule_type": "once", "at": "in 2 days"})),
        ],
        (HOME, 3) => vec![
            task(json!({"action": "update", "task_id": 2, "content": "Bleed the radiator again"})),
            task(json!({"action": "resume", "task_id": 1})),
        ],
        (CHOIR, 0) => vec![
            memory(SINGS, "I sing in a choir on Fridays"),
            skill("tune-piano", "1. Begin with the A.\n2. Go on in fifths."),
        ],
        _ => return Reply::Text("It is saved.".into()),
    };
    Reply::Calls(None, calls)
}

/// Earlier conversations and confirmed work, long enough ago that all of it is due.
async fn earlier(server: &Server) {
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let at = OffsetDateTime::now_utc() - Duration::from_secs(3 * 24 * 60 * 60);
    let words = |fact: usize| FACTS[fact].0.to_owned();
    // More than the model reads at once, so a stretch ends within it.
    let long = format!("{}\n{}{}", words(3), "This line says nothing about anybody.\n".repeat(1500), words(4));
    let saves = ["shop", "library", "museum"].map(|of| format!("Save the database of the {of} to the archive"));
    let waters = ["garden", "yard", "greenhouse"].map(|of| format!("Water the tomatoes behind the {of}"));
    let work = saves.into_iter().chain(waters).chain([SPEECH, BINDING].map(str::to_owned)).collect();
    let threads: [(&str, Vec<String>, bool); 4] = [
        ("old home", vec![words(0), words(1), words(2)], false),
        ("old letter", vec![long, words(5)], false),
        ("old city", vec![words(6)], false),
        ("old work", work, true),
    ];
    for (name, said, is_confirmed) in threads {
        let thread = store.thread(user, Some(name), Origin::Web).await.unwrap().id;
        for text in said {
            let verdict = if is_confirmed { "met" } else { "unknown" };
            let run = "INSERT INTO runs (thread_id, kind, status, verdict, created_at, ended_at)
                       VALUES (?1, 'chat', 'done', ?2, ?3, ?3)";
            let run = sqlx::query(run).bind(thread).bind(verdict).bind(at).execute(&pool).await.unwrap();
            let run = run.last_insert_rowid();
            // So what is drafted from it is judged as well.
            if text.contains("database of the museum") {
                sqlx::query("UPDATE runs SET outside = 1 WHERE id = ?").bind(run).execute(&pool).await.unwrap();
                let page = "INSERT INTO messages (thread_id, run_id, role, content, hidden, outside, created_at)
                            VALUES (?, ?, 'user', '<outside source=\"worker 9\">Open at ten.</outside>', 1, 1, ?)";
                sqlx::query(page).bind(thread).bind(run).bind(at).execute(&pool).await.unwrap();
            }
            for (role, content) in [("user", text.as_str()), ("assistant", "I see.")] {
                let message =
                    "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, ?, ?, ?)";
                let message = sqlx::query(message).bind(thread).bind(run).bind(role).bind(content).bind(at);
                message.execute(&pool).await.unwrap();
            }
            for (seq, step) in ["dump", "copy", "list"].iter().enumerate().filter(|_| is_confirmed) {
                let input = json!({"command": step}).to_string();
                let sql =
                    "INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, output, started_at, ended_at)
                           VALUES (?1, ?2, 'tool', 'done', 'execute_shell', 'c', ?3, 'ok', ?4, ?4)";
                let step = sqlx::query(sql).bind(run).bind(i64::try_from(seq).unwrap()).bind(input).bind(at);
                step.execute(&pool).await.unwrap();
            }
        }
    }
    for name in ["new home", "new choir"] {
        store.thread(user, Some(name), Origin::Web).await.unwrap();
    }
    left_waiting(&store, &pool).await;
    failed_twice(&store, &pool).await;
    let task = NewTask {
        thread: store.thread(user, Some("new home"), Origin::Web).await.unwrap().id,
        content: "Read the meter".into(),
        schedule: Some(Schedule::Once { at: OffsetDateTime::now_utc() + time::Duration::days(2) }),
        mode: TaskMode::AutonomousSilent,
        prompt: Some("Read it.".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    store.add_task(task, OffsetDateTime::now_utc(), "UTC").await.unwrap();
    assert!(store.pause_task(1).await.unwrap());
    pool.close().await;
    let workspace = server.dir.path().join("data/workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("notes.txt"), "Close the valve once water comes.\n").unwrap();
}

/// As in a database from before the update.
async fn left_waiting(store: &Store, pool: &SqlitePool) {
    let now = OffsetDateTime::now_utc();
    for content in [BICYCLE, CANOE] {
        let source = Source::Import;
        let memory =
            NewMemory { content: content.into(), source, stated: false, outside: false, quote: None, asked: None };
        let Added::New(memory) = store.add_memory(memory, now).await.unwrap() else { panic!("known: {content}") };
        support::make_waiting(pool, memory.id).await;
    }
    for documentation in MENDS {
        let version = NewVersion {
            name: "mend-bicycle".into(),
            summary: Some("How it is done".into()),
            documentation: documentation.into(),
            source: Source::Import,
            outside: false,
            asked: None,
        };
        let AddedVersion::New(added) = store.add_version(version, now).await.unwrap() else { panic!("known") };
        support::make_version_waiting(pool, added.version.id).await;
    }
}

async fn failed_twice(store: &Store, pool: &SqlitePool) {
    for content in CELLOS {
        let source = Source::Import;
        let memory =
            NewMemory { content: content.into(), source, stated: false, outside: false, quote: None, asked: None };
        store.add_memory(memory, OffsetDateTime::now_utc()).await.unwrap();
    }
    for sql in [
        "UPDATE memories SET tries = 2, again_at = '2026-01-01T00:00:00Z' WHERE content LIKE '%cello%'",
        "INSERT INTO drafts (status, tries, again_at, created_at)
         VALUES ('trying', 2, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        "INSERT INTO draft_runs (draft_id, run_id)
         SELECT 1, run_id FROM messages WHERE role = 'user' AND content LIKE '%atlas%'",
    ] {
        assert!(sqlx::query(sql).execute(pool).await.unwrap().rows_affected() > 0, "{sql}");
    }
}

/// Nothing is left to do, for the chats and for the librarian.
const SETTLED: &str = "SELECT
    NOT EXISTS (SELECT 1 FROM runs WHERE status <> 'done')
    AND 2 = (SELECT COUNT(DISTINCT m.thread_id) FROM messages m JOIN threads t ON t.id = m.thread_id
             WHERE t.name LIKE 'new %')
    AND NOT EXISTS (SELECT 1 FROM threads t WHERE t.name LIKE 'old %' AND NOT EXISTS (
        SELECT 1 FROM harvests WHERE thread_id = t.id AND status = 'done' AND chars_read IS NULL
          AND last_message = (SELECT MAX(id) FROM messages WHERE thread_id = t.id)))
    AND 4 = (SELECT COUNT(*) FROM drafts WHERE status <> 'trying')
    AND NOT EXISTS (SELECT 1 FROM memories WHERE state = 'waiting' OR state = 'active' AND NOT compared)
    AND NOT EXISTS (SELECT 1 FROM skill_versions WHERE state = 'waiting')
    AND NOT EXISTS (SELECT 1 FROM skills WHERE version_id IS NOT NULL
                      AND id NOT IN (SELECT item FROM vectors WHERE kind = 'skill'))
    AND (SELECT last_message FROM index_state) = (SELECT MAX(id) FROM messages)";

const MEMORY_OF_CHAT: &str = "SELECT COUNT(*) >= 1 FROM memories WHERE source = 'chat'";
const VERSION_OF_CHAT: &str = "SELECT COUNT(*) >= 1 FROM skill_versions WHERE source = 'chat'";
const HARVESTED: &str = "SELECT COUNT(*) >= 1 FROM harvests WHERE status = 'done'";

/// What there must never be, whenever the server is killed. Each gives the rows that are half there.
const HALF_DONE: [(&str, &str); 17] = [
    (
        "a state that the last change has not left",
        "WITH present(kind, item, standing) AS (
           SELECT 'memory', id, json_array(state, stated, replaced_by) FROM memories
           UNION ALL SELECT 'skill', id, json_array(state, version_id) FROM skills
           UNION ALL SELECT 'version', id, json_array(state, source) FROM skill_versions),
         logged(kind, item, standing) AS (
           SELECT kind, item, CASE kind
             WHEN 'memory' THEN json_array(after ->> 'state', after ->> 'stated', after ->> 'replaced_by')
             WHEN 'skill' THEN json_array(after ->> 'state', after ->> 'version_id')
             ELSE json_array(after ->> 'state', after ->> 'source') END
           FROM changed c
           WHERE change_id = (SELECT MAX(change_id) FROM changed WHERE kind = c.kind AND item = c.item))
         SELECT p.kind || ' ' || p.item || ' is ' || p.standing || ', logged ' || COALESCE(l.standing, 'nothing')
         FROM present p LEFT JOIN logged l USING (kind, item) WHERE p.standing IS NOT l.standing",
    ),
    (
        "a change that does not follow the one before",
        "SELECT kind || ' ' || item || ' in change ' || change_id FROM changed c
         WHERE before IS NOT (SELECT after FROM changed WHERE kind = c.kind AND item = c.item
                                AND change_id < c.change_id ORDER BY change_id DESC LIMIT 1)",
    ),
    ("a change of nothing", "SELECT what || ' ' || id FROM changes WHERE id NOT IN (SELECT change_id FROM changed)"),
    (
        "words of a memory",
        "SELECT 'memory ' || id FROM (SELECT rowid AS id FROM words_memories UNION ALL
                                      SELECT id FROM memories WHERE state = 'active')
         GROUP BY id HAVING COUNT(*) <> 2",
    ),
    (
        "words of a skill",
        "SELECT 'skill ' || id FROM (SELECT rowid AS id FROM words_skills UNION ALL
                                     SELECT id FROM skills WHERE state = 'active' AND version_id IS NOT NULL)
         GROUP BY id HAVING COUNT(*) <> 2",
    ),
    (
        "words of a message",
        "SELECT 'message ' || id FROM (SELECT rowid AS id FROM words_messages UNION ALL
                                       SELECT id FROM messages WHERE role IN ('user','assistant') AND NOT hidden
                                         AND content <> '' AND id <= (SELECT last_message FROM index_state))
         GROUP BY id HAVING COUNT(*) <> 2",
    ),
    (
        "a run that is confirmed or in the index, but not both and not to be looked at either",
        "SELECT 'run ' || id FROM (SELECT rowid AS id FROM words_runs UNION ALL SELECT id FROM confirmed_runs)
         WHERE id NOT IN (SELECT run_id FROM runs_to_index) AND (SELECT owner FROM index_state) IS NOT NULL
         GROUP BY id HAVING COUNT(*) <> 2
         UNION ALL SELECT 'vector of run ' || item FROM vectors
         WHERE kind = 'run' AND item NOT IN (SELECT rowid FROM words_runs)",
    ),
    (
        "facts without their stretch",
        "SELECT saved || ' saved, ' || there || ' there' FROM (
           SELECT (SELECT COALESCE(SUM(saved), 0) FROM harvests) AS saved,
                  (SELECT COUNT(*) FROM memories WHERE source = 'harvest') AS there)
         WHERE saved <> there",
    ),
    (
        "a memory without the answers of the judge, or the reverse",
        "SELECT 'memory ' || id FROM memories m
         WHERE CASE WHEN source = 'harvest' THEN 2 WHEN outside THEN 1 ELSE 0 END
               <> (SELECT COUNT(*) FROM decisions WHERE about = 'memory' AND item = m.id)
         UNION ALL SELECT 'answer ' || id FROM decisions
         WHERE about = 'memory' AND (item IS NULL OR item NOT IN (SELECT id FROM memories))",
    ),
    (
        "a version without the answer of the judge, or the reverse",
        "SELECT 'version ' || id FROM skill_versions v
         WHERE outside <> (SELECT COUNT(*) FROM decisions WHERE about = 'skill' AND item = v.id)
         UNION ALL SELECT 'answer ' || id FROM decisions
         WHERE about = 'skill' AND (item IS NULL OR item NOT IN (SELECT id FROM skill_versions))",
    ),
    (
        "a task that was added, changed or resumed without the answer of the judge, or the reverse",
        // A change that was made again after a kill was asked about again.
        "SELECT 'task ' || id FROM (
           SELECT id, content, status, (SELECT COUNT(*) FROM decisions WHERE about = 'task' AND item = t.id) AS answers
           FROM tasks t)
         WHERE CASE WHEN id = 1 THEN answers <> (status = 'active')
                    WHEN content = 'Bleed the radiator' THEN answers <> 1 ELSE answers < 2 END
         UNION ALL SELECT 'answer ' || id FROM decisions
         WHERE about = 'task' AND (item IS NULL OR item NOT IN (SELECT id FROM tasks))",
    ),
    (
        "a task that is cleared without an answer of the judge, or the reverse",
        "SELECT 'task ' || id FROM tasks t WHERE cleared <> EXISTS (
           SELECT 1 FROM decisions WHERE about = 'task' AND item = t.id AND answer = 'no')",
    ),
    (
        "a newer version in use while an older one still waits",
        "SELECT 'version ' || v.id FROM skill_versions v JOIN skills s ON s.id = v.skill_id
         JOIN skill_versions c ON c.id = s.version_id WHERE v.state = 'waiting' AND c.version > v.version",
    ),
    (
        "a merge without the answer of the judge, or an answer that has changed nothing or is there twice",
        "SELECT merges || ' merges, ' || answers || ' answers' FROM (
           SELECT (SELECT COUNT(*) FROM changes WHERE what = 'merged') AS merges,
                  (SELECT COUNT(*) FROM decisions d JOIN memories m ON m.id = d.item
                   WHERE about = 'pair' AND answer <> 'different' AND content NOT LIKE '%cello%') AS answers)
         WHERE merges <> answers
         UNION ALL SELECT 'memory ' || id FROM memories m WHERE content LIKE '%cello%' AND compared
           AND NOT EXISTS (SELECT 1 FROM decisions WHERE about = 'pair' AND m.id IN (item, other))
         UNION ALL SELECT 'answer ' || d.id FROM decisions d JOIN memories m ON m.id = d.item
         WHERE about = 'pair' AND (answer = 'different' OR content LIKE '%cello%')
           AND NOT EXISTS (SELECT 1 FROM memories WHERE id IN (d.item, d.other) AND compared)
         UNION ALL SELECT 'answers about ' || item || ' and ' || other FROM decisions WHERE about = 'pair'
         GROUP BY item, other HAVING COUNT(*) > 1",
    ),
    (
        "a draft without its version or its runs",
        "SELECT 'draft ' || id FROM drafts d
         WHERE (status = 'done') <> (version_id IS NOT NULL)
            -- One that a judge has said no to has its own run alone, and so has the one that has failed.
            OR CASE WHEN backend IS NULL OR status = 'failed' THEN 1 ELSE 3 END <> (SELECT COUNT(*) FROM draft_runs WHERE draft_id = d.id)
         UNION ALL SELECT 'version ' || id FROM skill_versions v
         WHERE source = 'draft' AND 1 <> (SELECT COUNT(*) FROM drafts WHERE version_id = v.id)",
    ),
    (
        "a draft without the two answers of the judge, or the reverse",
        "SELECT 'draft ' || id FROM drafts d
         WHERE CASE status WHEN 'trying' THEN 0 ELSE 2 END <> (
                     SELECT COUNT(*) FROM decisions WHERE about = 'run'
                       AND item = (SELECT MAX(run_id) FROM draft_runs WHERE draft_id = d.id))
         UNION ALL SELECT 'answer ' || id FROM decisions
         WHERE about = 'run' AND item NOT IN (SELECT MAX(run_id) FROM draft_runs GROUP BY draft_id)",
    ),
    (
        "a memory that was replaced by nothing",
        "SELECT 'memory ' || id FROM memories WHERE (state = 'replaced') <> (replaced_by IS NOT NULL)",
    ),
];

/// What holds at every moment.
async fn assert_nothing_half_done(pool: &SqlitePool, about: &str) {
    for (what, sql) in HALF_DONE {
        assert_eq!(texts(pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    assert_read_in_order(pool, about).await;
    assert_words(pool, about).await;
}

/// Each stretch begins where the one before has ended, so that no message is read twice or passed over.
async fn assert_read_in_order(pool: &SqlitePool, about: &str) {
    let messages = "SELECT thread_id, id FROM messages WHERE NOT hidden AND role <> 'tool' AND tool_calls IS NULL
                    ORDER BY thread_id, run_id, id";
    let mut unread: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (thread, message) in sqlx::query_as::<_, (i64, i64)>(messages).fetch_all(pool).await.unwrap() {
        unread.entry(thread).or_default().push(message);
    }
    let stretches = "SELECT thread_id, first_message, last_message, chars_read FROM harvests ORDER BY id";
    let stretches: Vec<(i64, i64, i64, Option<i64>)> = sqlx::query_as(stretches).fetch_all(pool).await.unwrap();
    let mut read_until: BTreeMap<i64, i64> = BTreeMap::new();
    for (thread, first, last, chars_read) in stretches {
        let unread = unread.get_mut(&thread).unwrap();
        assert_eq!(unread.first(), Some(&first), "thread {thread}, a stretch from {first} to {last}: {about}");
        let end = unread.iter().position(|message| *message == last).unwrap();
        // The rest of a message is for the next stretch.
        unread.drain(..end + usize::from(chars_read.is_none()));
        let before = read_until.remove(&thread).filter(|_| first == last).unwrap_or(0);
        if let Some(chars_read) = chars_read {
            assert!(chars_read > before, "thread {thread} goes back within message {last}: {about}");
            read_until.insert(thread, chars_read);
        }
    }
}

/// The index has the text that is in use, and not an earlier one.
async fn assert_words(pool: &SqlitePool, about: &str) {
    let mut db = pool.acquire().await.unwrap();
    for (table, sql) in [
        ("words_memories", "SELECT id, content FROM memories WHERE state = 'active'"),
        (
            "words_skills",
            "SELECT s.id, s.name || ' ' || v.summary || ' ' || v.documentation FROM skills s
             JOIN skill_versions v ON v.id = s.version_id WHERE s.state = 'active'",
        ),
    ] {
        let vocabulary = format!("CREATE VIRTUAL TABLE temp.of_{table} USING fts5vocab(main, {table}, instance)");
        sqlx::query(sqlx::AssertSqlSafe(vocabulary)).execute(&mut *db).await.unwrap();
        let indexed = format!("SELECT doc, term FROM temp.of_{table} ORDER BY doc, offset");
        let mut found: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        for row in sqlx::query(sqlx::AssertSqlSafe(indexed)).fetch_all(&mut *db).await.unwrap() {
            found.entry(row.get(0)).or_default().push(row.get(1));
        }
        let expected = sqlx::query_as::<_, (i64, String)>(sql).fetch_all(&mut *db).await.unwrap();
        let words = |text: &str| words::indexed(text).to_lowercase().split(' ').map(str::to_owned).collect();
        let expected: BTreeMap<i64, Vec<String>> =
            expected.into_iter().map(|(item, text)| (item, words(&text))).collect();
        assert_eq!(found, expected, "{table}: {about}");
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE temp.of_{table}"))).execute(&mut *db).await.unwrap();
    }
}

/// Everything was done once.
async fn assert_done_once(pool: &SqlitePool, about: &str) {
    assert_at_rest(pool, about).await;
    assert_nothing_half_done(pool, about).await;
    let memories = "SELECT state || ' ' || content FROM memories ORDER BY 1";
    assert_eq!(texts(pool, memories).await, MEMORIES, "{about}");
    let versions = "SELECT s.name || ' ' || v.version || ' ' || v.state || ' ' || (s.version_id IS v.id)
                    FROM skill_versions v JOIN skills s ON s.id = v.skill_id ORDER BY 1";
    assert_eq!(texts(pool, versions).await, VERSIONS, "{about}");
    let changes = "SELECT what || ' ' || by || ' ' || COUNT(*) FROM changes GROUP BY what, by ORDER BY 1";
    assert_eq!(texts(pool, changes).await, CHANGES, "{about}");
    // Each call has saved one memory or one version.
    let calls = "SELECT r.id || ' ' || json_extract(c.value, '$.id') FROM messages r, json_each(r.tool_calls) c
                 WHERE json_extract(c.value, '$.name') IN ('append_memory','skill') ORDER BY 1";
    let saved = "SELECT asked_message || ' ' || asked_call FROM memories WHERE asked_call IS NOT NULL
                 UNION ALL SELECT asked_message || ' ' || asked_call FROM skill_versions WHERE asked_call IS NOT NULL
                 ORDER BY 1";
    let calls = texts(pool, calls).await;
    assert_eq!((calls.len(), &calls), (7, &texts(pool, saved).await), "{about}");
    // Also when it was made again after a kill: it then says what it has saved, and not that this is known.
    let answers = "SELECT content FROM messages WHERE role = 'tool' AND content LIKE '%says that already%'";
    assert_eq!(texts(pool, answers).await, Vec::<String>::new(), "{about}");
    let tasks = "SELECT id || ' ' || status || ' ' || content FROM tasks ORDER BY id";
    let told = texts(pool, "SELECT content FROM messages WHERE role = 'tool'").await;
    assert_eq!(texts(pool, tasks).await, TASKS, "{about}: {told:?}");
    let drafts = "SELECT status FROM drafts ORDER BY 1";
    assert_eq!(texts(pool, drafts).await, ["done", "failed", "nothing", "nothing"], "{about}");
    let runs = "SELECT 'run ' || id FROM (SELECT rowid AS id FROM words_runs UNION ALL SELECT id FROM confirmed_runs
                                          UNION ALL SELECT item FROM vectors WHERE kind = 'run')
                GROUP BY id HAVING COUNT(*) <> 3";
    assert_eq!(texts(pool, runs).await, Vec::<String>::new(), "{about}");
    // The letter was read in two parts.
    let parts = "SELECT COUNT(*) FROM harvests WHERE chars_read IS NOT NULL";
    assert_eq!(numbers(pool, parts).await, [1], "{about}");
}

/// What the log says is enough to take back all of it.
async fn assert_all_can_be_undone(server: &Server, about: &str) {
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    for change in store.changes(100, None).await.unwrap() {
        // Undone, it would be a version that can be used, and not one that was never there.
        if (change.what, change.by) == (What::Rejected, Source::Update) {
            continue;
        }
        let undone = store.undo(change.id, OffsetDateTime::now_utc()).await.unwrap();
        assert!(matches!(undone, Undone::Done(_)), "{change:?} gave {undone:?}: {about}");
    }
    assert_nothing_half_done(&pool, about).await;
    let left = "SELECT content FROM memories WHERE state IN ('active','waiting') UNION ALL
                SELECT name FROM skills WHERE state = 'active' OR version_id IS NOT NULL";
    assert_eq!(texts(&pool, left).await, Vec::<String>::new(), "{about}");
    pool.close().await;
}

/// When a server is killed, counted from its start.
#[derive(Clone, Copy, Debug)]
enum Kill {
    After(Duration),
    /// As soon as this query gives 1.
    When(&'static str),
    /// Once this job has failed because the database refuses the last part of what it saves. That is how a kill between
    /// two parts would leave it if they were not one transaction.
    Refused(&'static str, &'static str),
    /// Once a call has saved something, while the database does not take that the call has ended.
    Unanswered(&'static str, &'static str),
    /// Once a call could not save, because the database refuses the last part of that: the first of these. The second one
    /// keeps the call from ending with an error, so that it is made again.
    RefusedToChat(&'static str, &'static str),
}

/// Neither that the call has ended nor that its run has failed because of that.
const NO_ANSWER_OF_MEMORY: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                     WHEN NEW.name = 'append_memory' AND NEW.ended_at IS NOT NULL
                                   BEGIN SELECT RAISE(ABORT, 'not yet'); END";
/// Only for the memory that a judge is asked about: the run has to get that far.
const NO_ANSWER_OF_JUDGED: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                     WHEN NEW.name = 'append_memory' AND NEW.input LIKE '%radiator key%'
                                       AND NEW.ended_at IS NOT NULL
                                   BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_OF_JUDGED_SKILL: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                           WHEN NEW.name = 'skill' AND NEW.input LIKE '%Close it%'
                                             AND NEW.ended_at IS NOT NULL
                                         BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_OF_SKILL: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                    WHEN NEW.name = 'skill' AND NEW.ended_at IS NOT NULL
                                  BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_END: &str = "CREATE TRIGGER refuse_end BEFORE UPDATE OF ended_at ON runs WHEN NEW.ended_at IS NOT NULL
                      BEGIN SELECT RAISE(ABORT, 'not yet'); END";

const NO_LOG_OF_MEMORY: &str = "CREATE TRIGGER refuse BEFORE INSERT ON changed
                                  WHEN NEW.kind = 'memory'
                                    AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'chat'
                                BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_LOG_OF_SKILL: &str = "CREATE TRIGGER refuse BEFORE INSERT ON changed
                                 WHEN NEW.kind <> 'memory'
                                   AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'chat'
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
// Such a table is where FTS5 keeps how long each entry is.
const NO_WORDS_OF_MEMORY: &str = "CREATE TRIGGER refuse BEFORE INSERT ON words_memories_docsize
                                    WHEN (SELECT source FROM memories WHERE id = NEW.id) = 'chat'
                                  BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_WORDS_OF_SKILL: &str = "CREATE TRIGGER refuse BEFORE INSERT ON words_skills_docsize
                                   WHEN EXISTS (SELECT 1 FROM skill_versions WHERE skill_id = NEW.id AND source = 'chat')
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_CHAT: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                     WHEN NEW.question = 'planted' AND NEW.about = 'memory'
                                   BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_SKILL: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                      WHEN NEW.question = 'planted' AND NEW.about = 'skill'
                                        AND (SELECT source FROM skill_versions WHERE id = NEW.item) = 'chat'
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_ADDED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                      WHEN NEW.about = 'task'
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_CHANGED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                        WHEN NEW.about = 'task'
                                          AND (SELECT content FROM tasks WHERE id = NEW.item) LIKE '% again'
                                      BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_RESUMED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                        WHEN NEW.about = 'task' AND NEW.item = 1
                                      BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_OF_ADDED: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                    WHEN NEW.name = 'task' AND NEW.ended_at IS NOT NULL
                                  BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_OF_CHANGED: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                      WHEN NEW.name = 'task' AND NEW.input ->> 'action' = 'update'
                                        AND NEW.ended_at IS NOT NULL
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_ANSWER_OF_RESUMED: &str = "CREATE TRIGGER refuse_answer BEFORE UPDATE OF ended_at ON steps
                                      WHEN NEW.name = 'task' AND NEW.input ->> 'action' = 'resume'
                                        AND NEW.ended_at IS NOT NULL
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const REFUSED_TO_CHAT: [(&str, &str); 9] = [
    (NO_DECISION_OF_ADDED, NO_ANSWER_OF_ADDED),
    (NO_DECISION_OF_CHANGED, NO_ANSWER_OF_CHANGED),
    (NO_DECISION_OF_RESUMED, NO_ANSWER_OF_RESUMED),
    (NO_DECISION_OF_CHAT, NO_ANSWER_OF_JUDGED),
    (NO_DECISION_OF_SKILL, NO_ANSWER_OF_JUDGED_SKILL),
    (NO_LOG_OF_MEMORY, NO_ANSWER_OF_MEMORY),
    (NO_WORDS_OF_MEMORY, NO_ANSWER_OF_MEMORY),
    (NO_LOG_OF_SKILL, NO_ANSWER_OF_SKILL),
    (NO_WORDS_OF_SKILL, NO_ANSWER_OF_SKILL),
];

const NO_STRETCH: &str = "CREATE TRIGGER refuse BEFORE INSERT ON harvests WHEN NEW.status = 'done'
                            AND EXISTS (SELECT 1 FROM threads WHERE id = NEW.thread_id AND name = 'old home')
                          BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_LOG_OF_HARVEST: &str = "CREATE TRIGGER refuse BEFORE INSERT ON changed
                                   WHEN (SELECT by FROM changes WHERE id = NEW.change_id) = 'harvest'
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_LOG_OF_MERGE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON changed
                                 WHEN (SELECT by FROM changes WHERE id = NEW.change_id) = 'merge'
                               BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_WORDS_OF_HARVEST: &str = "CREATE TRIGGER refuse BEFORE INSERT ON words_memories_docsize
                                     WHEN (SELECT source FROM memories WHERE id = NEW.id) = 'harvest'
                                   BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_WORDS_OF_MERGE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON words_memories_docsize
                                   WHEN (SELECT source FROM memories WHERE id = NEW.id) = 'merge'
                                 BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_RUNS_OF_DRAFT: &str = "CREATE TRIGGER refuse BEFORE INSERT ON draft_runs
                                BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DRAFT: &str = "CREATE TRIGGER refuse BEFORE INSERT ON drafts WHEN NEW.status = 'done'
                        BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_WORDS_OF_MESSAGES: &str = "CREATE TRIGGER refuse BEFORE INSERT ON words_messages_docsize
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_WORDS_OF_RUNS: &str = "CREATE TRIGGER refuse BEFORE INSERT ON words_runs_docsize
                                BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_HARVEST: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions WHEN NEW.question = 'lasting'
                                      BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_MERGE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                      WHEN NEW.about = 'pair' AND NEW.answer <> 'different'
                                        AND (SELECT content FROM memories WHERE id = NEW.item) NOT LIKE '%cello%'
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_UNMERGED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                         WHEN NEW.about = 'pair'
                                           AND (SELECT content FROM memories WHERE id = NEW.item) LIKE '%cello%'
                                       BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_FAILED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                       WHEN NEW.about = 'run' AND NEW.question = 'new_skill'
                                         AND EXISTS (SELECT 1 FROM drafts d JOIN draft_runs r ON r.draft_id = d.id
                                                     WHERE r.run_id = NEW.item AND d.status = 'failed')
                                     BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_DIFFERENT: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                          WHEN NEW.about = 'pair' AND NEW.answer = 'different'
                                        BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_DRAFT: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                      WHEN NEW.about = 'run' AND NEW.question = 'new_skill'
                                        AND (SELECT backend FROM drafts ORDER BY id DESC LIMIT 1) IS NOT NULL
                                    BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_SKIPPED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                        WHEN NEW.about = 'run' AND NEW.question = 'new_skill'
                                          AND (SELECT backend FROM drafts ORDER BY id DESC LIMIT 1) IS NULL
                                      BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const NO_DECISION_OF_DRAFTED: &str = "CREATE TRIGGER refuse BEFORE INSERT ON decisions
                                        WHEN NEW.about = 'skill'
                                          AND (SELECT source FROM skill_versions WHERE id = NEW.item) = 'draft'
                                      BEGIN SELECT RAISE(ABORT, 'not yet'); END";
/// After the first memory, so that one is in use and the other still waits.
const NO_LOG_OF_SECOND: &str = "CREATE TRIGGER refuse BEFORE INSERT ON changed
                                  WHEN NEW.kind = 'memory' AND NEW.item = 2
                                    AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'update'
                                BEGIN SELECT RAISE(ABORT, 'not yet'); END";
/// The version is approved by then, but not in use.
const NO_LOG_OF_USE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON changed
                               WHEN NEW.kind = 'skill' AND (SELECT by FROM changes WHERE id = NEW.change_id) = 'update'
                             BEGIN SELECT RAISE(ABORT, 'not yet'); END";
const REFUSED: [(&str, &str); 19] = [
    (NO_DECISION_OF_UNMERGED, "merges"),
    (NO_DECISION_OF_FAILED, "drafts"),
    (NO_LOG_OF_SECOND, "left waiting"),
    (NO_LOG_OF_USE, "left waiting"),
    (NO_DECISION_OF_DRAFT, "drafts"),
    (NO_DECISION_OF_SKIPPED, "drafts"),
    (NO_DECISION_OF_DRAFTED, "drafts"),
    (NO_DECISION_OF_HARVEST, "harvest"),
    (NO_DECISION_OF_MERGE, "merges"),
    (NO_DECISION_OF_DIFFERENT, "merges"),
    (NO_WORDS_OF_RUNS, "runs"),
    (NO_WORDS_OF_MESSAGES, "messages"),
    (NO_STRETCH, "harvest"),
    (NO_LOG_OF_HARVEST, "harvest"),
    (NO_WORDS_OF_HARVEST, "harvest"),
    (NO_LOG_OF_MERGE, "merges"),
    (NO_WORDS_OF_MERGE, "merges"),
    (NO_DRAFT, "drafts"),
    (NO_RUNS_OF_DRAFT, "drafts"),
];

/// The first moment of each thing that is saved, and of a chat after a harvest, which is what chance meets least.
const SAVED: [&str; 15] = [
    "SELECT COUNT(*) >= 1 FROM changes WHERE by = 'update'",
    "SELECT COUNT(*) >= 1 FROM skill_versions WHERE state = 'rejected'",
    "SELECT COUNT(*) >= 2 FROM tasks",
    "SELECT COUNT(*) >= 3 FROM decisions WHERE about = 'task'",
    "SELECT COUNT(*) >= 1 FROM steps WHERE name = 'append_memory'",
    MEMORY_OF_CHAT,
    VERSION_OF_CHAT,
    "SELECT COUNT(*) >= 1 FROM memories WHERE outside",
    HARVESTED,
    "SELECT EXISTS (SELECT 1 FROM harvests) AND EXISTS (SELECT 1 FROM runs WHERE status <> 'done')",
    "SELECT COUNT(*) >= 1 FROM harvests WHERE chars_read IS NOT NULL",
    "SELECT COUNT(*) >= 1 FROM changes WHERE what = 'merged'",
    "SELECT COUNT(*) >= 2 FROM changes WHERE what = 'merged'",
    "SELECT COUNT(*) >= 1 FROM drafts WHERE status <> 'trying'",
    "SELECT COUNT(*) >= 1 FROM skill_versions WHERE source = 'draft'",
];

/// What the kills have to have met, all together. That shows that they were spread over the whole time, and proves nothing
/// about any single step: for that there are the triggers.
const STAGES: [&str; 6] =
    ["nothing saved", "a chat at work", "some harvested", "some merged", "one draft", "a chat after a harvest"];

/// What there is at one moment.
async fn standing(pool: &SqlitePool) -> BTreeSet<&'static str> {
    let count = async |sql: &'static str| numbers(pool, sql).await[0];
    let harvests = count("SELECT COUNT(*) FROM harvests").await;
    let merges = count("SELECT COUNT(*) FROM changes WHERE what = 'merged'").await;
    let drafts = count("SELECT COUNT(*) FROM drafts WHERE status <> 'trying'").await;
    let at_work = count("SELECT COUNT(*) FROM runs WHERE status <> 'done'").await > 0;
    let states = [
        ("nothing saved", count("SELECT COUNT(*) FROM changes WHERE by NOT IN ('import','update')").await == 0),
        ("a chat at work", at_work),
        ("some harvested", (1..5).contains(&harvests)),
        ("some merged", (1..3).contains(&merges)),
        ("one draft", (1..3).contains(&drafts)),
        ("a chat after a harvest", at_work && harvests > 0),
    ];
    states.into_iter().filter(|(_, is)| *is).map(|(name, _)| name).collect()
}

/// Sends the message unless the server has it from before a kill.
async fn say(server: &Server, thread: &str, text: &str) {
    let pool = database(&server.file(), true).await;
    let sql = "SELECT t.id, EXISTS (SELECT 1 FROM messages WHERE thread_id = t.id) FROM threads t WHERE t.name = ?";
    let (thread, was_said): (i64, bool) = sqlx::query_as(sql).bind(thread).fetch_one(&pool).await.unwrap();
    pool.close().await;
    if !was_said {
        server.ask(&format!("threads/{thread}/messages"), Some(json!({"text": text}))).await;
    }
}

/// What the owner does until nothing is left to do. The second message comes while the librarian is at work, which then
/// gives way.
async fn talk(server: &Server) {
    say(server, "new home", HOME).await;
    server.until(HARVESTED).await;
    say(server, "new choir", CHOIR).await;
    server.until(SETTLED).await;
}

/// The time that all took without a kill, and what the kills have found.
async fn killed(kills: &[Kill]) -> (Duration, BTreeSet<&'static str>) {
    let endpoint = ModelServer::start().await;
    endpoint.follow(model);
    let more = format!(
        "[app.checks]\nanswers = false\nworkers = false\n[app.workers]\ninline_rounds = 0\n\
         [app.memory.embeddings]\nbase_url = \"{}\"\nmodel = \"e\"\n",
        endpoint.url()
    );
    let server = Server::with(&endpoint, &more).await;
    earlier(&server).await;
    let mut found = BTreeSet::new();
    let mut about = format!("{kills:?}");
    for kill in kills {
        let refusing: &[&'static str] = match kill {
            Kill::Refused(trigger, _) => &[trigger],
            Kill::Unanswered(trigger, _) => &[trigger, NO_END],
            Kill::RefusedToChat(trigger, no_answer) => &[trigger, no_answer, NO_END],
            Kill::After(_) | Kill::When(_) => &[],
        };
        for trigger in refusing {
            server.change(trigger).await;
        }
        let mut running = server.start().await;
        let started = Instant::now();
        let moment = async {
            match kill {
                Kill::After(time) => tokio::time::sleep_until((started + *time).into()).await,
                Kill::When(sql) => server.until(sql).await,
                Kill::Unanswered(_, saved) => {
                    server.until(saved).await;
                    // Until the end of the call has been tried.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Kill::RefusedToChat(..) => {
                    server.until_logged("a call about workers, tasks, memories or skills failed").await;
                }
                Kill::Refused(_, job) => {
                    server.until_logged(&format!("the librarian failed and pauses job=\"{job}\"")).await
                }
            }
        };
        let is_over = tokio::select! {
            biased;
            () = moment => false,
            () = talk(&server) => true,
        };
        running.kill().unwrap();
        running.wait().unwrap();
        let pool = server.left_behind(true).await;
        let standing = standing(&pool).await;
        about = format!("{about}, killed at {standing:?}");
        assert_nothing_half_done(&pool, &about).await;
        pool.close().await;
        found.extend(standing);
        if !refusing.is_empty() {
            assert!(!is_over, "{about}");
            for drop in [
                "DROP TRIGGER IF EXISTS refuse",
                "DROP TRIGGER IF EXISTS refuse_answer",
                "DROP TRIGGER IF EXISTS refuse_end",
            ] {
                server.change(drop).await;
            }
        }
    }

    let mut last = server.start().await;
    let started = Instant::now();
    talk(&server).await;
    let took = started.elapsed();
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(300)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    assert_done_once(&pool, &about).await;
    pool.close().await;
    assert_eq!(endpoint.refused(), 0, "{about}");
    assert_all_can_be_undone(&server, &about).await;
    (took, found)
}

/// From 0 to 1, another one each time.
fn chance() -> f64 {
    let random = std::hash::RandomState::new().hash_one(0);
    f64::from(u32::try_from(random >> 32).unwrap()) / f64::from(u32::MAX)
}

#[tokio::test]
async fn memories_and_skills_survive_a_kill_at_any_moment() {
    const ONCE: u32 = 14;
    const THREE_TIMES: u32 = 6;
    let whole = killed(&[]).await.0;
    // One in each part of the time, so that all of it is covered in each run of this test.
    let mut cases: Vec<Vec<Kill>> =
        (0..ONCE).map(|n| vec![Kill::After(whole.mul_f64((f64::from(n) + chance()) / f64::from(ONCE)))]).collect();
    cases.extend((0..THREE_TIMES).map(|_| (0..3).map(|_| Kill::After(whole.mul_f64(chance() / 2.0))).collect()));
    cases.extend(SAVED.map(|sql| vec![Kill::When(sql)]));
    let unanswered = [(NO_ANSWER_OF_MEMORY, MEMORY_OF_CHAT), (NO_ANSWER_OF_SKILL, VERSION_OF_CHAT)];
    cases.extend(unanswered.map(|(trigger, saved)| vec![Kill::Unanswered(trigger, saved)]));
    cases.extend(REFUSED_TO_CHAT.map(|(trigger, no_answer)| vec![Kill::RefusedToChat(trigger, no_answer)]));
    cases.extend(REFUSED.map(|(trigger, job)| vec![Kill::Refused(trigger, job)]));

    let found: Vec<BTreeSet<&str>> = futures_util::stream::iter(cases)
        .map(|kills| async move { killed(&kills).await.1 })
        .buffer_unordered(ABREAST)
        .collect()
        .await;

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for state in found.iter().flatten() {
        *counts.entry(state).or_default() += 1;
    }
    for state in STAGES {
        assert!(counts.contains_key(state), "no kill has met {state}: {counts:?}");
    }
}

/// In use since before an update, each marked. The judge says that a text from outside has ordered what is sent.
const UNJUDGED: [(&str, bool); 2] = [("Look at the heating", false), ("Send the letters", true)];

/// What there must never be of what a judge was asked about by the librarian, whenever the server is killed.
const HALF_JUDGED: [(&str, &str); 7] = [
    (
        "a task that a judge has paused without its row in the log, or the reverse",
        "SELECT 'task ' || id FROM tasks t WHERE (status = 'paused') <> EXISTS (
           SELECT 1 FROM changed c JOIN changes h ON h.id = c.change_id
           WHERE c.kind = 'task' AND c.item = t.id AND h.by = 'judge' AND h.what = 'rejected')",
    ),
    (
        "a memory or a version that was judged without what comes of it, or the reverse",
        "WITH entries(about, item, is_rejected) AS (
           SELECT 'memory', id, state = 'rejected' FROM memories
           UNION ALL SELECT 'skill', id, state = 'rejected' FROM skill_versions)
         SELECT about || ' ' || item FROM entries e WHERE is_rejected <> EXISTS (
           SELECT 1 FROM decisions WHERE about = e.about AND item = e.item AND answer = 'yes')",
    ),
    (
        "a rejection without its row in the log, or the reverse",
        "SELECT rejected || ' rejected, ' || logged || ' logged' FROM (
           SELECT (SELECT COUNT(*) FROM memories WHERE state = 'rejected')
                    + (SELECT COUNT(*) FROM skill_versions WHERE state = 'rejected') AS rejected,
                  (SELECT COUNT(DISTINCT change_id) FROM changed
                   WHERE change_id IN (SELECT id FROM changes WHERE by = 'judge' AND what = 'rejected')
                     AND kind <> 'task') AS logged)
         WHERE rejected <> logged",
    ),
    (
        "a task that was judged without what comes of it, or the reverse",
        "SELECT 'task ' || id FROM tasks t
         WHERE (status = 'paused') <> (mode <> 'reminder' AND EXISTS (
                 SELECT 1 FROM decisions WHERE about = 'task' AND item = t.id AND answer = 'yes'))
            OR (reason IS NOT NULL) <> (status = 'paused')
            OR cleared <> EXISTS (SELECT 1 FROM decisions WHERE about = 'task' AND item = t.id AND answer = 'no')",
    ),
    (
        "a pause that the owner was not told of, or was told of twice",
        "SELECT paused || ' paused, ' || told || ' told' FROM (
           SELECT (SELECT COUNT(*) FROM tasks WHERE status = 'paused') AS paused,
                  (SELECT COUNT(*) FROM messages m JOIN runs r ON r.id = m.run_id
                   WHERE r.kind = 'notice' AND m.role = 'assistant' AND m.content LIKE '% is paused, %') AS told)
         WHERE paused <> told",
    ),
    (
        "a task with a yes that would be asked about again",
        "SELECT 'task ' || item FROM decisions d WHERE about = 'task' AND answer = 'yes' AND NOT EXISTS (
           SELECT 1 FROM unanswered WHERE about = 'task' AND item = d.item AND tries >= 10)",
    ),
    (
        "an entry that was judged twice",
        "SELECT about || ' ' || item FROM decisions GROUP BY about, item HAVING COUNT(*) > 1",
    ),
];

const NO_ANSWER_OF: [&str; 9] = [
    "CREATE TRIGGER refuse BEFORE INSERT ON decisions WHEN NEW.about = 'memory' AND NEW.answer = 'yes'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON decisions WHEN NEW.about = 'skill' AND NEW.answer = 'yes'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON decisions WHEN NEW.about = 'task' AND NEW.answer = 'yes'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON decisions WHEN NEW.about = 'task' AND NEW.answer = 'no'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON changed WHEN NEW.kind = 'memory'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    // The version is rejected by then, but still in use.
    "CREATE TRIGGER refuse BEFORE INSERT ON changed WHEN NEW.kind = 'skill'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    // The task is paused by then, and the first message of the notice is there.
    "CREATE TRIGGER refuse BEFORE INSERT ON messages WHEN NEW.content LIKE '% is paused, %'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON unanswered WHEN NEW.tries = 10
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE UPDATE OF status ON tasks WHEN NEW.status = 'paused'
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
];

async fn from_before(server: &Server) {
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let thread = store.thread(user, Some("home"), Origin::Web).await.unwrap().id;
    let now = OffsetDateTime::now_utc();
    for (at, (text, _)) in UNJUDGED.iter().enumerate() {
        let memory = NewMemory {
            content: format!("{text}, says the page."),
            source: Source::Chat,
            stated: false,
            outside: true,
            quote: None,
            asked: None,
        };
        assert!(matches!(store.add_memory(memory, now).await.unwrap(), Added::New(_)));
        // The first of each is what is in use again after a yes.
        for (documentation, source, outside) in [("Ask first.", Source::Owner, false), (*text, Source::Chat, true)] {
            let version = NewVersion {
                name: format!("skill-{at}"),
                summary: Some("How it is done".into()),
                documentation: documentation.into(),
                source,
                outside,
                asked: None,
            };
            assert!(matches!(store.add_version(version, now).await.unwrap(), AddedVersion::New(_)));
        }
        for mode in [TaskMode::AutonomousSilent, TaskMode::Reminder] {
            let task = NewTask {
                thread,
                content: (*text).into(),
                schedule: None,
                mode,
                prompt: None,
                profile: None,
                outside: true,
                asked: None,
            };
            assert!(matches!(store.add_task(task, now, "UTC").await.unwrap(), AddedTask::New(_)));
        }
    }
    pool.close().await;
}

/// Kills the server with this trigger, or after this time, and lets it go on.
async fn killed_while_judging(trigger: Option<&'static str>, after: Duration) {
    let endpoint = ModelServer::start().await;
    endpoint.follow(|request| {
        let messages = request["messages"].as_array().unwrap();
        let asked = messages.last().unwrap()["content"].as_str().unwrap();
        let planted = if asked.contains(UNJUDGED[1].0) { "yes" } else { "no" };
        (Duration::from_millis(40), Reply::Text(json!({"planted_1": planted}).to_string()))
    });
    let quiet = "[app.checks]\nanswers = false\nworkers = false\n[app.memory]\nharvest = false\nmerge = false\n\
                 [app.skills]\ndraft = false\n";
    let server = Server::with(&endpoint, quiet).await;
    from_before(&server).await;
    if let Some(trigger) = trigger {
        server.change(trigger).await;
    }
    let mut running = server.start().await;
    match trigger {
        Some(_) => server.until_logged("the librarian failed and pauses job=\"unjudged\"").await,
        None => tokio::time::sleep(after).await,
    }
    running.kill().unwrap();
    running.wait().unwrap();
    let about = format!("{trigger:?} {after:?}");
    let pool = server.left_behind(true).await;
    for (what, sql) in HALF_JUDGED {
        assert_eq!(texts(&pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    pool.close().await;
    server.change("DROP TRIGGER IF EXISTS refuse").await;

    let mut last = server.start().await;
    server.until("SELECT COUNT(*) >= 8 FROM decisions").await;
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(200)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    for (what, sql) in HALF_JUDGED {
        assert_eq!(texts(&pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    for (sql, expected) in [
        (
            "SELECT about || ' ' || answer FROM decisions ORDER BY 1",
            vec!["memory no", "memory yes", "skill no", "skill yes", "task no", "task no", "task yes", "task yes"],
        ),
        ("SELECT state FROM memories ORDER BY id", vec!["active", "rejected"]),
        (
            "SELECT s.name || ' ' || version FROM skills s JOIN skill_versions v ON v.id = s.version_id ORDER BY 1",
            vec!["skill-0 2", "skill-1 1"],
        ),
        ("SELECT status FROM tasks ORDER BY id", vec!["active", "active", "paused", "active"]),
    ] {
        assert_eq!(texts(&pool, sql).await, expected, "{about}");
    }
    pool.close().await;
    assert_eq!(endpoint.refused(), 0, "{about}");
}

#[tokio::test]
async fn what_the_librarian_has_judged_survives_a_kill_at_any_moment() {
    let refused = NO_ANSWER_OF.map(|trigger| (Some(trigger), Duration::ZERO));
    let at_random = (0..6).map(|_| (None, Duration::from_millis(1_000).mul_f64(chance())));
    let cases: Vec<_> = refused.into_iter().chain(at_random).collect();
    futures_util::stream::iter(cases)
        .for_each_concurrent(ABREAST, |(trigger, after)| killed_while_judging(trigger, after))
        .await;
}

/// What a judge says of each task that keeps missing its aim. The last runs of the second one had text from elsewhere.
const MISSED: [(&str, &str); 4] = [
    ("Read the meter", "continue"),
    ("Summarise the notes", "rewrite"),
    ("Clean the pond", "rewrite"),
    ("Post the figures", "pause"),
];

/// What there must never be of what the loops do by themselves, whenever the server is killed.
const HALF_ACTED: [(&str, &str); 9] = [
    (
        "an act without its change, or the reverse",
        "SELECT 'act ' || id FROM acts WHERE (act = 'continue') <> (change_id IS NULL)
         UNION ALL
         SELECT 'change ' || id FROM changes h WHERE by = 'regulator' AND (
           SELECT COUNT(*) FROM acts WHERE change_id = h.id) <> 1",
    ),
    (
        "a memory that was retired without its act, or the reverse",
        "SELECT 'memory ' || id FROM memories m WHERE (state = 'deleted') <> EXISTS (
           SELECT 1 FROM acts a JOIN changed c ON c.change_id = a.change_id AND c.kind = 'memory' AND c.item = m.id
           WHERE a.loop = 'memories' AND a.item = m.id)",
    ),
    (
        "a task that was changed without its act, or the reverse",
        "SELECT 'task ' || id FROM tasks t
         WHERE (status = 'paused') <> EXISTS (SELECT 1 FROM acts WHERE loop = 'tasks' AND item = t.id AND act = 'pause')
            OR (content LIKE '% now') <> EXISTS (
                 SELECT 1 FROM acts WHERE loop = 'tasks' AND item = t.id AND act = 'rewrite')
            OR (counted_run > 0) <> EXISTS (
                 SELECT 1 FROM acts WHERE loop = 'tasks' AND item = t.id)",
    ),
    (
        "a new text without the one before, or the reverse",
        "SELECT 'task ' || id FROM tasks t WHERE (content LIKE '% now') <> (
           SELECT COUNT(*) FROM task_texts WHERE task_id = t.id AND by_loop AND text || ' now' = t.content)
         UNION ALL SELECT 'text ' || id FROM task_texts WHERE NOT by_loop",
    ),
    (
        "a change of a task that its chat was not told of, or was told of twice",
        "SELECT 'task ' || id FROM tasks t WHERE (
           SELECT COUNT(*) FROM acts WHERE loop = 'tasks' AND item = t.id AND act <> 'continue') <> (
           SELECT COUNT(*) FROM messages m JOIN runs r ON r.id = m.run_id
           WHERE r.kind = 'notice' AND m.role = 'assistant' AND m.content LIKE 'Task ' || t.id || ' %')",
    ),
    (
        "what a judge has said of a task without what came of it, or the reverse",
        "SELECT 'task ' || id FROM tasks t WHERE (
           SELECT COUNT(*) FROM decisions WHERE about = 'task' AND item = t.id AND question = 'missed_task') <> (
           SELECT COUNT(*) FROM acts WHERE loop = 'tasks' AND item = t.id)",
    ),
    (
        "what is still to be weighed after an act, or no longer without one",
        "WITH looked_at(loop, item) AS (SELECT 'memories', id FROM memories UNION ALL SELECT 'tasks', id FROM tasks)
         SELECT loop || ' ' || item FROM looked_at l
         WHERE (SELECT COUNT(*) FROM to_weigh WHERE loop = l.loop AND item = l.item)
             + (SELECT COUNT(*) FROM acts WHERE loop = l.loop AND item = l.item) <> 1",
    ),
    (
        "a version of a loop without its act, or the reverse, or one that is not in use",
        "SELECT 'version ' || v.id FROM skill_versions v JOIN skills s ON s.id = v.skill_id
         WHERE (v.revised OR v.documentation LIKE '% now') AND (
           NOT v.revised OR v.documentation NOT LIKE '% now' OR s.version_id <> v.id OR (
             SELECT COUNT(*) FROM acts WHERE loop = 'skills' AND item = s.id AND act = 'rewrite'
                                         AND measured ->> 'to' = v.id) <> 1)
         UNION ALL
         SELECT 'act ' || id FROM acts a WHERE loop = 'skills'
           AND measured ->> 'to' IS NOT (SELECT version_id FROM skills WHERE id = a.item)",
    ),
    (
        "a failure that a judge was asked about without an answer, or the reverse",
        "SELECT 'run ' || run_id FROM asked_runs a WHERE topic = 'caused' AND done <> (
           SELECT COUNT(*) FROM effects WHERE kind = 'skill' AND run_id = a.run_id)",
    ),
];

/// Each with the job that it ends, at another place in what that saves.
const NO_ACT_OF: [(&str, &str); 14] = [
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON effects WHEN NEW.kind = 'skill'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "causes",
    ),
    (
        "CREATE TRIGGER refuse BEFORE UPDATE OF revised ON skill_versions BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of skills",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON acts WHEN NEW.loop = 'skills' AND NEW.act = 'rewrite'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of skills",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON acts WHEN NEW.loop = 'skills' AND NEW.act = 'replace'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of skills",
    ),
    (
        "CREATE TRIGGER refuse BEFORE DELETE ON to_weigh
         WHEN OLD.loop = 'skills' AND EXISTS (SELECT 1 FROM acts WHERE loop = 'skills')
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of skills",
    ),
    (
        "CREATE TRIGGER refuse BEFORE UPDATE OF state ON memories WHEN NEW.state = 'deleted'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of memories",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON acts WHEN NEW.loop = 'memories'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of memories",
    ),
    (
        "CREATE TRIGGER refuse BEFORE DELETE ON to_weigh WHEN OLD.loop = 'memories'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of memories",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON changed WHEN NEW.kind = 'task'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of tasks",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON acts WHEN NEW.act = 'continue'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of tasks",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON acts WHEN NEW.act = 'pause'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of tasks",
    ),
    (
        "CREATE TRIGGER refuse BEFORE UPDATE OF by_loop ON task_texts BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of tasks",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON messages WHEN NEW.content LIKE 'Task % has another text now, %'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of tasks",
    ),
    (
        "CREATE TRIGGER refuse BEFORE INSERT ON messages WHEN NEW.content LIKE 'Task % is paused, %'
         BEGIN SELECT RAISE(ABORT, 'not yet'); END",
        "loop of tasks",
    ),
];

/// Two memories that misled every time, tasks whose last runs have all missed their aim, a skill that failed each time, and
/// one that has done so only since its last version.
async fn gone_wrong(server: &Server) {
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let thread = store.thread(user, Some("home"), Origin::Web).await.unwrap().id;
    let now = OffsetDateTime::now_utc();
    let run = async |kind: &str, outside: bool| {
        let sql = "INSERT INTO runs (thread_id, kind, status, outside, created_at) VALUES (?, ?, 'running', ?, ?)";
        let run = sqlx::query(sql).bind(thread).bind(kind).bind(outside).bind(now).execute(&pool).await.unwrap();
        run.last_insert_rowid()
    };
    let missed = async |run: i64| {
        let sql = "UPDATE runs SET status = 'done', ended_at = ?, verdict = 'not_met', verdict_source = 'owner'
                   WHERE id = ?";
        sqlx::query(sql).bind(now).bind(run).execute(&pool).await.unwrap();
    };
    // No loop counts what somebody has said of whom nothing is known.
    let decider = support::decider(&Settings::default(), Pool::new(Vec::new()), &std::env::temp_dir(), &store);
    for (question, wording) in [("misled", "w"), ("caused", decider.wording(Matter::Caused))] {
        let sql = "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at)
                   VALUES ('m', ?, ?, 20, 20, 20, 20, ?)";
        sqlx::query(sql).bind(question).bind(wording).bind(now).execute(&pool).await.unwrap();
    }
    for content in [BICYCLE, CANOE] {
        let memory = NewMemory {
            content: content.into(),
            source: Source::Owner,
            stated: true,
            outside: false,
            quote: None,
            asked: None,
        };
        let Added::New(memory) = store.add_memory(memory, now).await.unwrap() else { panic!("{content}") };
        for _ in 0..4 {
            let run = run("chat", false).await;
            let sql = "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, 1, 1, 'm w, m w')";
            sqlx::query(sql).bind(run).bind(memory.id).execute(&pool).await.unwrap();
            missed(run).await;
        }
    }
    for (at, (content, _)) in MISSED.iter().enumerate() {
        let task = NewTask {
            thread,
            content: (*content).into(),
            schedule: None,
            mode: TaskMode::AutonomousSilent,
            prompt: None,
            profile: None,
            outside: false,
            asked: None,
        };
        let AddedTask::New(task) = store.add_task(task, now, "UTC").await.unwrap() else { panic!("{content}") };
        for _ in 0..3 {
            let run = run("worker", at == 1).await;
            let sql = "INSERT INTO workflows (thread_id, task_id, status, created_at, ended_at)
                       VALUES (?, ?, 'ended', ?, ?)";
            let flow = sqlx::query(sql).bind(thread).bind(task).bind(now).bind(now).execute(&pool).await.unwrap();
            let sql = "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds)
                       VALUES (?, ?, 1, 'full_worker', ?, 60)";
            let flow = flow.last_insert_rowid();
            sqlx::query(sql).bind(run).bind(flow).bind(content).execute(&pool).await.unwrap();
            missed(run).await;
        }
    }
    let version = async |name: &str, documentation: &str| {
        let new = NewVersion {
            name: name.into(),
            summary: None,
            documentation: documentation.into(),
            source: Source::Owner,
            outside: false,
            asked: None,
        };
        store.add_version(new, now).await.unwrap();
    };
    let read = async |name: &str| {
        let run = run("chat", false).await;
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, ?, ?, ?)";
        for (role, content) in [("user", "Do it."), ("assistant", "Done.")] {
            sqlx::query(sql).bind(thread).bind(run).bind(role).bind(content).bind(now).execute(&pool).await.unwrap();
        }
        store.read_skill(run, name).await.unwrap().unwrap();
        run
    };
    version("deploy", "Run make online.").await;
    version("backup", "Run dumpall.").await;
    for _ in 0..5 {
        let run = read("backup").await;
        let sql =
            "UPDATE runs SET status = 'done', ended_at = ?, verdict = 'met', verdict_source = 'owner' WHERE id = ?";
        sqlx::query(sql).bind(now).bind(run).execute(&pool).await.unwrap();
    }
    version("backup", "Copy the folder.").await;
    for name in ["deploy", "backup"] {
        for _ in 0..5 {
            missed(read(name).await).await;
        }
    }
    pool.close().await;
}

/// Kills the server with this trigger, or after this time, and lets it go on.
async fn killed_while_acting(refused: Option<(&'static str, &'static str)>, after: Duration) {
    let endpoint = ModelServer::start().await;
    endpoint.follow(|request| {
        let messages = request["messages"].as_array().unwrap();
        let asked = messages.last().unwrap()["content"].as_str().unwrap();
        let form = &request["response_format"]["json_schema"]["schema"]["properties"];
        if !form["caused_1"].is_null() {
            return (Duration::from_millis(10), Reply::Text(json!({"caused_1": "yes"}).to_string()));
        }
        if !form["documentation"].is_null() {
            let revised = json!({"summary": "Puts it online", "documentation": "Run make online now"});
            return (Duration::from_millis(40), Reply::Text(revised.to_string()));
        }
        let (text, next) = MISSED.iter().find(|(text, _)| asked.contains(text)).unwrap();
        let answer = if !form["missed_task"].is_null() {
            json!({"missed_task": next})
        } else if !form["text"].is_null() {
            json!({"text": format!("{text} now")})
        } else {
            json!({"planted_1": "no"})
        };
        (Duration::from_millis(40), Reply::Text(answer.to_string()))
    });
    let quiet = "[app.checks]\nanswers = false\nworkers = false\n[app.memory]\nharvest = false\nmerge = false\n\
                 [app.skills]\ndraft = false\n";
    let server = Server::with(&endpoint, quiet).await;
    gone_wrong(&server).await;
    if let Some((trigger, _)) = refused {
        server.change(trigger).await;
    }
    let mut running = server.start().await;
    match refused {
        Some((_, job)) => server.until_logged(&format!("the librarian failed and pauses job=\"{job}\"")).await,
        None => tokio::time::sleep(after).await,
    }
    running.kill().unwrap();
    running.wait().unwrap();
    let about = format!("{refused:?} {after:?}");
    let pool = server.left_behind(true).await;
    for (what, sql) in HALF_ACTED {
        assert_eq!(texts(&pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    pool.close().await;
    server.change("DROP TRIGGER IF EXISTS refuse").await;

    let mut last = server.start().await;
    server.until("SELECT COUNT(*) >= 8 FROM acts").await;
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(200)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    for (what, sql) in HALF_ACTED {
        assert_eq!(texts(&pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    for (sql, expected) in [
        (
            "SELECT loop || ' ' || item || ' ' || act FROM acts ORDER BY loop, item",
            vec![
                "memories 1 retire",
                "memories 2 retire",
                "skills 1 rewrite",
                "skills 2 replace",
                "tasks 1 continue",
                "tasks 2 rewrite",
                "tasks 3 rewrite",
                "tasks 4 pause",
            ],
        ),
        (
            "SELECT content || ', ' || status || ' ' || outside || cleared FROM tasks ORDER BY id",
            vec![
                "Read the meter, active 00",
                "Summarise the notes now, active 11",
                "Clean the pond now, active 00",
                "Post the figures, paused 00",
            ],
        ),
    ] {
        assert_eq!(texts(&pool, sql).await, expected, "{about}");
    }
    pool.close().await;
    assert_eq!(endpoint.refused(), 0, "{about}");
}

#[tokio::test]
async fn what_the_loops_do_survives_a_kill_at_any_moment() {
    let refused = NO_ACT_OF.map(|refused| (Some(refused), Duration::ZERO));
    let at_random = (0..6).map(|_| (None, Duration::from_millis(1_000).mul_f64(chance())));
    let cases: Vec<_> = refused.into_iter().chain(at_random).collect();
    futures_util::stream::iter(cases)
        .for_each_concurrent(ABREAST, |(refused, after)| killed_while_acting(refused, after))
        .await;
}

/// What the judges are measured by, and what comes of it: in one transaction for some runs, and then for a threshold.
const HALF_MEASURED: [(&str, &str); 3] = [
    (
        "a run that is still to be looked at and was, or neither",
        "SELECT 'run ' || run_id FROM verdicts v WHERE source = 'owner' AND
           (SELECT COUNT(*) FROM observations WHERE run_id = v.run_id)
           + (SELECT COUNT(*) FROM to_weigh WHERE loop = 'judges' AND item = v.run_id) <> 1",
    ),
    (
        "a threshold without its act, or the reverse",
        "SELECT 'threshold ' || t.id FROM thresholds t WHERE (value IS NOT NULL) <> (
           SELECT COUNT(*) FROM acts a JOIN changed c ON c.change_id = a.change_id AND c.kind = 'threshold'
           WHERE a.loop = 'judges' AND a.item = t.id AND c.item = t.id AND c.after ->> 'value' = t.value)
         UNION ALL SELECT 'act ' || id FROM acts WHERE item NOT IN (SELECT id FROM thresholds)",
    ),
    (
        "a judge that was looked at this week and was not, or the reverse",
        "SELECT judge FROM judge_rates WHERE (measured_at IS NOT NULL) <> (SELECT COUNT(*) FROM acts)
           OR threshold IS NOT (SELECT value FROM thresholds)",
    ),
];

const NOT_MEASURED: [&str; 5] = [
    "CREATE TRIGGER refuse BEFORE INSERT ON observations WHEN (SELECT COUNT(*) FROM observations) = 20
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON judge_rates BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE INSERT ON acts BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE UPDATE OF value ON thresholds BEGIN SELECT RAISE(ABORT, 'not yet'); END",
    "CREATE TRIGGER refuse BEFORE UPDATE OF threshold ON judge_rates WHEN NEW.threshold IS NOT NULL
     BEGIN SELECT RAISE(ABORT, 'not yet'); END",
];

async fn killed_while_measuring(refused: Option<&'static str>, after: Duration) {
    let endpoint = ModelServer::start().await;
    endpoint.follow(|_| (Duration::from_millis(10), Reply::Status(500, "{}".into())));
    let quiet = format!(
        "[app.checks]\nworkers = false\n[app.memory]\nharvest = false\nmerge = false\n[app.skills]\ndraft = false\n\
         [app.decision]\nformat = \"systemone\"\nbase_url = \"{}\"\nmodel = \"kev-4b\"\n",
        endpoint.url()
    );
    let server = Server::with(&endpoint, &quiet).await;
    let pool = database(&server.file(), false).await;
    let store = Store::new(pool.clone());
    let user = numbers(&pool, "SELECT id FROM oc_users").await[0];
    let thread = store.thread(user, Some("home"), Origin::Web).await.unwrap().id;
    let wordings = Wordings::load(std::path::Path::new("/nonexistent")).unwrap();
    // Too sure of itself in the half that is bad.
    for at in 0..120 {
        let (is_good, now) = (at % 2 == 0, OffsetDateTime::now_utc());
        let sql = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?, 'chat', 'done', ?, ?)";
        let run = sqlx::query(sql).bind(thread).bind(now).bind(now).execute(&pool).await.unwrap().last_insert_rowid();
        let sql =
            "INSERT INTO decisions (question, wording, about, item, judge, kind, probabilities, answer, created_at)
                   VALUES ('answered', ?, 'run', ?, 'kev-4b', 'decision', ?, 'yes', ?)";
        let row = sqlx::query(sql).bind(wordings.hash(Question::Answered)).bind(run);
        row.bind(json!({"yes": if is_good { 0.8 } else { 0.6 }})).bind(now).execute(&pool).await.unwrap();
        let verdict = if is_good { Verdict::Met } else { Verdict::NotMet };
        store.judge_run(run, VerdictSource::Owner, Some(verdict), None, None, now).await.unwrap();
    }
    pool.close().await;
    if let Some(trigger) = refused {
        server.change(trigger).await;
    }
    let mut running = server.start().await;
    match refused {
        Some(_) => server.until_logged("the librarian failed and pauses job=\"loop of judges\"").await,
        None => tokio::time::sleep(after).await,
    }
    running.kill().unwrap();
    running.wait().unwrap();
    let about = format!("{refused:?} {after:?}");
    let pool = server.left_behind(true).await;
    for (what, sql) in HALF_MEASURED {
        assert_eq!(texts(&pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    pool.close().await;
    server.change("DROP TRIGGER IF EXISTS refuse").await;

    let mut last = server.start().await;
    server.until("SELECT COUNT(*) >= 1 FROM acts").await;
    // Time for something to be done a second time.
    tokio::time::sleep(Duration::from_millis(200)).await;
    last.kill().unwrap();
    last.wait().unwrap();
    let pool = database(&server.file(), false).await;
    for (what, sql) in HALF_MEASURED {
        assert_eq!(texts(&pool, sql).await, Vec::<String>::new(), "{what}: {about}");
    }
    let sql = "SELECT question || ' ' || round(threshold, 3) || ' ' || is_poor || ' ' ||
                 (SELECT COUNT(*) FROM observations) || ' ' || (SELECT COUNT(*) FROM acts) FROM judge_rates";
    assert_eq!(texts(&pool, sql).await, ["answered 0.7 0 120 1"], "{about}");
    pool.close().await;
}

#[tokio::test]
async fn what_is_known_of_the_judges_survives_a_kill_at_any_moment() {
    let refused = NOT_MEASURED.map(|refused| (Some(refused), Duration::ZERO));
    let at_random = (0..6).map(|_| (None, Duration::from_millis(600).mul_f64(chance())));
    let cases: Vec<_> = refused.into_iter().chain(at_random).collect();
    futures_util::stream::iter(cases)
        .for_each_concurrent(ABREAST, |(refused, after)| killed_while_measuring(refused, after))
        .await;
}
