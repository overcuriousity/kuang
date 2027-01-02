//! Test cases that are made of confirmed work, and doing one again.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::{Path, PathBuf};
use std::time::Duration as StdDuration;

use kuang::config::{Evolution, Settings};
use kuang::eval::tasks::bench::{Bench, Outcome};
use kuang::eval::tasks::expect::{Expect, File, Spec};
use kuang::evolution::cases::{CaseParts, Cases};
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::store::cases::Case;
use kuang::store::{Origin, Role, RunStatus, StepEnd, StepKind, StepStatus, Store, Usage, Verdict, VerdictSource};
use kuang::tools::redact::Redactor;
use oc_kit::config::OcConfig;
use serde_json::{Value, json};
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use support::{TestStore, message, store};
use time::{Duration, OffsetDateTime};

const WORKSPACE: &str = "/data/workspace";
const ASKED: &str = "What does the shop owe in total?";
const ANSWER: &str = "The shop owes 420 EUR.";

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// A call that ended well: its tool, its arguments, and what it gave.
type Call<'a> = (&'a str, Value, &'a str);

fn read<'a>(path: &str, content: &'a str) -> Call<'a> {
    ("read_file", json!({"path": path}), content)
}

fn shell<'a>(command: &str, output: &'a str) -> Call<'a> {
    ("execute_shell", json!({"command": command}), output)
}

struct Work {
    t: TestStore,
    model: ModelServer,
    cases: Cases,
}

impl Work {
    async fn new() -> Self {
        let (t, model) = (store().await, ModelServer::start().await);
        let mut settings = support::settings();
        settings.backends[0].base_url = Some(model.url());
        let cases = Cases::new(CaseParts {
            store: t.store.clone(),
            owner: "Alice".into(),
            workspace: WORKSPACE.into(),
            backends: Pool::new(vec![NamedBackend::new(&settings.backends[0]).unwrap().into()]),
            prompt: include_str!("../prompts/case.txt").into(),
            redactor: Redactor::new([KEY.to_owned()]),
        });
        let work = Self { t, model, cases };
        work.expects(json!([{"answer_contains": {"any_of": ["420"]}}]));
        work
    }

    /// What the model says from now on.
    fn expects(&self, expect: Value) {
        self.says(json!({"depends_on_time": false, "expect": expect}));
    }

    fn says(&self, answer: Value) {
        let text = answer.to_string();
        self.model.follow_with(move |_| (StdDuration::ZERO, Reply::Text(text.clone())));
    }

    fn store(&self) -> &Store {
        &self.t.store
    }

    async fn thread(&self) -> i64 {
        self.store().thread(self.t.user, None, Origin::Web).await.unwrap().id
    }

    async fn work_in(&self, thread: i64, asked: &str, calls: &[Call<'_>], answer: &str) -> i64 {
        let store = self.store();
        let run = store.enqueue(thread, message(Role::User, asked)).await.unwrap().id;
        store.set_status(run, RunStatus::Running).await.unwrap();
        for (name, input, output) in calls {
            let step =
                store.begin_step(run, StepKind::Tool, StepStatus::Started, name, Some("c"), input).await.unwrap();
            store.end_step(step.id, done(output), Vec::new()).await.unwrap();
        }
        let step = store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();
        store.end_step(step.id, done(""), vec![message(Role::Assistant, answer)]).await.unwrap();
        assert!(store.end_run(run, RunStatus::Done, None).await.unwrap());
        run
    }

    async fn confirm(&self, run: i64) {
        self.store().judge_run(run, VerdictSource::Owner, Some(Verdict::Met), None, None, now()).await.unwrap();
    }

    /// Confirmed work in a conversation of its own.
    async fn did(&self, asked: &str, calls: &[Call<'_>], answer: &str) -> i64 {
        let run = self.work_in(self.thread().await, asked, calls, answer).await;
        self.confirm(run).await;
        run
    }

    async fn finish(&self) {
        for _ in 0..200 {
            if self.cases.next(now()).await.unwrap() == Did::Nothing {
                return;
            }
        }
        panic!("it does not end");
    }

    /// Of what was just done.
    async fn case_of(&self, calls: &[Call<'_>]) -> Option<Case> {
        let run = self.did(ASKED, calls, ANSWER).await;
        self.finish().await;
        self.cases().await.into_iter().find(|case| case.run == Some(run))
    }

    /// The open and the sealed ones, the newest first.
    async fn cases(&self) -> Vec<Case> {
        let (open, sealed) = (self.store().cases().await.unwrap(), self.store().sealed_cases().await.unwrap());
        assert!(open.iter().all(|case| !case.sealed) && sealed.iter().all(|case| case.sealed));
        let mut all = [open, sealed].concat();
        all.sort_by_key(|case| std::cmp::Reverse(case.run));
        all
    }

    /// As a run whose prompt had these memories, before anybody has judged it.
    async fn did_with(&self, asked: &str, memories: i64) -> i64 {
        let run = self.work_in(self.thread().await, asked, &[], ANSWER).await;
        for memory in 1..=memories {
            let sql = "INSERT INTO shown (run_id, kind, item, place) VALUES (?1, 'memory', ?2, ?2)";
            sqlx::query(sql).bind(run).bind(memory).execute(&self.t.pool).await.unwrap();
        }
        self.confirm(run).await;
        run
    }

    /// What a judge has said of these memories of a run, so nobody is asked any more.
    async fn has_used(&self, run: i64, relied: &[bool]) {
        for (memory, relied) in (1_i64..).zip(relied) {
            let sql =
                "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, ?, 0, 'j')";
            sqlx::query(sql).bind(run).bind(memory).bind(relied).execute(&self.t.pool).await.unwrap();
        }
        let sql = "UPDATE asked_runs SET done = 1 WHERE topic = 'used' AND run_id = ?";
        assert_eq!(sqlx::query(sql).bind(run).execute(&self.t.pool).await.unwrap().rows_affected(), 1);
    }

    /// A worker that a task has started, with this objective.
    async fn worker_of(&self, task: i64, objective: &str) -> i64 {
        let thread = self.thread().await;
        let sql =
            "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?1, 'worker', 'done', ?2, ?2)";
        let run = sqlx::query(sql).bind(thread).bind(now()).execute(&self.t.pool).await.unwrap().last_insert_rowid();
        for (role, content) in [("user", objective), ("assistant", ANSWER)] {
            let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, ?, ?, ?)";
            let sql = sqlx::query(sql).bind(thread).bind(run).bind(role).bind(content).bind(now());
            sql.execute(&self.t.pool).await.unwrap();
        }
        let sql = "INSERT INTO workflows (thread_id, task_id, created_at) VALUES (?, ?, ?)";
        let sql = sqlx::query(sql).bind(thread).bind(task).bind(now());
        let workflow = sql.execute(&self.t.pool).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds) VALUES (?, ?, 1, 'w', ?, 60)";
        let sql = sqlx::query(sql).bind(run).bind(workflow).bind(objective);
        sql.execute(&self.t.pool).await.unwrap();
        self.confirm(run).await;
        run
    }

    async fn task(&self) -> i64 {
        let task = kuang::store::NewTask {
            thread: self.thread().await,
            content: ASKED.into(),
            schedule: None,
            mode: kuang::store::TaskMode::AutonomousSilent,
            prompt: Some(ASKED.into()),
            profile: None,
            outside: false,
            asked: None,
        };
        self.store().add_task(task, now(), "UTC").await.unwrap();
        sqlx::query_scalar("SELECT MAX(id) FROM tasks").fetch_one(&self.t.pool).await.unwrap()
    }

    async fn sql(&self, sql: &'static str) {
        sqlx::query(sql).execute(&self.t.pool).await.unwrap();
    }
}

fn done(output: &str) -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: output.into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: StdDuration::ZERO,
    }
}

