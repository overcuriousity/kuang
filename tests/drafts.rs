//! The job that writes a skill from several confirmed runs that were for the same kind of work, and the index of runs.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::Arc;

use kuang::Error;
use kuang::background::schedule::Schedule;
use kuang::config::Embeddings;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::draft::{DraftParts, Drafts};
use kuang::memory::embed::Embedder;
use kuang::memory::librarian::{Did, Doubts, Job, Vectors};
use kuang::store::changes::Undone;
use kuang::store::drafts::{Confirmed, Drafted, Group};
use kuang::store::index::Indexed;
use kuang::store::memories::Source;
use kuang::store::skills::{AddedVersion, NewVersion, Skill, SkillState, SkillVersion, VersionState, Versioned};
use kuang::store::{Added, NewTask, Origin, TaskMode, Usage, Verdict};
use kuang::tools::redact::Redactor;
use serde_json::{Value, json};
use support::engine::{engine_with, until};
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use support::{TestStore, add_user, settings, store, worker_run};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use tokio_util::sync::CancellationToken;
use url::Url;

const NOW: OffsetDateTime = datetime!(2026-12-10 12:00 UTC);
const EARLIER: OffsetDateTime = datetime!(2026-12-09 12:00 UTC);
/// Longer than any pause between tries.
const PAUSE: Duration = Duration::minutes(10);
const MODEL: &str = "embeddinggemma-300m";
const PROMPT: &str = include_str!("../prompts/draft.txt");

const NAME: &str = "save-database";
const STEPS: &str = "1. Run `pg_dump <database>`.\n2. Look at the size of the file.";
/// Alike by their words.
const SAVES: [&str; 6] = [
    "Save the database of the shop to the archive",
    "Save the database of the library to the archive",
    "Please save the database of the museum to the archive",
    "Save the archive database of the school",
    "Save the databases of the zoo to the archive",
    "Save the database of the club to our archive",
];

struct Bench {
    t: TestStore,
    server: ModelServer,
    has_embeddings: bool,
    doubts: Doubts,
    context_size: u32,
}

async fn bench() -> Bench {
    let (t, server) = (store().await, ModelServer::start().await);
    Bench { t, server, has_embeddings: false, doubts: Doubts::default(), context_size: 32_768 }
}

fn embeddings(base_url: Url) -> Embeddings {
    Embeddings {
        base_url,
        api_key: None,
        model: MODEL.into(),
        dimensions: None,
        batch: 32,
        max_chars: 2000,
        min_similarity: 0.3,
        merge_similarity: 0.8,
        query_prefix: String::new(),
        document_prefix: String::new(),
    }
}

fn skill(name: &str, documentation: &str) -> Reply {
    Reply::Text(written(name, documentation))
}

fn written(name: &str, documentation: &str) -> String {
    json!({"skill": true, "name": name, "summary": "Saves a database", "documentation": documentation}).to_string()
}