fn paths(case: &Case) -> Vec<&str> {
    case.spec.files.iter().map(|file| file.path.as_str()).collect()
}

// What becomes a case

#[tokio::test]
async fn confirmed_work_becomes_a_case_with_its_files_as_they_were_read() {
    let w = Work::new().await;
    let calls = [
        read("bills.txt", "300\n120\n"),
        shell("wc -l bills.txt", "2 bills.txt\n[exit code 0]"),
        ("write_file", json!({"path": "sum.txt", "content": "420\n"}), "Wrote 4 bytes to sum.txt."),
        ("write_file", json!({"path": "bills.txt", "content": "paid\n"}), "Wrote 5 bytes to bills.txt."),
        read("/data/workspace/bills.txt", "paid\n"),
        read("./empty.txt", "[This file is empty.]"),
    ];
    w.expects(json!([
        {"answer_contains": {"any_of": ["420"], "ignore_case": true}},
        {"file_contains": {"path": "sum.txt", "any_of": ["420"], "ignore_case": true}},
    ]));
    let case = w.case_of(&calls).await.unwrap();
    assert_eq!((case.spec.messages.clone(), case.judged, case.sealed), (vec![ASKED.to_owned()], false, false));
    let files: Vec<_> = case.spec.files.iter().map(|file| (file.path.as_str(), file.content.as_str())).collect();
    assert_eq!(files, [("bills.txt", "300\n120\n"), ("empty.txt", "")]);
    assert!(matches!(&case.spec.expect[..], [Expect::AnswerContains(_), Expect::FileContains(_)]));
    assert_eq!(w.model.requests().len(), 1);
    let shown = w.model.requests()[0]["messages"][1]["content"].as_str().unwrap().to_owned();
    for part in [ASKED, "300\n120", "sum.txt", ANSWER] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    // Each run is asked about once.
    w.finish().await;
    assert_eq!((w.cases().await.len(), w.model.requests().len()), (1, 1));
}

#[tokio::test]
async fn work_that_can_give_something_else_the_next_time_becomes_none() {
    let w = Work::new().await;
    let long = "x".repeat(22_000);
    let shortened = "300\n[This text is shortened; do not write it back to the file.]";
    let cut = "300\n[This file is larger than 8 MiB; what comes after that is not shown.]";
    let six: Vec<String> = (0..6).map(|number| format!("{number}.txt")).collect();
    let six: Vec<Call> = six.iter().map(|path| read(path, "1")).collect();
    let refused: Vec<(&str, Vec<Call>)> = vec![
        ("the web", vec![("search_web", json!({"query": "a"}), "420")]),
        ("a page", vec![("fetch_url", json!({"url": "http://a"}), "420")]),
        ("a file that was shortened", vec![read("a.txt", shortened)]),
        ("a file that was cut", vec![read("a.txt", cut)]),
        ("six files", six.clone()),
        ("66000 bytes", vec![read("a.txt", &long), read("b.txt", &long), read("c.txt", &long)]),
        ("a file elsewhere", vec![read("/etc/hosts", "1")]),
        ("a file that somebody changed", vec![read("a.txt", "1"), read("a.txt", "2")]),
        ("the time", vec![shell("date", "[exit code 0]")]),
        ("a file that only a command has read", vec![shell("cat a.txt", "1\n[exit code 0]")]),
        ("a memory", vec![("recall", json!({"query": "a"}), "420")]),
        ("a skill", vec![("skill", json!({"action": "read", "name": "a"}), "420")]),
        ("a worker", vec![("worker_delegation", json!({"objective": "a"}), "420")]),
    ];
    for (what, calls) in refused {
        assert!(w.case_of(&calls).await.is_none(), "{what}");
    }
    assert_eq!(w.model.requests().len(), 0, "nobody is asked about them");
    assert_eq!(paths(&w.case_of(&six[..5]).await.unwrap()).len(), 5);
    assert!(w.case_of(&[read("a.txt", &long), read("b.txt", &long)]).await.is_some());
}

#[tokio::test]
async fn only_work_of_the_owner_that_had_nothing_but_the_request_becomes_one() {
    let w = Work::new().await;
    // A second question depends on what was said before.
    let thread = w.thread().await;
    let first = w.work_in(thread, ASKED, &[], ANSWER).await;
    let second = w.work_in(thread, "And in EUR?", &[], ANSWER).await;
    // One that nobody has confirmed.
    w.did("Not confirmed", &[], ANSWER).await;
    w.sql("UPDATE runs SET verdict = 'unknown' WHERE id = (SELECT MAX(id) FROM runs)").await;
    w.confirm(first).await;
    w.confirm(second).await;
    w.did(&format!("Read {WORKSPACE}/a.txt"), &[], ANSWER).await;
    let relied = w.did_with("Which shop is it?", 2).await;
    w.has_used(relied, &[false, true]).await;
    let guest = support::add_user(&w.t.pool, "bob").await;
    let theirs = w.store().thread(guest, None, Origin::Web).await.unwrap().id;
    let theirs = w.work_in(theirs, ASKED, &[], ANSWER).await;
    w.confirm(theirs).await;
    w.finish().await;
    let runs: Vec<_> = w.cases().await.iter().map(|case| case.run).collect();
    assert_eq!(runs, [Some(first)]);

    // Until it is known how good the judge is, its word is none.
    let doubted = w.work_in(w.thread().await, "What does the baker owe?", &[], ANSWER).await;
    support::is_poor(&w.t.pool, "bad").await;
    let by = VerdictSource::Model;
    w.store().judge_run(doubted, by, Some(Verdict::Met), Some("bad w"), None, now()).await.unwrap();
    w.finish().await;
    assert_eq!(w.cases().await.len(), 1);
    w.sql("UPDATE judge_rates SET is_poor = 0").await;
    w.finish().await;
    assert_eq!(w.cases().await[0].run, Some(doubted));
}

#[tokio::test]
async fn a_case_goes_when_its_run_is_no_longer_confirmed() {
    let w = Work::new().await;
    let run = w.case_of(&[]).await.unwrap().run.unwrap();
    w.store().judge_run(run, VerdictSource::Owner, Some(Verdict::NotMet), None, None, now()).await.unwrap();
    assert!(w.cases().await.is_empty());
}

#[tokio::test]
async fn work_waits_until_it_is_known_which_memories_it_relied_on() {
    let w = Work::new().await;
    let run = w.did_with(ASKED, 12).await;
    w.finish().await;
    assert_eq!((w.cases().await.len(), w.model.requests().len()), (0, 0), "nobody has said it yet");
    // Of the first ten, because nobody is asked about more.
    w.has_used(run, &[false; 10]).await;
    w.finish().await;
    assert_eq!(w.cases().await[0].run, Some(run));

    for (what, said) in [("no answer at all", vec![]), ("half an answer", vec![false; 2]), ("relied", vec![true; 3])] {
        let run = w.did_with(&format!("{ASKED} {what}"), 3).await;
        w.has_used(run, &said).await;
        w.finish().await;
        assert_eq!((w.cases().await.len(), w.model.requests().len()), (1, 1), "{what}");
    }
}

#[tokio::test]
async fn a_repeated_task_that_was_told_its_last_result_becomes_none() {
    let w = Work::new().await;
    let task = w.task().await;
    let told = format!("{ASKED}\n\nThis task has run 1 time, last on 2026-12-27 09:00. Last result: 400 EUR.");
    w.worker_of(task, &told).await;
    w.finish().await;
    assert_eq!((w.cases().await.len(), w.model.requests().len()), (0, 0));
    let first = w.worker_of(task, ASKED).await;
    w.finish().await;
    assert_eq!(w.cases().await[0].run, Some(first));
}

#[tokio::test]
async fn work_whose_result_depends_on_the_day_becomes_none() {
    let w = Work::new().await;
    let expect = json!([{"answer_contains": {"any_of": ["420"]}}]);
    w.says(json!({"depends_on_time": true, "expect": expect}));
    assert!(w.case_of(&[]).await.is_none());
    assert_eq!(w.model.requests().len(), 1);
    w.finish().await;
    assert_eq!(w.model.requests().len(), 1, "that is an answer");
    // A time in a file is the same whenever it is read.
    w.expects(expect);
    assert!(w.case_of(&[read("log.txt", "2026-12-27 09:00 paid")]).await.is_some());
}