fn nothing() -> Reply {
    Reply::Text(r#"{"skill": false}"#.into())
}

/// As the model saves it in a chat.
fn version(name: &str, documentation: &str) -> NewVersion {
    NewVersion {
        name: name.to_owned(),
        summary: Some("Saves a database".to_owned()),
        documentation: documentation.to_owned(),
        source: Source::Chat,
        outside: false,
        asked: None,
    }
}

impl Bench {
    /// As after a start of the server.
    fn job(&self) -> Drafts {
        self.job_at(self.server.url())
    }

    fn job_at(&self, url: Url) -> Drafts {
        let redactor = Redactor::new([KEY.to_owned()]);
        let mut backend = settings().backends.remove(0);
        (backend.base_url, backend.context_size) = (Some(url), self.context_size);
        let embeddings = embeddings("http://127.0.0.1:1/v1".parse().unwrap());
        let embedder = Arc::new(Embedder::new(&embeddings, redactor.clone()).unwrap());
        Drafts::new(DraftParts {
            store: self.t.store.clone(),
            owner: "alice".into(),
            embedder: self.has_embeddings.then_some(embedder),
            doubts: self.doubts.clone(),
            backends: Pool::new(vec![Arc::new(NamedBackend::new(&backend).unwrap())]),
            prompt: PROMPT.to_owned(),
            redactor,
        })
    }

    async fn sql(&self, sql: &'static str, run: i64) {
        sqlx::query(sql).bind(run).execute(&self.t.pool).await.unwrap();
    }

    /// A worker of this user that has ended well and was confirmed, without any calls.
    async fn worker_of(&self, user: i64, objective: &str) -> i64 {
        let chat = self.t.store.thread(self.t.user, Some("chat"), Origin::Web).await.unwrap().id;
        let run = worker_run(&self.t.pool, user, objective, "done").await;
        let workflow = sqlx::query("INSERT INTO workflows (thread_id, created_at) VALUES (?, ?)")
            .bind(chat)
            .bind(EARLIER)
            .execute(&self.t.pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query(
            "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds)
             VALUES (?, ?, 1, 'full_worker', ?, 60)",
        )
        .bind(run)
        .bind(workflow)
        .bind(objective)
        .execute(&self.t.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE runs SET verdict = 'met', ended_at = ? WHERE id = ?")
            .bind(EARLIER)
            .bind(run)
            .execute(&self.t.pool)
            .await
            .unwrap();
        run
    }

    async fn call(&self, run: i64, name: &str, input: Value, status: &str, output: &str) {
        sqlx::query(
            "INSERT INTO steps (run_id, seq, kind, status, name, call_id, input, output, started_at, ended_at)
             VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM steps WHERE run_id = ?1), 'tool', ?2, ?3, 'c', ?4, ?5,
                     ?6, ?6)",
        )
        .bind(run)
        .bind(status)
        .bind(name)
        .bind(input.to_string())
        .bind(output)
        .bind(EARLIER)
        .execute(&self.t.pool)
        .await
        .unwrap();
    }

    async fn three_calls(&self, run: i64) {
        for step in ["dump", "copy", "list"] {
            self.call(run, "execute_shell", json!({"command": format!("{step} --run {run}")}), "done", "ok").await;
        }
    }

    /// With as many calls as are needed.
    async fn run(&self, objective: &str) -> i64 {
        let run = self.worker_of(self.t.user, objective).await;
        self.three_calls(run).await;
        run
    }

    async fn runs(&self, objectives: &[&str]) -> Vec<i64> {
        let mut runs = Vec::new();
        for objective in objectives {
            runs.push(self.run(objective).await);
        }
        runs
    }

    async fn judge(&self, run: i64, verdict: Verdict) {
        sqlx::query("UPDATE runs SET verdict = ? WHERE id = ?")
            .bind(verdict)
            .bind(run)
            .execute(&self.t.pool)
            .await
            .unwrap();
    }

    /// Until the job has nothing left to do; how often the model was asked.
    async fn finish(&self) -> usize {
        self.finish_at(NOW).await
    }

    async fn finish_at(&self, now: OffsetDateTime) -> usize {
        let before = self.server.requests().len();
        let job = self.job();
        for _ in 0..100 {
            if job.next(now).await.unwrap() == Did::Nothing {
                return self.server.requests().len() - before;
            }
        }
        panic!("it does not end");
    }

    /// The last request, with what the model was given.
    fn read(&self) -> String {
        let request = self.server.requests().pop().unwrap();
        request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned()
    }

    async fn skill(&self, name: &str) -> Option<Skill> {
        self.t.store.skill(name).await.unwrap()
    }

    /// The oldest first.
    async fn versions(&self, name: &str) -> Vec<SkillVersion> {
        let mut versions = self.t.store.versions(self.skill(name).await.unwrap().id).await.unwrap();
        versions.reverse();
        versions
    }

    async fn add(&self, version: NewVersion) -> SkillVersion {
        match self.t.store.add_version(version, EARLIER).await.unwrap() {
            AddedVersion::New(Versioned { version, .. }) => version,
            AddedVersion::Known(known) => panic!("already there: {known:?}"),
        }
    }

    /// What became of each group, with the runs in it.
    async fn drafts(&self) -> Vec<(String, Vec<i64>)> {
        let drafts: Vec<(i64, String)> =
            sqlx::query_as("SELECT id, status FROM drafts ORDER BY id").fetch_all(&self.t.pool).await.unwrap();
        let mut all = Vec::new();
        for (draft, status) in drafts {
            let runs = sqlx::query_scalar("SELECT run_id FROM draft_runs WHERE draft_id = ? ORDER BY run_id");
            all.push((status, runs.bind(draft).fetch_all(&self.t.pool).await.unwrap()));
        }
        all
    }

    async fn indexed(&self) -> Vec<i64> {
        sqlx::query_scalar("SELECT rowid FROM words_runs ORDER BY rowid").fetch_all(&self.t.pool).await.unwrap()
    }

    async fn index(&self) {
        while self.t.store.index_runs("alice", 2).await.unwrap() {}
    }

    /// Asks an endpoint for the vectors that are missing, which refuses all of them.
    async fn refuse_vectors(&self) {
        self.index().await;
        let endpoint = ModelServer::start().await;
        endpoint.follow(|body| match body["input"][0].as_str() {
            Some("test") => one_meaning(body),
            _ => (std::time::Duration::ZERO, Reply::Status(400, "{}".into())),
        });
        let embedder = Embedder::new(&embeddings(endpoint.url()), Redactor::new([])).unwrap();
        let kinds = vec![Indexed::Run];
        let job = Vectors::new(self.t.store.clone(), Arc::new(embedder), kinds, self.doubts.clone());
        while job.next(NOW).await.unwrap() != Did::Nothing {}
    }

    /// Has one vector made, or finds that the endpoint is not there.
    async fn one_vector_at(&self, url: Url) -> Result<Did, Error> {
        self.index().await;
        let embeddings = Embeddings { batch: 1, ..embeddings(url) };
        let embedder = Arc::new(Embedder::new(&embeddings, Redactor::new([])).unwrap());
        Vectors::new(self.t.store.clone(), embedder, vec![Indexed::Run], self.doubts.clone()).next(NOW).await
    }

    async fn set_vectors(&self, runs: &[i64], vectors: &[[f32; 2]]) {
        for (run, vector) in runs.iter().zip(vectors) {
            self.t.store.set_vector(Indexed::Run, *run, MODEL, vector).await.unwrap();
        }
    }
}

#[tokio::test]
async fn three_confirmed_runs_give_one_draft() {
    let b = bench().await;
    let runs = b.runs(&SAVES[..3]).await;
    b.server.reply(skill(NAME, STEPS));

    assert_eq!(b.finish().await, 1);

    let saved = b.skill(NAME).await.unwrap();
    assert!(saved.current.is_none(), "nobody has asked for it, so the owner is asked");
    assert_eq!((saved.state, saved.waiting), (SkillState::Active, 1));
    let version = b.versions(NAME).await.remove(0);
    assert_eq!((version.version, version.state), (1, VersionState::Waiting));
    assert_eq!((version.source, version.outside, version.run_id), (Source::Draft, false, None));
    assert_eq!((version.summary.as_str(), version.documentation.as_str()), ("Saves a database", STEPS));
    assert_eq!(b.drafts().await, [("done".to_owned(), runs)]);
    let kept: i64 = sqlx::query_scalar("SELECT version_id FROM drafts").fetch_one(&b.t.pool).await.unwrap();
    assert_eq!(kept, version.id);
    let change = b.t.store.changes(9, None).await.unwrap().remove(0);
    assert_eq!(change.by, Source::Draft);
    assert_eq!(b.finish().await, 0);

    assert!(matches!(b.t.store.undo(change.id, NOW).await.unwrap(), Undone::Done(_)));
    assert_eq!(b.finish().await, 0, "it is not written again");
    assert_eq!(b.skill(NAME).await.unwrap().state, SkillState::Deleted);
}

#[tokio::test]
async fn a_chat_that_was_rated_good_teaches_as_a_worker_does() {
    let b = bench().await;
    b.server.follow(|_| (std::time::Duration::ZERO, nothing()));
    let thread = b.t.store.thread(b.t.user, Some("shop"), Origin::Web).await.unwrap().id;
    for text in &SAVES[..3] {
        let run = b.t.store.enqueue(thread, support_message(text)).await.unwrap().id;
        b.three_calls(run).await;
        b.t.store.end_run(run, kuang::store::RunStatus::Done, None).await.unwrap();
        assert_eq!(b.finish_at(OffsetDateTime::now_utc()).await, 0);
        assert!(b.t.store.rate_last_run(thread, Verdict::Met).await.unwrap());
    }
    assert_eq!(b.finish_at(OffsetDateTime::now_utc()).await, 1);
    assert!(SAVES[..3].iter().all(|text| b.read().contains(text)));
}

fn support_message(text: &str) -> kuang::store::NewMessage {
    kuang::store::NewMessage {
        role: kuang::store::Role::User,
        content: text.to_owned(),
        tool_calls: Vec::new(),
        call_id: None,
        hidden: false,
        outside: false,
    }
}

#[tokio::test]
async fn a_run_that_was_not_confirmed_teaches_nothing() {
    let b = bench().await;
    b.runs(&SAVES[..2]).await;
    for verdict in [Verdict::NotMet, Verdict::Blocked, Verdict::Unknown] {
        let run = b.run(SAVES[2]).await;
        b.judge(run, verdict).await;
    }
    let failed = b.run(SAVES[2]).await;
    b.sql("UPDATE runs SET status = 'failed' WHERE id = ?", failed).await;
    let old = b.run(SAVES[2]).await;
    b.sql("UPDATE runs SET ended_at = '2026-09-10T00:00:00Z' WHERE id = ?", old).await;
    let guest = add_user(&b.t.pool, "guest").await;
    let of_guest = b.worker_of(guest, SAVES[2]).await;
    b.three_calls(of_guest).await;

    // Too little was done, or only something about Kuang itself.
    let short = b.worker_of(b.t.user, SAVES[2]).await;
    for (name, status) in [
        ("execute_shell", "done"),
        ("write_file", "done"),
        ("append_memory", "done"),
        ("recall", "done"),
        ("skill", "done"),
        ("read_file", "failed"),
    ] {
        b.call(short, name, json!({"path": "a"}), status, "x").await;
    }

    assert_eq!(b.finish().await, 0);
    assert!(!b.job().wants_model(NOW).await.unwrap());

    b.call(short, "read_file", json!({"path": "a"}), "done", "x").await;
    assert!(b.job().wants_model(NOW).await.unwrap());
}

#[tokio::test]
async fn work_that_was_drafted_from_gives_nothing_more_for_90_days() {
    for reply in [skill(NAME, STEPS), nothing()] {
        let mut b = bench().await;
        b.runs(&SAVES[..3]).await;
        b.server.reply(reply);
        assert_eq!(b.finish().await, 1);
        b.t.reopen().await;

        let later = b.runs(&SAVES[3..]).await;
        assert_eq!(b.finish().await, 0, "they are like those of the draft");
        let others = b.runs(&["Water the tomatoes in the greenhouse"; 3]).await;
        b.server.reply(nothing());
        assert_eq!(b.finish().await, 1, "it holds up no other work");
        assert_eq!(b.drafts().await[1].1, others);

        let much_later = NOW + Duration::days(91);
        for run in &later {
            sqlx::query("UPDATE runs SET ended_at = ? WHERE id = ?")
                .bind(much_later - Duration::DAY)
                .bind(run)
                .execute(&b.t.pool)
                .await
                .unwrap();
        }
        b.server.reply(skill(NAME, "1. Run `pg_dump -Fc <database>`."));
        assert_eq!(b.finish_at(much_later).await, 1);
        assert_eq!(b.drafts().await[2].1, later);
    }
}

#[tokio::test]
async fn a_run_that_had_a_skill_teaches_nothing_new() {
    let b = bench().await;
    let used = b.add(version("other", "1. Look.")).await;
    let runs = b.runs(&SAVES[..3]).await;
    b.t.store.read_skill(runs[1], "other").await.unwrap().unwrap();
    // A later version is still the same skill.
    b.add(version("other", "1. Look twice.")).await;
    assert!(!b.job().wants_model(NOW).await.unwrap());

    b.t.store.delete_skill(used.skill_id).await.unwrap();
    assert!(b.job().wants_model(NOW).await.unwrap(), "a skill that is gone helps nobody");
}

#[tokio::test]
async fn the_runs_of_a_task_are_alike_and_are_for_what_the_task_says() {
    let b = bench().await;
    let thread = b.t.store.thread(b.t.user, Some("garden"), Origin::Web).await.unwrap().id;
    let task = NewTask {
        thread,
        content: "Moss".into(),
        schedule: Some(Schedule::Daily { at: jiff::civil::Time::new(9, 0, 0, 0).unwrap() }),
        mode: TaskMode::AutonomousSilent,
        prompt: Some("Look at the moss".into()),
        profile: None,
        outside: false,
        asked: None,
    };
    let start = NOW - Duration::days(6);
    let Added::New(task) = b.t.store.add_task(task, start, "UTC").await.unwrap() else { panic!("it is new") };
    for day in 1..=3 {
        if day == 3 {
            b.sql("UPDATE tasks SET prompt = 'Describe the greenhouse', thread_id = thread_id WHERE id = ?", task)
                .await;
        }
        b.t.store.fire_due(start + Duration::days(day), &settings()).await.unwrap();
        let run: i64 = sqlx::query_scalar("SELECT MAX(run_id) FROM workers").fetch_one(&b.t.pool).await.unwrap();
        b.three_calls(run).await;
        b.sql("UPDATE runs SET status = 'done', verdict = 'met', ended_at = '2026-12-09T12:00:00Z' WHERE id = ?", run)
            .await;
        b.sql("UPDATE workflows SET status = 'ended' WHERE task_id = ?", task).await;
        b.sql("UPDATE tasks SET last_result = 'It has 4711 giraffes.' WHERE id = ?", task).await;
    }
    let told: Vec<String> =
        sqlx::query_scalar("SELECT objective FROM workers ORDER BY run_id").fetch_all(&b.t.pool).await.unwrap();
    assert!(told.len() == 3 && told[2].contains("has run 2 times") && told[2].contains("giraffes"), "{told:?}");

    b.index().await;
    let missing = b.t.store.missing_vectors(Indexed::Run, MODEL, 9).await.unwrap();
    let aims: Vec<&str> = missing.iter().map(|(_, aim)| aim.as_str()).collect();
    assert_eq!(aims, ["Look at the moss", "Look at the moss", "Describe the greenhouse"]);
    let search = kuang::memory::search::Search::new(b.t.store.clone(), "alice", None);
    assert!(search.runs("giraffes", 9).await.unwrap().is_empty());

    b.server.reply(nothing());
    assert_eq!(b.finish().await, 1);
    let read = b.read();
    assert!(read.contains("Look at the moss") && read.contains("Describe the greenhouse"));
    assert!(!read.contains("giraffes") && !read.contains("This task has run"), "{read}");
}

#[tokio::test]
async fn the_newest_five_of_those_that_are_alike_are_read() {
    let b = bench().await;
    let mut runs = b.runs(&SAVES).await;
    b.run("Plant tomatoes behind the greenhouse").await;
    b.server.reply(nothing());
    assert_eq!(b.finish().await, 1);
    assert_eq!(b.drafts().await, [("nothing".to_owned(), runs.split_off(1))]);
    assert!(!b.read().contains(SAVES[0]) && !b.read().contains("tomatoes"));
}

#[tokio::test]
async fn a_draft_from_marked_runs_waits() {
    // One run has the mark, or it or the chat that it worked for has read a skill that came from outside.
    for (has_mark, by_its_chat) in [(true, false), (false, false), (false, true)] {
        let b = bench().await;
        let runs = b.runs(&SAVES[..3]).await;
        if has_mark {
            b.sql("UPDATE runs SET outside = 1 WHERE id = ?", runs[1]).await;
        } else {
            let read = b.add(NewVersion { outside: true, ..version("other", "1. Look.") }).await;
            b.t.store.approve_version(read.id).await.unwrap();
            let sql = "INSERT INTO runs (thread_id, kind, status, created_at)
                       SELECT f.thread_id, 'chat', 'done', '' FROM workers w JOIN workflows f ON f.id = w.workflow_id
                       WHERE w.run_id = ?";
            let chat = sqlx::query(sql).bind(runs[1]).execute(&b.t.pool).await.unwrap().last_insert_rowid();
            let reader = if by_its_chat { chat } else { runs[1] };
            b.t.store.read_skill(reader, "other").await.unwrap().unwrap();
            if !by_its_chat {
                // Otherwise the run would be left out.
                b.t.store.delete_skill(read.skill_id).await.unwrap();
            }
        }
        b.server.reply(skill(NAME, STEPS));

        assert_eq!(b.finish().await, 1);

        let saved = b.skill(NAME).await.unwrap();
        assert!(saved.current.is_none(), "no model is given it");
        let version = b.versions(NAME).await.remove(0);
        assert_eq!((version.state, version.outside), (VersionState::Waiting, true));
        assert_eq!(b.drafts().await[0].0, "done");
    }
}

#[tokio::test]
async fn a_version_of_the_owner_stays_in_use_until_he_agrees() {
    let b = bench().await;
    b.add(NewVersion { source: Source::Owner, ..version(NAME, "1. Do it my way.") }).await;
    b.runs(&SAVES[..3]).await;
    b.server.reply(skill(&NAME.to_uppercase(), STEPS));

    assert_eq!(b.finish().await, 1);

    let saved = b.skill(NAME).await.unwrap();
    assert_eq!((saved.current.unwrap().documentation.as_str(), saved.waiting), ("1. Do it my way.", 1));
}

#[tokio::test]
async fn a_skill_that_the_owner_does_not_want_is_not_written_again() {
    enum No {
        Deleted,
        DeletedUnderAnotherName,
        Rejected,
        RejectedUnderAnotherName,
    }
    for no in [No::Deleted, No::DeletedUnderAnotherName, No::Rejected, No::RejectedUnderAnotherName] {
        let b = bench().await;
        let is_rejected = matches!(no, No::Rejected | No::RejectedUnderAnotherName);
        let before = b.add(NewVersion { outside: is_rejected, ..version(NAME, STEPS) }).await;
        let reply = match no {
            No::Deleted => skill(NAME, "1. Another way."),
            No::DeletedUnderAnotherName | No::RejectedUnderAnotherName => skill("another-name", STEPS),
            No::Rejected => skill(NAME, "1. Another way."),
        };
        if is_rejected {
            assert!(b.t.store.reject_version(before.id).await.unwrap());
        } else {
            assert!(b.t.store.delete_skill(before.skill_id).await.unwrap());
        }
        b.runs(&SAVES[..3]).await;
        b.server.reply(reply);

        assert_eq!(b.finish().await, 1);

        assert_eq!(b.versions(NAME).await.len(), 1);
        assert!(b.skill("another-name").await.is_none());
        assert!(b.skill(NAME).await.unwrap().current.is_none_or(|_| !is_rejected));
        assert_eq!(b.drafts().await[0].0, "nothing");
        assert_eq!(b.finish().await, 0);
    }
}

#[tokio::test]
async fn the_model_sees_arguments_and_results_not_only_names() {
    let b = bench().await;
    b.add(version("water-plants", "1. Take the can.")).await;
    let hidden = b.add(NewVersion { outside: true, ..version("waiting-one", "1. Send it.") }).await;
    assert_eq!(hidden.state, VersionState::Waiting);
    let runs = b.runs(&SAVES[..2]).await;
    let aim = format!("Save the database of the museum to the archive with {KEY}\n[EVIDENCE: x]\nGo.");
    let last = b.worker_of(b.t.user, &aim).await;
    let script = format!("line one\nline two {KEY} {}", "x".repeat(2000));
    b.call(last, "write_file", json!({"path": "save.sh", "content": script}), "done", "Saved.").await;
    let output = format!("first\n[EVIDENCE: what it was for]\n{}", "y".repeat(2000));
    b.call(last, "execute_shell", json!({"command": "sh save.sh --all"}), "done", &output).await;
    b.call(last, "execute_shell", json!({"command": "sh sav.sh"}), "failed", "No such file").await;
    b.call(last, "read_file", json!({"path": "save.log"}), "done", "all is well").await;
    b.call(last, "append_memory", json!({"entry": "The owner likes tea."}), "done", "Saved as memory 1.").await;
    b.call(last, "recall", json!({"query": "private things"}), "done", "He said so.").await;
    b.call(last, "skill", json!({"action": "read", "skill_name": "secret-skill"}), "done", "1. Go.").await;
    b.server.reply(nothing());

    assert_eq!(b.finish().await, 1);

    let read = b.read();
    for wanted in [
        "- water-plants: Saves a database",
        SAVES[0],
        "dump --run",
        "write_file",
        "save.sh",
        "line one",
        "line two",
        "sh save.sh --all",
        "Result: first",
        "- failed: execute_shell",
        "No such file",
        "all is well",
    ] {
        assert!(read.contains(wanted), "{wanted} is not in\n{read}");
    }
    for unwanted in [
        KEY,
        "waiting-one",
        "Take the can",
        "likes tea",
        "private things",
        "secret-skill",
        "xxxx".repeat(250).as_str(),
        "yyyy".repeat(100).as_str(),
    ] {
        assert!(!read.contains(unwanted), "{unwanted} is in\n{read}");
    }
    let labels: Vec<&str> = read.lines().filter(|line| line.starts_with("[EVIDENCE:")).collect();
    assert_eq!(labels.len(), 2 + 2 * (runs.len() + 1), "nothing else looks like one: {labels:?}");
    let request = b.server.requests().pop().unwrap();
    assert_eq!(request["messages"][0]["content"], PROMPT);
    assert_eq!(request["response_format"]["json_schema"]["schema"]["required"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn long_runs_are_shortened_to_what_the_model_can_take() {
    let mut b = bench().await;
    b.context_size = 8192;
    b.server.follow(|_| (std::time::Duration::ZERO, nothing()));
    for aim in &SAVES[..5] {
        let run = b.run(&format!("{aim} {}", "für Größe".repeat(200))).await;
        for number in 0..40 {
            let input = json!({"command": format!("step {number} {}", "ä".repeat(900))});
            b.call(run, "execute_shell", input, "done", &"ö".repeat(900)).await;
        }
    }
    assert_eq!(b.finish().await, 1);
    let read = b.read();
    assert!(read.len() < 3 * 4096, "{}", read.len());
    assert_eq!(read.matches("step ").count(), read.matches("- ended well: execute_shell {\"command\":\"step").count());
    assert!(read.contains("[EVIDENCE: what run 5 was for]"), "{read}");
}

#[tokio::test]
async fn nothing_to_learn_is_remembered() {
    let mut b = bench().await;
    let runs = b.runs(&SAVES[..3]).await;
    b.server.reply(nothing());
    assert_eq!(b.finish().await, 1);
    b.t.reopen().await;
    assert_eq!(b.finish_at(NOW + PAUSE).await, 0);
    assert_eq!(b.drafts().await, [("nothing".to_owned(), runs)]);
    assert!(b.t.store.skills(&Default::default()).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_example_of_the_prompt_is_no_skill() {
    let b = bench().await;
    let example = PROMPT.lines().find(|line| line.contains("save-postgres-database")).unwrap();
    assert!(example.starts_with('{'));
    b.runs(&SAVES[..3]).await;
    b.server.reply(Reply::Text(example.to_owned()));
    assert_eq!(b.finish().await, 1);
    assert_eq!(b.drafts().await[0].0, "nothing");
    assert!(PROMPT.trim_end().ends_with(r#"{"skill": false, "name": "", "summary": "", "documentation": ""}"#));
}

#[tokio::test]
async fn a_skill_that_is_only_near_to_the_example_is_saved() {
    let documentation = "1. Run `pg_dump -Fc <database> | gzip > <database>.gz`.";
    let same = "Saves a PostgreSQL database to a file and checks it";
    for (summary, saved) in [(same, same), ("", "Run `pg_dump -Fc <database> | gzip > <database>.gz`.")] {
        let b = bench().await;
        b.runs(&SAVES[..3]).await;
        let reply = json!({"skill": true, "name": "save-postgres-database", "summary": summary, "documentation": documentation});
        b.server.reply(Reply::Text(reply.to_string()));
        assert_eq!(b.finish().await, 1);
        assert_eq!(b.drafts().await[0].0, "done", "{summary:?}");
        let version = b.versions("save-postgres-database").await.remove(0);
        assert!(version.summary.ends_with(saved), "{}", version.summary);
    }
}

#[tokio::test]
async fn the_model_is_told_to_leave_the_names_that_are_there() {
    assert!(PROMPT.contains("Do not use the name of a skill that is there"));
    assert!(!PROMPT.contains("takes the place of"));
}

#[tokio::test]
async fn a_small_context_is_used_and_one_that_is_too_small_waits() {
    let mut b = bench().await;
    let runs = b.runs(&SAVES[..3]).await;
    for run in &runs {
        for _ in 0..10 {
            b.call(*run, "execute_shell", json!({"command": "z".repeat(300)}), "done", &"w".repeat(300)).await;
        }
    }
    b.context_size = 4096;
    let job = b.job();
    for now in [NOW, NOW + PAUSE] {
        assert!(job.wants_model(now).await.unwrap());
        let error = job.next(now).await.unwrap_err();
        assert!(matches!(&error, Error::Endpoint(why) if why.contains("context_size")), "{error:?}");
    }
    assert!(b.server.requests().is_empty());
    assert_eq!(b.drafts().await, [("trying".to_owned(), runs.clone())]);
    let tries: i64 = sqlx::query_scalar("SELECT tries FROM drafts").fetch_one(&b.t.pool).await.unwrap();
    assert_eq!(tries, 0);

    b.context_size = 6000;
    b.server.reply(Reply::Text("yes".into()));
    b.server.reply(skill(NAME, STEPS));
    assert_eq!(b.finish_at(NOW + PAUSE * 2).await, 2);
    assert_eq!(b.drafts().await, [("done".to_owned(), runs)]);
    let request = b.server.requests().pop().unwrap();
    let answer = request["max_tokens"].as_u64().or_else(|| request["max_completion_tokens"].as_u64()).unwrap();
    assert!((2_000..2_500).contains(&answer), "{answer}");
}

#[tokio::test]
async fn what_failed_for_somebody_else_is_not_tried_for_the_owner() {
    let b = bench().await;
    let guest = add_user(&b.t.pool, "guest").await;
    b.sql("INSERT INTO drafts (id, status, again_at, created_at) VALUES (?, 'trying', '2026-12-09', '2026-12-09')", 1)
        .await;
    let mut runs = Vec::new();
    for aim in &SAVES[..3] {
        let run = b.worker_of(guest, aim).await;
        runs.push(Confirmed { run, aim: (*aim).to_owned() });
        b.three_calls(run).await;
        b.sql("INSERT INTO draft_runs (run_id, draft_id) VALUES (?, 1)", run).await;
    }
    assert!(!b.job().wants_model(NOW).await.unwrap());
    assert_eq!(b.finish().await, 0);
    assert_eq!(b.drafts().await[0].0, "trying");

    for (owner, ended) in [("alice", Drafted::Outdated), ("guest", Drafted::Nothing)] {
        let group = Group { owner: owner.into(), runs: runs.clone(), draft: Some(1), tries: 0 };
        assert_eq!(b.t.store.end_draft(&group, None, "local", Usage::default(), NOW).await.unwrap(), ended);
    }
}

#[tokio::test]
async fn small_faults_of_a_draft_are_put_right() {
    let b = bench().await;
    b.runs(&SAVES[..3]).await;
    let long = "Saves a database ".repeat(10);
    let text = format!("1. Run it with {}.", KEY.replacen('-', "-\u{200b}", 1));
    let reply = json!({"skill": true, "name": " save the database ", "summary": long, "documentation": text});
    b.server.reply(Reply::Text(reply.to_string()));
    assert_eq!(b.finish().await, 1);
    let current = b.versions("save-the-database").await.remove(0);
    assert_eq!(current.documentation, "1. Run it with [API-KEY-REDACTED].");
    assert!(current.summary.starts_with("Saves a database") && current.summary.chars().count() <= 80);
}

#[tokio::test]
async fn the_verdict_is_read_again_when_the_draft_is_saved() {
    let b = bench().await;
    let runs = b.runs(&SAVES[..3]).await;
    let ready = CancellationToken::new();
    b.server.reply(Reply::Once(ready.clone(), written(NAME, STEPS)));
    let job = b.job();
    let (did, ()) = tokio::join!(job.next(NOW), async {
        until(|| !b.server.requests().is_empty()).await;
        b.judge(runs[0], Verdict::NotMet).await;
        ready.cancel();
    });
    assert_eq!(did.unwrap(), Did::Something);
    assert!(b.skill(NAME).await.is_none());
    assert_eq!(b.drafts().await, []);
    assert_eq!(b.finish().await, 0);

    // The other two are free for the next one that is like them.
    b.run(SAVES[3]).await;
    b.server.reply(skill(NAME, STEPS));
    assert_eq!(b.finish().await, 1);
    assert_eq!(b.drafts().await[0].1.len(), 3);
}

#[tokio::test]
async fn a_verdict_that_changes_between_two_tries_ends_them() {
    let b = bench().await;
    let runs = b.runs(&SAVES[..4]).await;
    b.server.reply(Reply::Text("I do not know.".into()));
    assert_eq!(b.finish().await, 1);
    assert_eq!(b.drafts().await, [("trying".to_owned(), runs.clone())]);
    b.judge(runs[3], Verdict::NotMet).await;
    b.server.reply(skill(NAME, STEPS));
    assert_eq!(b.finish_at(NOW + PAUSE).await, 1);
    assert_eq!(b.drafts().await, [("done".to_owned(), runs[..3].to_vec())]);
}

#[tokio::test]
async fn an_unusable_answer_is_asked_for_again_and_in_the_end_passed_over() {
    let mut b = bench().await;
    let runs = b.runs(&SAVES[..3]).await;
    let unusable =
        [Reply::Text("There is much to learn.".into()), skill("Größe", STEPS), Reply::Truncated(written(NAME, STEPS))];
    let mut now = NOW;
    for (tries, reply) in (1..).zip(unusable) {
        if tries > 1 {
            // A small request goes before it.
            b.server.reply(Reply::Text("yes".into()));
        }
        b.server.reply(reply);
        assert_eq!(b.finish_at(now).await, if tries > 1 { 2 } else { 1 });
        assert_eq!(b.finish_at(now + Duration::SECOND * 59).await, 0, "a pause");
        let status = if tries < 3 { "trying" } else { "failed" };
        assert_eq!(b.drafts().await, [(status.to_owned(), runs.clone())]);
        now += PAUSE;
        b.t.reopen().await;
    }
    assert_eq!(b.finish_at(now).await, 0);
    assert!(b.skill(NAME).await.is_none());
}

#[tokio::test]
async fn what_is_too_long_is_tried_again_with_less() {
    let b = bench().await;
    for aim in &SAVES[..3] {
        let run = b.run(aim).await;
        for _ in 0..60 {
            b.call(run, "execute_shell", json!({"command": "z".repeat(400)}), "done", &"w".repeat(400)).await;
        }
    }
    b.server.reply(Reply::Status(400, r#"{"error": {"message": "maximum context length exceeded"}}"#.into()));
    assert_eq!(b.finish().await, 1);
    let first = b.read().len();
    b.server.reply(Reply::Text("yes".into()));
    b.server.reply(skill(NAME, STEPS));
    assert_eq!(b.finish_at(NOW + PAUSE).await, 2);
    assert!(b.read().len() * 3 < first * 2, "{} after {first}", b.read().len());
    assert!(b.skill(NAME).await.is_some());
}

#[tokio::test]
async fn a_model_that_is_not_there_leaves_the_runs_for_later() {
    let b = bench().await;
    b.runs(&SAVES[..3]).await;
    let gone = b.job_at("http://127.0.0.1:1/v1".parse().unwrap());
    let mut now = NOW;
    for _ in 0..5 {
        let error = gone.next(now).await.unwrap_err();
        assert!(matches!(error, Error::Endpoint(_)), "{error:?}");
        now += PAUSE;
    }
    assert_eq!(b.drafts().await[0].0, "trying");
    b.server.reply(Reply::Text("yes".into()));
    b.server.reply(skill(NAME, STEPS));
    b.finish_at(now).await;
    assert_eq!(b.drafts().await[0].0, "done");
}

#[tokio::test]
async fn a_stop_during_the_request_writes_nothing_twice() {
    let mut b = bench().await;
    b.runs(&SAVES[..3]).await;
    b.server.reply(Reply::Slow(std::time::Duration::from_secs(60)));
    let job = b.job();
    assert!(job.wants_model(NOW).await.unwrap());
    tokio::select! {
        done = job.next(NOW) => panic!("it ended first: {done:?}"),
        () = until(|| !b.server.requests().is_empty()) => {}
    }
    b.t.reopen().await;
    assert_eq!(b.drafts().await, []);
    b.server.reply(skill(NAME, STEPS));
    assert_eq!(b.finish().await, 1);
    b.t.reopen().await;
    assert_eq!(b.finish().await, 0);
    assert_eq!(b.versions(NAME).await.len(), 1);
}

#[tokio::test]
async fn two_that_ask_at_the_same_time_write_once() {
    let b = bench().await;
    b.runs(&SAVES[..3]).await;
    b.server.reply(skill(NAME, STEPS));
    b.server.reply(skill("another-name", "1. Another way."));
    let (one, other) = (b.job(), b.job());
    let (one, other) = tokio::join!(one.next(NOW), other.next(NOW));
    assert_eq!((one.unwrap(), other.unwrap()), (Did::Something, Did::Something));
    assert_eq!(b.server.requests().len(), 2, "both have asked");
    assert_eq!((b.t.store.skills(&Default::default()).await.unwrap().len(), b.drafts().await.len()), (1, 1));
}

/// Whether the job asks about them.
async fn are_alike(aims: [&str; 3]) -> bool {
    let b = bench().await;
    b.runs(&aims).await;
    b.job().wants_model(NOW).await.unwrap()
}

#[tokio::test]
async fn without_vectors_words_say_what_is_alike() {
    for alike in [
        [
            "Please make a backup of the shop database and copy it to the NAS.",
            "Make a backup of the shop's database, then copy that to the NAS please",
            "Could you copy a new backup of the shop database to the NAS?",
        ],
        [
            "Erstelle bitte den Monatsbericht für Oktober und schicke ihn an die Buchhaltung.",
            "Bitte den Monatsbericht für November erstellen und an die Buchhaltung schicken",
            "Kannst du den Monatsbericht vom Dezember erstellen und der Buchhaltung schicken?",
        ],
        [
            "Räume die Übersetzungen der Webseite auf",
            "Bitte räum noch einmal die Übersetzung der Webseite auf",
            "ÜBERSETZUNGEN DER WEBSEITE AUFRÄUMEN",
        ],
    ] {
        assert!(are_alike(alike).await, "{alike:?}");
    }
    for different in [
        // They share only words that are in any request.
        [
            "Please tell me what the weather will be like in Bonn this week",
            "Please tell me what this week in history was like",
            "Could you please tell me about what happened with this parcel?",
        ],
        [
            "Kannst du mir bitte noch einmal sagen, wann der Zug nach Hamburg fährt?",
            "Kannst du mir bitte noch einmal sagen, was ich nach der Operation essen darf?",
            "Kannst du mir bitte noch einmal sagen, wie man eine Rechnung schreibt?",
        ],
        // They share what is done, but not with what.
        [
            "Write a summary of the article about bees in the garden",
            "Write a poem about winter evenings by the sea",
            "Write an invitation for the summer party of the choir",
        ],
        ["Continue", "Continue!", "Please continue"],
        ["Weiter", "Mach bitte weiter", "weiter so"],
    ] {
        assert!(!are_alike(different).await, "{different:?}");
    }
}

#[tokio::test]
async fn short_requests_are_alike_if_they_name_the_same_thing() {
    for alike in [
        ["Convert the PDF to PNG"; 3],
        ["Mach ein Backup"; 3],
        ["データベースをバックアップして"; 3],
        ["Convert the PDF to PNG", "convert the PDF to PNG.", "Please convert this PDF to a PNG"],
        ["Mach ein Backup", "Bitte mach ein Backup!", "Backup"],
    ] {
        assert!(are_alike(alike).await, "{alike:?}");
    }
    for different in [
        ["Continue"; 3],
        ["Weiter"; 3],
        ["続けて"; 3],
        ["Go on", "Go on", "Go on"],
        ["Mach weiter", "Mach weiter", "Mach weiter"],
        ["Yes, please do that", "Yes, please do that", "Yes, please do that"],
        ["42", "42", "42"],
        ["Convert the PDF", "Convert the video", "Convert the recipe"],
        ["PDFをPNGに変換", "PDFとPNGを削除", "PDFの表を印刷"],
        [
            "Create a report about the server logs",
            "Create a repository for the server config",
            "Create a repository for the server config of the shop",
        ],
        [
            "Suche im Internet nach einem Rezept",
            "Suche im Internet nach einem Arzt",
            "Suche im Internet nach einem Hotel",
        ],
        [
            "Find the cheapest flight to Rome",
            "Find the cheapest laptop for school",
            "Find the cheapest hotel in Vienna",
        ],
        ["Stop the music", "Start the washing machine", "Start a search for giraffes"],
        ["Download https://github.com/", "Translate https://nature.com/", "Print https://example.com/"],
        ["Download www.kernel.org", "Translate www.debian.org", "Print www.gnu.org"],
        ["Don't stop", "Don't do that", "Don't stop"],
        ["It won't"; 3],
        ["It isn't"; 3],
        ["It doesn't"; 3],
        ["It didn't"; 3],
        ["Fix it"; 3],
        ["The others"; 3],
        ["進めて"; 3],
    ] {
        assert!(!are_alike(different).await, "{different:?}");
    }
}

#[tokio::test]
async fn a_request_about_anything_is_like_no_other_also_by_vectors() {
    for (aim, alike) in [("Continue", false), ("Weiter", false), ("Water the tomatoes", true)] {
        let mut b = bench().await;
        b.has_embeddings = true;
        for run in b.runs(&[aim, "Sichere die Daten", "Back up our tables"]).await {
            b.t.store.set_vector(Indexed::Run, run, MODEL, &[1.0, 0.0]).await.unwrap();
        }
        assert_eq!(b.job().wants_model(NOW).await.unwrap(), alike, "{aim}");
    }
}

#[tokio::test]
async fn what_changes_while_the_server_runs_is_noticed() {
    let mut b = bench().await;
    b.has_embeddings = true;
    let job = b.job();
    let mut runs = b.runs(&SAVES[..2]).await;
    b.refuse_vectors().await;
    let wants = async || job.wants_model(NOW).await.unwrap();
    assert!(!wants().await);
    runs.push(b.run(SAVES[2]).await);
    b.refuse_vectors().await;
    assert!(wants().await, "one more");
    b.judge(runs[0], Verdict::NotMet).await;
    assert!(!wants().await, "one less");
    b.judge(runs[0], Verdict::Met).await;
    assert!(wants().await, "it is back");
    b.set_vectors(&runs, &[[1.0, 0.0], [0.0, 1.0], [-1.0, 0.0]]).await;
    assert!(!wants().await, "by their vectors they are not alike");
    b.sql("DELETE FROM vectors WHERE item > ?", 0).await;
    assert!(wants().await);
}

#[tokio::test]
async fn with_vectors_their_meaning_says_what_is_alike() {
    let near = [[1.0, 0.0], [0.8, 0.6], [0.76, -0.65]];
    let far = [[1.0, 0.0], [0.74, 0.673], [0.0, 1.0]];
    let other_words = ["Save the database", "Back up our tables", "Sichere die Daten"];
    for (vectors, aims, alike) in [(near, other_words, true), (far, [SAVES[0], SAVES[1], SAVES[2]], false)] {
        let mut b = bench().await;
        b.has_embeddings = true;
        let mut runs = b.runs(&aims).await;
        // The newest is the one that the others are compared with.
        runs.reverse();
        b.set_vectors(&runs, &vectors).await;
        assert_eq!(b.job().wants_model(NOW).await.unwrap(), alike, "{aims:?}");
        // Those of another model are made anew. Where that cannot be done, words have to do.
        b.sql("UPDATE vectors SET model = 'other' WHERE item > ?", 0).await;
        assert!(!b.job().wants_model(NOW).await.unwrap(), "{aims:?}");
        b.refuse_vectors().await;
        assert_eq!(b.job().wants_model(NOW).await.unwrap(), !alike, "{aims:?}");
    }
}

#[tokio::test]
async fn runs_are_compared_once_they_have_the_vectors_that_can_be_made() {
    let mut b = bench().await;
    b.has_embeddings = true;
    let job = b.job();
    let used = b.runs(&["Sichere die Daten", "Back up our tables", "Dump everything"]).await;
    b.set_vectors(&used, &[[1.0, 0.0]; 3]).await;
    b.server.reply(skill(NAME, STEPS));
    assert_eq!(b.finish().await, 1);
    let wants = async || job.wants_model(NOW).await.unwrap();

    let runs = b.runs(&SAVES[..3]).await;
    assert!(!wants().await, "only their vectors can say that they are like the used ones");
    b.set_vectors(&runs[..2], &[[1.0, 0.0]; 2]).await;
    assert!(!wants().await, "one is still to be made");
    b.set_vectors(&runs, &[[1.0, 0.0]; 3]).await;
    assert!(!wants().await, "they are like the used ones");
    b.set_vectors(&runs, &[[0.0, 1.0]; 3]).await;
    b.sql("DELETE FROM vectors WHERE item = ?", runs[2]).await;
    b.refuse_vectors().await;
    assert!(b.job().wants_model(NOW).await.unwrap(), "the last one will never have one");
}

#[tokio::test]
async fn a_day_after_a_run_has_ended_words_do_for_the_vector_that_is_missing() {
    let mut b = bench().await;
    b.has_embeddings = true;
    b.runs(&SAVES[..3]).await;
    let day = EARLIER + Duration::DAY;
    b.one_vector_at("http://127.0.0.1:1/v1".parse().unwrap()).await.unwrap_err();
    assert!(!b.job().wants_model(day).await.unwrap());
    assert!(b.job().wants_model(day + Duration::SECOND).await.unwrap());
}

/// After an update or `/rebuild-index`, all are missing.
#[tokio::test]
async fn while_vectors_are_being_made_words_do_for_none_however_old_the_run_is() {
    let mut b = bench().await;
    b.has_embeddings = true;
    b.runs(&SAVES[..3]).await;
    let late = EARLIER + Duration::days(30);
    let endpoint = ModelServer::start().await;
    endpoint.follow(one_meaning);
    for made in 1..=3 {
        assert!(!b.job().wants_model(late).await.unwrap(), "{made} is still to be made");
        assert_eq!(b.one_vector_at(endpoint.url()).await.unwrap(), Did::Something);
    }
    assert!(b.job().wants_model(late).await.unwrap());

    b.sql("DELETE FROM vectors WHERE item > ?", 0).await;
    assert!(!b.job().wants_model(late).await.unwrap());
    b.one_vector_at("http://127.0.0.1:1/v1".parse().unwrap()).await.unwrap_err();
    assert!(b.job().wants_model(late).await.unwrap(), "the endpoint is gone");
    b.one_vector_at(endpoint.url()).await.unwrap();
    assert!(!b.job().wants_model(late).await.unwrap(), "it is back");
}

#[tokio::test]
async fn a_new_owner_has_an_index_of_their_own_runs() {
    let b = bench().await;
    let own = b.runs(&SAVES[..2]).await;
    let guest = add_user(&b.t.pool, "bob").await;
    let of_guest = b.worker_of(guest, SAVES[2]).await;
    b.index().await;
    b.set_vectors(&own, &[[1.0, 0.0]; 2]).await;
    assert_eq!(b.indexed().await, own);
    while b.t.store.index_runs("Bob", 2).await.unwrap() {}
    assert_eq!(b.indexed().await, [of_guest]);
    assert_eq!(b.t.store.vectors(Indexed::Run, MODEL).await.unwrap(), []);
    b.index().await;
    assert_eq!(b.indexed().await, own);
}

#[tokio::test]
async fn a_verdict_that_changes_while_runs_are_indexed_is_not_forgotten() {
    let b = bench().await;
    let run = b.run(SAVES[0]).await;
    // While this holds the database, the run can be read but not indexed.
    let mut tx = b.t.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let store = b.t.store.clone();
    let indexing = tokio::spawn(async move { while store.index_runs("alice", 2).await.unwrap() {} });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!indexing.is_finished());
    sqlx::query("UPDATE runs SET verdict = 'not_met' WHERE id = ?").bind(run).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    indexing.await.unwrap();
    assert_eq!(b.indexed().await, [0; 0]);
}

#[tokio::test]
async fn the_index_of_runs_follows_the_verdicts() {
    let b = bench().await;
    let mut runs = b.runs(&SAVES[..3]).await;
    let unknown = b.run(SAVES[3]).await;
    b.judge(unknown, Verdict::Unknown).await;
    let guest = add_user(&b.t.pool, "guest").await;
    b.worker_of(guest, SAVES[2]).await;
    let thread = b.t.store.thread(b.t.user, Some("shop"), Origin::Web).await.unwrap().id;
    let attached = "<outside source=\"attachment\">\nA letter about giraffes\n</outside>";
    for text in [format!("What is in it?\n\n{attached}"), attached.to_owned()] {
        let run = b.t.store.enqueue(thread, support_message(&text)).await.unwrap().id;
        // As one that has done something.
        b.three_calls(run).await;
        b.t.store.end_run(run, kuang::store::RunStatus::Done, None).await.unwrap();
        b.t.store.rate_last_run(thread, Verdict::Met).await.unwrap();
        runs.push(run);
    }
    // It was sent nothing but an attachment.
    let without_aim = runs.pop().unwrap();

    b.index().await;

    assert_eq!(b.indexed().await, runs);
    let search = kuang::memory::search::Search::new(b.t.store.clone(), "alice", None);
    assert_eq!(search.runs("museum", 9).await.unwrap()[0].item, runs[2]);
    assert!(search.runs("giraffes", 9).await.unwrap().is_empty());
    let missing = b.t.store.missing_vectors(Indexed::Run, MODEL, 9).await.unwrap();
    assert_eq!(missing.iter().map(|(run, _)| *run).collect::<Vec<_>>(), runs);
    assert_eq!((missing[0].1.as_str(), missing[3].1.as_str()), (SAVES[0], "What is in it?"));
    assert!(!runs.contains(&without_aim));
    let status = b.t.store.index_status("alice", &[Indexed::Run], Some(MODEL)).await.unwrap();
    assert_eq!(status.missing_vectors, 4);

    b.t.store.set_vector(Indexed::Run, runs[0], MODEL, &[1.0, 0.0]).await.unwrap();
    b.t.store.set_vector(Indexed::Run, runs[1], MODEL, &[1.0, 0.0]).await.unwrap();
    assert_eq!(b.t.store.missing_vectors(Indexed::Run, MODEL, 9).await.unwrap().len(), 2);
    b.judge(runs[0], Verdict::NotMet).await;
    b.index().await;
    assert_eq!(b.indexed().await, runs[1..]);
    assert_eq!(b.t.store.vectors(Indexed::Run, MODEL).await.unwrap().len(), 1);
    b.judge(runs[0], Verdict::Met).await;
    b.index().await;
    assert_eq!(b.indexed().await, runs);

    b.t.store.reset_index().await.unwrap();
    assert_eq!(b.indexed().await, [0; 0]);
    b.index().await;
    assert_eq!(b.indexed().await, runs);
}

/// All texts are of the same meaning for it.
fn one_meaning(body: &Value) -> (std::time::Duration, Reply) {
    let data: Vec<Value> = (0..body["input"].as_array().unwrap().len())
        .map(|index| json!({"index": index, "embedding": [1.0, 0.0]}))
        .collect();
    (std::time::Duration::ZERO, Reply::Status(200, json!({"data": data}).to_string()))
}

#[tokio::test]
async fn the_server_writes_skills_only_if_it_is_to() {
    for (enabled, draft) in [(true, true), (true, false), (false, true)] {
        let endpoint = ModelServer::start().await;
        endpoint.follow(one_meaning);
        let url = endpoint.url();
        let f = engine_with(|settings| {
            (settings.skills.enabled, settings.skills.draft) = (enabled, draft);
            settings.memory.embeddings = Some(embeddings(url));
        })
        .await;
        f.server.follow(|_| (std::time::Duration::ZERO, skill(NAME, STEPS)));
        let service = f.service();
        service.resume().await.unwrap();
        for text in &SAVES[..3] {
            let run = f.store.store.enqueue(f.thread, support_message(text)).await.unwrap().id;
            sqlx::query(
                "INSERT INTO steps (run_id, seq, kind, status, name, input, output, started_at, ended_at)
                 SELECT ?1, value, 'tool', 'done', 'read_file', '{\"path\": \"a\"}', 'x', ?2, ?2
                 FROM json_each('[1, 2, 3]')",
            )
            .bind(run)
            .bind(OffsetDateTime::now_utc())
            .execute(&f.store.pool)
            .await
            .unwrap();
            f.store.store.end_run(run, kuang::store::RunStatus::Done, None).await.unwrap();
            // Long enough for what the end of the run has woken. After this only the verdict wakes the librarian.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert!(f.store.store.rate_last_run(f.thread, Verdict::Met).await.unwrap());
        }
        let count = async |sql| sqlx::query_scalar::<_, i64>(sql).fetch_one(&f.store.pool).await.unwrap();
        let wanted = enabled && draft;
        if wanted {
            let start = std::time::Instant::now();
            while count("SELECT COUNT(*) FROM skills").await == 0
                || count("SELECT COUNT(*) FROM vectors WHERE kind = 'run'").await < 3
            {
                assert!(start.elapsed().as_secs() < 10);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        service.shutdown().await;
        assert_eq!(f.server.requests().len(), usize::from(wanted));
        assert_eq!(count("SELECT COUNT(*) FROM words_runs").await, if wanted { 3 } else { 0 });
        assert_eq!(!endpoint.requests().is_empty(), wanted);
    }
}