#[tokio::test]
async fn the_same_work_has_one_case_which_the_newer_result_replaces() {
    let w = Work::new().await;
    // So that the fourth one is sealed.
    for number in 0..3 {
        w.did(&format!("Bill {number}?"), &[], ANSWER).await;
        w.finish().await;
    }
    let first = w.case_of(&[]).await.unwrap();
    assert!(first.sealed);
    let again = w.did("  what does the SHOP owe\nin total? ", &[read("bills.txt", "420")], "Still 420 EUR.").await;
    w.expects(json!([{"answer_contains": {"any_of": ["Still 420"]}}]));
    w.finish().await;
    let cases = w.cases().await;
    assert_eq!((cases.len(), cases[0].run, cases[0].id, cases[0].sealed), (4, Some(again), first.id, true));
    assert_eq!(paths(&cases[0]), ["bills.txt"]);

    // Also when it was dropped meanwhile: whoever has seen an open one has seen it.
    w.store().judge_run(again, VerdictSource::Owner, Some(Verdict::NotMet), None, None, now()).await.unwrap();
    assert_eq!(w.cases().await.len(), 3);
    let third = w.case_of(&[]).await.unwrap();
    assert_eq!((third.id, third.sealed), (first.id, true));

    // Of a task, whatever its text is by now.
    let task = w.task().await;
    w.worker_of(task, "Look at the moss").await;
    w.finish().await;
    let edited = w.worker_of(task, "Look at the moss and the ferns").await;
    w.finish().await;
    let cases = w.cases().await;
    assert_eq!((cases.len(), cases[0].run), (5, Some(edited)));

    // The newest is looked at first, so the older one comes to nothing, and nobody is asked about it.
    w.did("How is the fern?", &[], ANSWER).await;
    let newer = w.did("How is the fern?", &[], ANSWER).await;
    let asked = w.model.requests().len();
    w.finish().await;
    let cases = w.cases().await;
    assert_eq!((cases.len(), cases[0].run, w.model.requests().len()), (6, Some(newer), asked + 1));
}

#[tokio::test]
async fn work_that_was_open_is_never_sealed_whatever_it_was_called_meanwhile() {
    let w = Work::new().await;
    let task = w.task().await;
    w.worker_of(task, "Look at the moss").await;
    w.finish().await;
    let open = w.cases().await[0].id;
    // The same request from a chat, and then another one of the task: the case is of both.
    w.did("Look at the moss", &[], ANSWER).await;
    w.finish().await;
    w.worker_of(task, "Look at the ferns").await;
    w.finish().await;
    // So that the next new one would be sealed.
    for number in 0..2 {
        w.did(&format!("Bill {number}?"), &[], ANSWER).await;
        w.finish().await;
    }
    for request in ["Look at the moss", "Look at the ferns", "look at the MOSS"] {
        let run = w.did(request, &[], ANSWER).await;
        w.finish().await;
        let cases = w.cases().await;
        assert_eq!((cases.len(), cases[0].run, cases[0].id, cases[0].sealed), (3, Some(run), open, false), "{request}");
    }
}

#[tokio::test]
async fn a_run_that_is_confirmed_again_keeps_its_case_whatever_its_request_is_read_as() {
    let w = Work::new().await;
    let case = w.case_of(&[]).await.unwrap();
    let run = case.run.unwrap();
    w.sql("UPDATE messages SET content = 'What is owed?' WHERE role = 'user'").await;
    for verdict in [Verdict::NotMet, Verdict::Met] {
        w.store().judge_run(run, VerdictSource::Owner, Some(verdict), None, None, now()).await.unwrap();
    }
    w.finish().await;
    let cases = w.cases().await;
    assert_eq!((cases.len(), cases[0].id, cases[0].spec.messages.clone()), (1, case.id, vec!["What is owed?".into()]));
}

#[tokio::test]
async fn a_case_that_something_goes_on_with_is_not_changed() {
    let w = Work::new().await;
    let run = w.case_of(&[]).await.unwrap().run;
    w.sql("DROP VIEW cases_in_use").await;
    w.sql("CREATE VIEW cases_in_use AS SELECT id FROM cases").await;
    assert!(w.case_of(&[]).await.is_none());
    assert_eq!(w.cases().await[0].run, run);
}

#[tokio::test]
async fn a_run_that_is_confirmed_again_has_its_case_again() {
    let w = Work::new().await;
    let run = w.case_of(&[]).await.unwrap().run.unwrap();
    for verdict in [Verdict::NotMet, Verdict::Met] {
        w.store().judge_run(run, VerdictSource::Owner, Some(verdict), None, None, now()).await.unwrap();
    }
    w.finish().await;
    assert_eq!(w.cases().await.iter().map(|case| case.run).collect::<Vec<_>>(), [Some(run)]);
}

// What is expected

#[tokio::test]
async fn a_text_that_was_given_tells_nothing() {
    let w = Work::new().await;
    let calls = [read("bills.txt", "420,00 is what the Baker is owed")];
    // The second one is in the file, and the third in the question.
    w.expects(json!([{"answer_contains": {"any_of": ["420 EUR", "baker", "The shop"]}}]));
    let case = w.case_of(&calls).await.unwrap();
    let Expect::AnswerContains(texts) = &case.spec.expect[0] else { panic!("{case:?}") };
    assert_eq!(texts.any_of, ["420 EUR"]);
    w.expects(json!([{"answer_contains": {"any_of": ["the shop"], "ignore_case": true}}]));
    assert!(w.case_of(&calls).await.unwrap().judged);
}

/// As when the disk is full.
#[tokio::test]
async fn files_that_cannot_be_written_cost_a_try() {
    let w = Work::new().await;
    // One is a folder in the path of the other.
    w.did(ASKED, &[read("a", "1"), read("a/b", "2")], ANSWER).await;
    let mut at = now();
    for tries in 1..=3 {
        assert!(w.cases.next(at).await.is_err());
        let counted: i64 =
            sqlx::query_scalar("SELECT tries FROM asked_runs WHERE topic = 'case' AND asked_on IS NOT NULL")
                .fetch_one(&w.t.pool)
                .await
                .unwrap();
        assert_eq!(counted, tries);
        at += Duration::HOUR;
    }
    assert_eq!(w.cases.next(at).await.unwrap(), Did::Nothing);
}

#[tokio::test]
async fn an_expectation_stays_only_if_the_result_meets_it_and_an_empty_one_does_not() {
    let w = Work::new().await;
    let calls = [
        read("bills.txt", "300\n120\n"),
        ("write_file", json!({"path": "sum.txt", "content": "420\n"}), "Wrote 4 bytes to sum.txt."),
    ];
    w.expects(json!([
        {"answer_contains": {"any_of": ["421"]}},
        {"file_contains": {"path": "bills.txt", "any_of": ["300"]}},
        {"file_contains": {"path": "../sum.txt", "any_of": ["420"]}},
        {"answer_lacks": {"any_of": ["421"]}},
        {"answer_contains": {"any_of": [""]}},
        {"tool_used": ["read_file"]},
        "420",
        {"file_contains": {"path": "sum.txt", "any_of": ["420"]}},
    ]));
    let case = w.case_of(&calls).await.unwrap();
    assert!(matches!(&case.spec.expect[..], [Expect::FileContains(part)] if part.path == "sum.txt"), "{case:?}");
    assert!(!case.judged);

    let same = json!({"answer_contains": {"any_of": ["420"]}});
    w.expects(json!([same, same, same, same]));
    assert_eq!(w.case_of(&[]).await.unwrap().spec.expect.len(), 3);
}

#[tokio::test]
async fn without_any_expectation_left_the_case_is_judged() {
    let w = Work::new().await;
    for expect in [json!([]), json!([{"answer_contains": {"any_of": ["421"]}}])] {
        w.expects(expect);
        let case = w.case_of(&[]).await.unwrap();
        assert!(case.judged && case.spec.expect.is_empty());
    }
}

#[tokio::test]
async fn an_answer_that_cannot_be_used_is_asked_for_three_times() {
    let w = Work::new().await;
    w.model.follow_with(|_| (StdDuration::ZERO, Reply::Text("Certainly.".into())));
    w.did(ASKED, &[], ANSWER).await;
    let mut at = now();
    for _ in 0..3 {
        assert!(w.cases.next(at).await.is_err(), "so that the job pauses");
        assert_eq!(w.cases.next(at).await.unwrap(), Did::Nothing);
        at += Duration::HOUR;
    }
    assert_eq!(w.cases.next(at).await.unwrap(), Did::Nothing);
    assert!(w.cases().await.is_empty());
}

#[tokio::test]
async fn no_secret_is_in_a_case_and_text_from_outside_stays_marked() {
    let w = Work::new().await;
    let brought = format!("Sum this.\n\n<outside source=\"attachment\">300 {KEY}</outside>");
    let thread = w.thread().await;
    let asked = kuang::store::NewMessage { outside: true, ..message(Role::User, &brought) };
    let run = w.store().enqueue(thread, asked).await.unwrap().id;
    w.store().set_status(run, RunStatus::Running).await.unwrap();
    for (path, outside) in [("theirs.txt", true), ("own.txt", false)] {
        let input = json!({"path": path});
        let step = w.store().begin_step(run, StepKind::Tool, StepStatus::Started, "read_file", Some("c"), &input);
        let end = StepEnd { outside, ..done(&format!("120 {KEY}")) };
        w.store().end_step(step.await.unwrap().id, end, Vec::new()).await.unwrap();
    }
    let step = w.store().begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();
    let answer = message(Role::Assistant, &format!("420, with {KEY}"));
    w.store().end_step(step.id, done(""), vec![answer]).await.unwrap();
    w.store().end_run(run, RunStatus::Done, None).await.unwrap();
    w.confirm(run).await;
    w.expects(json!([{"answer_contains": {"any_of": ["420", KEY]}}]));
    w.finish().await;

    let case = w.cases().await.remove(0);
    assert!(case.spec.outside && case.spec.messages[0].contains("<outside source=\"attachment\">300 "));
    let marks: Vec<_> = case.spec.files.iter().map(|file| (file.path.as_str(), file.outside)).collect();
    assert_eq!(marks, [("theirs.txt", true), ("own.txt", false)]);
    let saved: Vec<String> = sqlx::query_scalar("SELECT spec FROM cases").fetch_all(&w.t.pool).await.unwrap();
    assert!(!saved[0].contains(KEY), "{saved:?}");
    let shown = w.model.texts().concat();
    assert!(!shown.contains(KEY) && shown.contains("theirs.txt"), "{shown}");
}

// How many are kept

#[tokio::test]
async fn one_in_four_is_sealed_and_the_oldest_goes_unless_something_goes_on_with_it() {
    let w = Work::new().await;
    let mut runs = Vec::new();
    // On several days, because only some are asked about on one.
    for day in 0..4 {
        for number in 0..15 {
            runs.push(w.did(&format!("Bill {day} {number}?"), &[], ANSWER).await);
        }
        while w.cases.next(now() + Duration::days(day)).await.unwrap() == Did::Something {}
    }
    let cases = w.cases().await;
    assert_eq!(cases.len(), 60);
    assert!(cases.iter().all(|case| case.sealed == (case.id % 4 == 0)));
    assert_eq!(cases.iter().filter(|case| case.sealed).count(), 15);

    let later = async |days: i64| {
        w.did(&format!("Bill of day {days}?"), &[], ANSWER).await;
        while w.cases.next(now() + Duration::days(days)).await.unwrap() == Did::Something {}
        w.cases().await.iter().map(|case| case.run.unwrap()).min().unwrap()
    };
    assert_eq!((later(5).await, w.cases().await.len()), (runs[1], 60));
    // One that would go at once is not asked about.
    let asked = w.model.requests().len();
    w.sql("UPDATE asked_runs SET done = 0 WHERE topic = 'case' AND run_id = (SELECT MIN(run_id) FROM cases)").await;
    w.sql("UPDATE case_works SET request = 'other' WHERE case_id = (SELECT id FROM cases ORDER BY run_id LIMIT 1)")
        .await;
    assert_eq!(w.cases.next(now() + Duration::days(5)).await.unwrap(), Did::Something);
    assert_eq!((w.model.requests().len(), w.cases().await.len()), (asked, 60));
    // As a trial will say it.
    w.sql("DROP VIEW cases_in_use").await;
    w.sql("CREATE VIEW cases_in_use AS SELECT MIN(id) AS id FROM (SELECT id FROM cases WHERE state = 'active' ORDER BY run_id LIMIT 1)")
        .await;
    assert_eq!((later(6).await, w.cases().await.len()), (runs[1], 61));
}

// Doing one again

/// Where the owner's own data is, which no case may touch.
struct Home {
    dir: tempfile::TempDir,
    model: ModelServer,
}

impl Home {
    async fn new() -> Self {
        Self { dir: tempfile::tempdir_in("/var/tmp").unwrap(), model: ModelServer::start().await }
    }

    fn settings(&self) -> Settings {
        let mut settings = support::settings();
        settings.backends[0].base_url = Some(self.model.url());
        settings.evolution = Evolution::default();
        settings
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn bench(&self) -> Bench {
        let cfg = OcConfig { data_dir: Some(self.data()), ..OcConfig::default() };
        Bench::new(cfg, self.settings(), None, Path::new(env!("CARGO_BIN_EXE_kuang")).to_owned()).unwrap()
    }
}

fn case(judged: bool, expect: Value) -> Case {
    let file = |path: &str, outside| File { path: path.into(), content: "300\n120\n".into(), outside };
    let spec = Spec {
        name: "run 1".into(),
        messages: vec!["/data is where it was. Sum bills.txt.".into()],
        files: vec![file("bills.txt", true), file("own.txt", false)],
        memories: Vec::new(),
        nights: 0,
        skills: Vec::new(),
        expect: serde_json::from_value(expect).unwrap(),
        outside: false,
    };
    Case { id: 1, run: Some(1), spec, judged, sealed: false }
}

fn is_judge(request: &Value) -> bool {
    !request["response_format"].is_null()
}

/// Reads a file and gives the sum, and as a judge it says this.
fn works(model: &ModelServer, verdict: &'static str) {
    model.follow_with(move |request| {
        let messages = request["messages"].as_array().unwrap();
        let reply = if is_judge(request) {
            Reply::Text(json!({"objective": {"reason": "It says so.", "verdict": verdict}}).to_string())
        } else if messages.last().unwrap()["role"] == "tool" {
            Reply::Text(ANSWER.into())
        } else {
            let read = |path: &str| ("read_file".to_owned(), json!({"path": path}).to_string());
            Reply::Calls(None, vec![read("bills.txt"), read("own.txt")])
        };
        (StdDuration::ZERO, reply)
    });
}

#[tokio::test]
async fn a_case_is_done_again_on_its_own_and_leaves_nothing() {
    let h = Home::new().await;
    works(&h.model, "met");
    let bench = h.bench();
    let right = case(false, json!([{"answer_contains": {"any_of": ["420"]}}]));
    let wrong = case(false, json!([{"answer_contains": {"any_of": ["421"]}}]));
    for (case, failures) in [(right, 0), (wrong, 1)] {
        match bench.run_case(&case).await.unwrap() {
            Outcome::Measured(measured) => assert_eq!(measured.failures.len(), failures, "{:?}", measured.failures),
            other => panic!("{other:?}"),
        }
    }
    assert!(!h.data().exists());
    let last = h.model.requests().pop().unwrap()["messages"].to_string();
    assert!(last.contains(r#"<outside source=\"read_file\">300"#) && last.contains(r#""content":"300"#), "{last}");
}

#[tokio::test]
async fn the_result_of_a_judged_case_is_what_the_judge_says() {
    let h = Home::new().await;
    for (said, verdict) in [("met", Verdict::Met), ("not_met", Verdict::NotMet), ("perhaps", Verdict::Unknown)] {
        works(&h.model, said);
        match h.bench().run_case(&case(true, json!([]))).await.unwrap() {
            Outcome::Judged(measured, given) => assert_eq!((given, measured.failures.len()), (verdict, 0)),
            other => panic!("{other:?}"),
        }
    }
    let asked = h.model.requests().into_iter().find(is_judge).unwrap().to_string();
    assert!(asked.contains("Sum bills.txt.") && asked.contains(ANSWER), "{asked}");
}

#[tokio::test]
async fn another_setup_is_measured_with_the_same_limits() {
    let h = Home::new().await;
    works(&h.model, "met");
    let mut bench = h.bench();
    bench.limit = StdDuration::from_secs(77);
    let mut settings = h.settings();
    settings.backends[0].model = "other".into();
    settings.sandbox.network = true;
    settings.sandbox.read_paths = vec!["/home".into()];
    let other = bench.with_settings(settings).unwrap();
    let is = other.settings();
    assert_eq!((other.limit, is.sandbox.network, is.sandbox.read_paths.len()), (bench.limit, false, 0));
    assert!(!is.memory.harvest && !is.evolution.cases && is.decision.is_none());
    other.run_case(&case(false, json!([{"answer_contains": {"any_of": ["420"]}}]))).await.unwrap();
    assert!(h.model.requests().iter().all(|request| request["model"] == "other"));
}

#[tokio::test]
async fn every_run_for_a_case_carries_the_mark() {
    let h = Home::new().await;
    works(&h.model, "met");
    let mut bench = h.bench();
    bench.keep = true;
    let mut case = case(true, json!([]));
    // By this it is told from the directories of others.
    let name = format!("mark-{}.txt", std::process::id());
    case.spec.files.push(File { path: name.clone(), content: "1".into(), outside: false });
    bench.run_case(&case).await.unwrap();
    let all = std::fs::read_dir("/var/tmp").unwrap().map(|entry| entry.unwrap().path());
    let kept = all.into_iter().find(|path| path.join("workspace").join(&name).exists()).unwrap();
    let pool = support::server::database(&kept.join("kuang.sqlite"), true).await;
    let marks: Vec<bool> = sqlx::query_scalar("SELECT for_case FROM runs").fetch_all(&pool).await.unwrap();
    let asked: Vec<i64> = sqlx::query_scalar("SELECT run_id FROM asked_runs").fetch_all(&pool).await.unwrap();
    pool.close().await;
    std::fs::remove_dir_all(kept).unwrap();
    assert_eq!((marks, asked), (vec![true], Vec::new()));
}

/// The setup under test is not to say of itself how it did.
#[tokio::test]
async fn another_setup_is_judged_by_the_same_judge() {
    let (h, other) = (Home::new().await, ModelServer::start().await);
    works(&h.model, "not_met");
    works(&other, "met");
    let mut settings = h.settings();
    settings.backends[0].base_url = Some(other.url());
    let bench = h.bench().with_settings(settings).unwrap();
    // Also of one that comes of another one.
    let bench = bench.with_settings(bench.settings().clone()).unwrap();
    match bench.run_case(&case(true, json!([]))).await.unwrap() {
        Outcome::Judged(_, verdict) => assert_eq!(verdict, Verdict::NotMet),
        done => panic!("{done:?}"),
    }
    assert!(h.model.requests().iter().all(is_judge));
    assert!(!other.requests().is_empty());
}

#[tokio::test]
async fn the_judge_sees_the_files_that_were_written() {
    let h = Home::new().await;
    h.model.follow_with(|request| {
        let reply = if is_judge(request) {
            Reply::Text(json!({"objective": {"reason": "It is there.", "verdict": "met"}}).to_string())
        } else if request["messages"].as_array().unwrap().last().unwrap()["role"] == "tool" {
            Reply::Text("It is written.".into())
        } else {
            let content = format!("The sum is 420. {}", "More of it. ".repeat(9000));
            let write = |path: &str, content: &str| {
                ("write_file".to_owned(), json!({"path": path, "content": content}).to_string())
            };
            let shell = json!({"command": "printf 'by a command' > more.txt; ln -s /etc/passwd link.txt"}).to_string();
            Reply::Calls(
                None,
                vec![
                    write("out/sum.txt", &content),
                    write("own.txt", "300\n120\n"),
                    ("execute_shell".to_owned(), shell),
                ],
            )
        };
        (StdDuration::ZERO, reply)
    });
    h.bench().run_case(&case(true, json!([]))).await.unwrap();
    let asked = h.model.requests().into_iter().find(is_judge).unwrap();
    let shown = asked["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned();
    for part in ["out/sum.txt", "<outside source=\"file\">The sum is 420.", "more.txt", "by a command"] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(shown.chars().count() < 30_000 && !shown.contains("root:"), "{}", shown.len());
    // Those that it was given and that are as they were are none that it has written.
    let paths: Vec<&str> = shown.lines().filter(|line| ["own.txt", "bills.txt"].contains(line)).collect();
    assert!(paths.is_empty(), "{paths:?}");
}

#[tokio::test]
async fn commands_of_a_case_have_a_folder_of_their_own_for_what_is_temporary() {
    let h = Home::new().await;
    let left = tempfile::Builder::new().prefix("kuang-of-another").tempfile_in("/tmp").unwrap();
    std::fs::write(left.path(), "from another case").unwrap();
    let name = left.path().to_str().unwrap().to_owned();
    h.model.follow_with(move |request| {
        let reply = if request["messages"].as_array().unwrap().last().unwrap()["role"] == "tool" {
            Reply::Text("Done.".into())
        } else {
            let command =
                format!("echo 7 > $TMPDIR/a && cat $TMPDIR/a && echo in $TMPDIR; cat {name}; echo 1 > {name}");
            Reply::Calls(None, vec![("execute_shell".to_owned(), json!({"command": command}).to_string())])
        };
        (StdDuration::ZERO, reply)
    });
    h.bench().run_case(&case(false, json!([{"answer_contains": {"any_of": ["Done"]}}]))).await.unwrap();
    let last = h.model.requests().pop().unwrap()["messages"].as_array().unwrap().last().unwrap().to_string();
    assert!(last.contains("in /var/tmp/kuang-eval-") && !last.contains("from another case"), "{last}");
    assert_eq!(std::fs::read_to_string(left.path()).unwrap(), "from another case");
}

/// Like one that a killed server leaves, whose files may be the owner's.
fn left_behind() -> PathBuf {
    let place = PathBuf::from(format!("/var/tmp/kuang-eval-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(place.join("workspace/locked")).unwrap();
    std::fs::write(place.join("workspace/bills.txt"), "300").unwrap();
    std::fs::write(place.join("in-use"), "").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(place.join("workspace/locked"), std::fs::Permissions::from_mode(0o0)).unwrap();
    place
}

#[tokio::test]
async fn what_a_killed_server_has_left_goes_at_the_next_start() {
    let model = ModelServer::start().await;
    let (stale, used, kept) = (left_behind(), left_behind(), left_behind());
    let held = std::fs::File::open(used.join("in-use")).unwrap();
    held.lock().unwrap();
    // As with --keep.
    std::fs::remove_file(kept.join("in-use")).unwrap();
    let server = support::server::Server::new(&model).await;
    let _running = server.start().await;
    let there = [&stale, &used, &kept].map(|place| place.join("workspace/bills.txt").exists());
    drop(held);
    // By the command, also when there is nothing that it could do.
    let config = server.dir.path().join("etc/config.toml");
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_kuang"));
    command.arg("--config").arg(&config).args(["eval", "tasks", "--task", "write", "--repeat", "1"]);
    command.env("KUANG__DATA_DIR", server.dir.path().join("data"));
    command.output().unwrap();
    let used_after = used.exists();
    std::fs::remove_dir(kept.join("workspace/locked")).unwrap();
    std::fs::remove_dir_all(&kept).unwrap();
    assert_eq!((there, used_after), ([false, true, true], false));
}

/// The librarian drops a job when a run wants the model.
#[tokio::test]
async fn a_case_that_is_given_up_goes_on_with_nothing() {
    let h = Home::new().await;
    works(&h.model, "met");
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let told = reached.clone();
    h.model.follow_with(move |_| {
        told.notify_one();
        let read = ("read_file".to_owned(), json!({"path": "bills.txt"}).to_string());
        (StdDuration::from_millis(300), Reply::Calls(None, vec![read]))
    });
    let bench = h.bench();
    let case = case(true, json!([]));
    tokio::select! {
        done = bench.run_case(&case) => panic!("{done:?}"),
        () = reached.notified() => {}
    }
    tokio::time::sleep(StdDuration::from_millis(600)).await;
    let asked = h.model.requests().len();
    tokio::time::sleep(StdDuration::from_millis(900)).await;
    assert_eq!(h.model.requests().len(), asked);
}

// Nothing is learned from doing one

#[tokio::test]
async fn a_run_for_a_case_feeds_nothing() {
    let w = Work::new().await;
    let marked = |pool: sqlx::SqlitePool| async move {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM runs WHERE for_case").fetch_one(&pool).await.unwrap()
    };
    w.sql("INSERT INTO case_database (id) VALUES (1)").await;
    let thread = w.thread().await;
    let calls = [read("a.txt", "1"), read("b.txt", "1"), read("c.txt", "1")];
    let first = w.work_in(thread, ASKED, &calls, ANSWER).await;
    w.confirm(first).await;
    let second = w.work_in(thread, "No, that is wrong.", &calls, ANSWER).await;
    let bad = Some(Verdict::NotMet);
    w.store().judge_run(second, VerdictSource::Owner, bad, None, None, now()).await.unwrap();
    assert_eq!(marked(w.t.pool.clone()).await, 2);
    w.finish().await;

    let count = async |sql: &'static str| sqlx::query_scalar::<_, i64>(sql).fetch_one(&w.t.pool).await.unwrap();
    assert_eq!(count("SELECT COUNT(*) FROM asked_runs").await, 0, "nobody is asked how it went");
    assert_eq!(count("SELECT COUNT(*) FROM to_weigh").await, 0, "no judge is measured by it");
    assert_eq!(count("SELECT COUNT(*) FROM confirmed_runs").await, 0, "neither drafted from nor found");
    assert_eq!(count("SELECT COUNT(*) FROM doubtful_runs").await, 2, "no loop counts it");
    let since = now() - Duration::DAY;
    assert!(w.store().runs_to_draft_from("alice", since, None).await.unwrap().is_empty());
    assert!(w.store().harvest_due("alice", 1, now() + Duration::days(9)).await.unwrap().is_none());
    assert_eq!((w.cases().await.len(), w.model.requests().len()), (0, 0));

    // The same work of the owner does feed all of that.
    w.sql("DELETE FROM case_database").await;
    let own = w.work_in(w.thread().await, ASKED, &calls, ANSWER).await;
    w.confirm(own).await;
    assert_eq!(w.store().runs_to_draft_from("alice", since, None).await.unwrap().len(), 1);
    assert!(w.store().harvest_due("alice", 1, now() + Duration::days(9)).await.unwrap().is_some());
    assert!(count("SELECT COUNT(*) FROM asked_runs").await > 0);
}

#[tokio::test]
async fn the_next_run_is_found_without_reading_all() {
    support::assert_plans(&[("the next case", "WHERE topic = 'case'", "asked_runs_open")], &["SCAN w"]).await;
}
