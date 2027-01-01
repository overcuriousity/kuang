//! Who has said how a run went, and whose word counts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::path::Path;

use kuang::Error;
use kuang::store::{
    CheckAnswer, CheckFilter, Judged, NewCheck, NewMessage, Origin, Question, Role, RunStatus, StepEnd, StepKind,
    StepStatus, Usage, Verdict, VerdictSource,
};
use serde_json::json;
use support::{TestStore, store, worker_run};
use time::OffsetDateTime;
use time::macros::datetime;

const NOW: OffsetDateTime = datetime!(2027-01-04 10:00 UTC);
/// The highest first.
const SOURCES: [VerdictSource; 4] =
    [VerdictSource::Owner, VerdictSource::Code, VerdictSource::FollowUp, VerdictSource::Model];

type Row = (String, String, Option<String>, Option<i64>);

fn message(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

fn done() -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: "ok".into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: std::time::Duration::ZERO,
    }
}

/// The thread and its run, which has answered.
async fn answered(t: &TestStore) -> (i64, i64) {
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap().id;
    let run = t.store.enqueue(thread, message(Role::User, "go")).await.unwrap().id;
    sqlx::query("UPDATE runs SET status = 'running' WHERE id = ?").bind(run).execute(&t.pool).await.unwrap();
    answer(t, run).await;
    (thread, run)
}

async fn answer(t: &TestStore, run: i64) -> i64 {
    let step = t.store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();
    let ids = t.store.end_step_with_ids(step.id, done(), vec![message(Role::Assistant, "Done.")]).await.unwrap();
    ids.unwrap()[0]
}

async fn finished(t: &TestStore) -> (i64, i64) {
    let (thread, run) = answered(t).await;
    assert!(t.store.end_run(run, RunStatus::Done, None).await.unwrap());
    (thread, run)
}

/// One of the objective, by a decision model if it is named.
async fn check(t: &TestStore, run: i64, answer: CheckAnswer, decision_model: Option<&str>, corrects: bool) {
    check_by(t, run, answer, Some("m"), decision_model, corrects).await;
}

/// With this model behind the backend `local`.
async fn check_by(
    t: &TestStore,
    run: i64,
    answer: CheckAnswer,
    model: Option<&str>,
    decision_model: Option<&str>,
    corrects: bool,
) {
    let message = self::answer(t, run).await;
    let input = json!({ "message": message });
    let step = t.store.begin_step(run, StepKind::Check, StepStatus::Started, "answer", None, &input).await.unwrap();
    let judge = if decision_model.is_some() { Judged::Decision } else { Judged::Language };
    let check = NewCheck {
        question: Question::Objective,
        wording: "abc123".into(),
        evidence: "Done.".into(),
        answer,
        judge: (answer != CheckAnswer::Unknown).then_some(judge),
        backend: Some("local".into()),
        model: model.map(str::to_owned),
        language_answer: decision_model.is_none().then_some(answer),
        reason: None,
        decision_model: decision_model.map(str::to_owned),
        probabilities: None,
    };
    let verdict = match answer {
        CheckAnswer::Met => Verdict::Met,
        CheckAnswer::NotMet => Verdict::NotMet,
        CheckAnswer::Blocked => Verdict::Blocked,
        _ => Verdict::Unknown,
    };
    let correction = corrects.then(|| NewMessage { hidden: true, ..self::message(Role::User, "Look again.") });
    assert!(t.store.end_check(step.id, done(), vec![check], Some((verdict, None)), correction).await.unwrap());
}

/// A worker that is running and has a row of its own.
async fn worker(t: &TestStore) -> i64 {
    let run = worker_run(&t.pool, t.user, "w", "running").await;
    let thread = t.store.run(run).await.unwrap().thread_id;
    let sql = "INSERT INTO workflows (thread_id, status, created_at) VALUES (?, 'open', '')";
    let workflow = sqlx::query(sql).bind(thread).execute(&t.pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds)
               VALUES (?, ?, 1, 'full_worker', 'Dig.', 300)";
    sqlx::query(sql).bind(run).bind(workflow).execute(&t.pool).await.unwrap();
    run
}

/// What counts for the run, with whose word it is.
async fn counts(t: &TestStore, run: i64) -> (Verdict, Option<VerdictSource>) {
    sqlx::query_as("SELECT verdict, verdict_source FROM runs WHERE id = ?").bind(run).fetch_one(&t.pool).await.unwrap()
}

async fn rows(t: &TestStore, run: i64) -> Vec<Row> {
    let sql = "SELECT source, verdict, judge, message_id FROM verdicts WHERE run_id = ? ORDER BY source";
    sqlx::query_as(sql).bind(run).fetch_all(&t.pool).await.unwrap()
}

async fn fired(t: &TestStore) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM runs_to_index").fetch_one(&t.pool).await.unwrap()
}

fn row(source: &str, verdict: &str, judge: Option<&str>) -> Row {
    (source.into(), verdict.into(), judge.map(str::to_owned), None)
}

#[tokio::test]
async fn of_each_two_sources_the_higher_one_counts_in_both_orders() {
    let t = store().await;
    let (_, run) = finished(&t).await;
    for (place, higher) in SOURCES.into_iter().enumerate() {
        for lower in SOURCES.into_iter().skip(place + 1) {
            for (above, below) in [(Verdict::Met, Verdict::NotMet), (Verdict::Blocked, Verdict::Met)] {
                for order in [[(higher, above), (lower, below)], [(lower, below), (higher, above)]] {
                    let mut last = Verdict::Unknown;
                    for (source, verdict) in order {
                        last = t.store.judge_run(run, source, Some(verdict), None, None, NOW).await.unwrap();
                    }
                    assert_eq!(last, above, "{order:?}");
                    assert_eq!(counts(&t, run).await, (above, Some(higher)), "{order:?}");
                    assert_eq!(t.store.judge_run(run, higher, None, None, None, NOW).await.unwrap(), below);
                    assert_eq!(counts(&t, run).await, (below, Some(lower)), "{order:?}");
                    assert_eq!(t.store.judge_run(run, lower, None, None, None, NOW).await.unwrap(), Verdict::Unknown);
                    assert_eq!(counts(&t, run).await, (Verdict::Unknown, None), "{order:?}");
                }
            }
        }
    }
}

#[tokio::test]
async fn without_the_word_of_the_owner_the_next_one_counts() {
    let t = store().await;
    let (_, run) = finished(&t).await;
    let given = [Verdict::Met, Verdict::NotMet, Verdict::Blocked, Verdict::Met];
    for (source, verdict) in SOURCES.into_iter().zip(given).rev() {
        t.store.judge_run(run, source, Some(verdict), None, None, NOW).await.unwrap();
    }
    for (place, source) in SOURCES.into_iter().enumerate() {
        assert_eq!(counts(&t, run).await, (given[place], Some(source)));
        t.store.judge_run(run, source, None, None, None, NOW).await.unwrap();
    }
    assert_eq!(counts(&t, run).await, (Verdict::Unknown, None));
}

#[tokio::test]
async fn a_source_that_judges_again_replaces_what_it_said() {
    let t = store().await;
    let (_, run) = finished(&t).await;
    let first: i64 = sqlx::query_scalar("SELECT MIN(id) FROM messages").fetch_one(&t.pool).await.unwrap();
    let follow_up = VerdictSource::FollowUp;
    t.store.judge_run(run, follow_up, Some(Verdict::Met), Some("m w1"), None, NOW).await.unwrap();
    t.store.judge_run(run, follow_up, Some(Verdict::NotMet), Some("m w2"), Some(first), NOW).await.unwrap();
    assert_eq!(rows(&t, run).await, [("follow_up".into(), "not_met".into(), Some("m w2".into()), Some(first))]);
    // One that does not know has no verdict, and what it said before no longer holds.
    let unknown = t.store.judge_run(run, follow_up, Some(Verdict::Unknown), Some("m w3"), None, NOW).await;
    assert_eq!((unknown.unwrap(), rows(&t, run).await), (Verdict::Unknown, vec![]));
    assert!(t.store.judge_run(999, follow_up, None, None, None, NOW).await.is_err());
}

#[tokio::test]
async fn good_and_bad_are_the_word_of_the_owner() {
    let t = store().await;
    let (thread, run) = finished(&t).await;
    let model = async |verdict| {
        t.store.judge_run(run, VerdictSource::Model, Some(verdict), Some("m w"), None, NOW).await.unwrap()
    };
    model(Verdict::NotMet).await;
    assert_eq!(t.store.rate_last_run(thread, Verdict::Met).await.unwrap(), kuang::store::Rating::Noted);
    assert_eq!(counts(&t, run).await, (Verdict::Met, Some(VerdictSource::Owner)));
    assert_eq!(model(Verdict::Blocked).await, Verdict::Met);
    assert_eq!(t.store.rate_last_run(thread, Verdict::NotMet).await.unwrap(), kuang::store::Rating::Noted);
    assert_eq!(rows(&t, run).await, [row("model", "blocked", Some("m w")), row("owner", "not_met", None)]);
    assert_eq!(counts(&t, run).await, (Verdict::NotMet, Some(VerdictSource::Owner)));
}

#[tokio::test]
async fn a_mark_is_the_word_of_the_owner_beside_that_of_the_judge() {
    let t = store().await;
    let run = worker(&t).await;
    check(&t, run, CheckAnswer::NotMet, None, false).await;
    assert_eq!(rows(&t, run).await, [row("model", "not_met", Some("m abc123"))]);
    assert!(t.store.end_run(run, RunStatus::Done, None).await.unwrap());
    let id = t.store.checks(t.user, &CheckFilter::default(), None, 1).await.unwrap()[0].id;

    assert!(t.store.mark_check(t.user, id, Some(CheckAnswer::Met)).await.unwrap());
    assert_eq!(rows(&t, run).await, [row("model", "not_met", Some("m abc123")), row("owner", "met", None)]);
    assert_eq!(counts(&t, run).await, (Verdict::Met, Some(VerdictSource::Owner)));
    assert!(t.store.mark_check(t.user, id, None).await.unwrap());
    assert_eq!(counts(&t, run).await, (Verdict::NotMet, Some(VerdictSource::Model)));
    assert_eq!(fired(&t).await, 2);
}

#[tokio::test]
async fn the_judge_is_the_model_that_gave_the_answer() {
    let t = store().await;
    let run = worker(&t).await;
    check(&t, run, CheckAnswer::Met, Some("kev-4b"), false).await;
    assert_eq!(rows(&t, run).await, [row("model", "met", Some("kev-4b abc123"))]);
    // A judge without an answer is no source.
    check(&t, run, CheckAnswer::Unknown, None, false).await;
    assert_eq!((rows(&t, run).await, counts(&t, run).await), (vec![], (Verdict::Unknown, None)));
}

#[tokio::test]
async fn another_model_behind_the_same_backend_is_another_judge() {
    let t = store().await;
    let mut judges = Vec::new();
    // Checks from before an update do not say which model it was.
    for model in [Some("qwen"), Some("gemma"), None] {
        let run = worker(&t).await;
        check_by(&t, run, CheckAnswer::Met, model, None, false).await;
        assert!(t.store.end_run(run, RunStatus::Done, None).await.unwrap());
        let id = t.store.checks(t.user, &CheckFilter::default(), None, 1).await.unwrap()[0].id;
        assert!(t.store.mark_check(t.user, id, Some(CheckAnswer::NotMet)).await.unwrap());
        let rows = rows(&t, run).await;
        assert_eq!(rows.len(), 2);
        judges.push(rows[0].2.clone());
    }
    assert_eq!(judges, [Some("qwen abc123".into()), Some("gemma abc123".into()), None]);
}

#[tokio::test]
async fn only_the_owner_judges_a_run_that_has_failed_or_was_cancelled() {
    let t = store().await;
    for status in [RunStatus::Failed, RunStatus::Cancelled] {
        let (_, run) = answered(&t).await;
        assert!(t.store.end_run(run, status, None).await.unwrap());
        for source in &SOURCES[1..] {
            let refused = t.store.judge_run(run, *source, Some(Verdict::Met), None, None, NOW).await;
            assert!(matches!(refused, Err(Error::Impossible)), "{source:?} {status:?}: {refused:?}");
        }
        assert_eq!((rows(&t, run).await, counts(&t, run).await), (vec![], (Verdict::Unknown, None)));
        let owner = t.store.judge_run(run, VerdictSource::Owner, Some(Verdict::NotMet), None, None, NOW).await;
        assert_eq!(owner.unwrap(), Verdict::NotMet);
    }
}

#[tokio::test]
async fn the_reason_of_the_judge_is_shown_only_with_a_verdict_that_agrees_with_it() {
    let t = store().await;
    let run = worker(&t).await;
    let reason = async || -> Option<String> { t.store.worker(run).await.unwrap().unwrap().reason };
    check(&t, run, CheckAnswer::NotMet, None, false).await;
    assert!(t.store.end_run(run, RunStatus::Done, None).await.unwrap());
    sqlx::query("UPDATE workers SET reason = 'No hole.'").execute(&t.pool).await.unwrap();
    assert_eq!(reason().await.as_deref(), Some("No hole."));
    for source in &SOURCES[..3] {
        for verdict in [Verdict::NotMet, Verdict::Met] {
            t.store.judge_run(run, *source, Some(verdict), None, None, NOW).await.unwrap();
            let shown = (verdict == Verdict::NotMet).then_some("No hole.");
            assert_eq!(reason().await.as_deref(), shown, "{source:?} {verdict:?}");
        }
        t.store.judge_run(run, *source, None, None, None, NOW).await.unwrap();
        assert_eq!(reason().await.as_deref(), Some("No hole."), "{source:?}");
    }
    // Why there is no verdict is no word of a judge.
    t.store.judge_run(run, VerdictSource::Model, None, None, None, NOW).await.unwrap();
    assert_eq!(reason().await.as_deref(), Some("No hole."));
}

#[tokio::test]
async fn what_was_said_of_an_answer_that_is_replaced_does_not_come_back() {
    let t = store().await;
    let (thread, run) = answered(&t).await;
    assert_eq!(t.store.rate_last_run(thread, Verdict::Met).await.unwrap(), kuang::store::Rating::Noted);
    assert!(t.store.end_run(run, RunStatus::Failed, None).await.unwrap());
    assert_eq!((rows(&t, run).await, counts(&t, run).await), (vec![], (Verdict::Unknown, None)));
    assert_eq!(fired(&t).await, 0);

    let run = worker(&t).await;
    check(&t, run, CheckAnswer::NotMet, None, true).await;
    // The answer after the correction was not checked.
    answer(&t, run).await;
    assert!(t.store.end_run(run, RunStatus::Done, None).await.unwrap());
    assert_eq!((rows(&t, run).await, counts(&t, run).await), (vec![], (Verdict::Unknown, None)));
}

#[tokio::test]
async fn a_run_is_noted_once_for_each_change_of_what_counts() {
    let t = store().await;
    let (_, run) = finished(&t).await;
    let judge = async |source, verdict| t.store.judge_run(run, source, verdict, None, None, NOW).await.unwrap();
    use VerdictSource::{Code, Model, Owner};
    for (source, verdict, expected) in [
        (Model, Some(Verdict::Met), 1),
        (Model, Some(Verdict::Met), 1),
        // The word of a judge may not count, and that of the owner does.
        (Owner, Some(Verdict::Met), 2),
        (Model, Some(Verdict::NotMet), 2),
        (Owner, None, 3),
        (Code, Some(Verdict::Blocked), 3),
        (Owner, Some(Verdict::Met), 4),
        (Code, None, 4),
    ] {
        judge(source, verdict).await;
        assert_eq!(fired(&t).await, expected, "{source:?} {verdict:?}");
    }
    // It was confirmed for an answer that is not its result, so it never was a confirmed run.
    let run = worker(&t).await;
    check(&t, run, CheckAnswer::Met, None, false).await;
    answer(&t, run).await;
    assert!(t.store.end_run(run, RunStatus::Done, None).await.unwrap());
    assert_eq!((counts(&t, run).await, fired(&t).await), ((Verdict::Unknown, None), 4));
}

/// How many statements in this source set the verdict of a run, whatever their case, alias or line breaks.
fn sets_of_the_verdict(source: &str) -> usize {
    let text =
        source.to_lowercase().replace("\"runs\"", "runs").replace("\\n", " ").replace(['\\', '`', '[', ']'], " ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ").replace("main.runs", "runs");
    let sets = |rest: &&str| {
        // To the end of the literal, because a query in one of the values can have a `where` of its own.
        let statement = rest.split('"').next().unwrap_or_default();
        let words: Vec<&str> = statement.split(' ').collect();
        let table = if words[0] == "or" { 2 } else { 0 };
        let is_of_runs = words.get(table) == Some(&"runs");
        let set = words.iter().take(table + 4).position(|word| *word == "set");
        let Some(set) = set.filter(|_| is_of_runs) else { return false };
        let assigned = words[set + 1..].join(" ").replace(['=', '(', ')', ','], " , ");
        let assigned: Vec<&str> = assigned.split_whitespace().collect();
        assigned.first() == Some(&"verdict")
            || assigned.windows(3).any(|w| w[0] == "," && w[1] == "verdict" && w[2] == ",")
    };
    text.split("update ").skip(1).filter(sets).count()
}

/// The files with such statements, once for each.
fn writers(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            writers(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            let count = sets_of_the_verdict(&std::fs::read_to_string(&path).unwrap());
            found.extend(std::iter::repeat_n(path.display().to_string(), count));
        }
    }
}

#[test]
fn only_one_place_writes_the_verdict_of_a_run() {
    for (source, expected) in [
        (r#""UPDATE runs SET verdict = 'met' WHERE id = ?""#, 1),
        (r#""update runs set verdict='met'""#, 1),
        (r#""UPDATE runs AS r SET verdict = ? WHERE r.id = ?""#, 1),
        (r#""UPDATE runs r\n   SET error = NULL,\n verdict = ?""#, 1),
        (r#""UPDATE OR IGNORE runs SET verdict = ?""#, 1),
        (r##"r#"UPDATE "runs" SET (error, verdict) = (?, ?)"#"##, 1),
        (r#""UPDATE runs SET error = (SELECT error FROM runs WHERE id = 1), verdict = ?""#, 1),
        (r#""UPDATE runs SET error = NULL WHERE verdict = 'met'""#, 0),
        (r#""UPDATE verdicts SET verdict = ?""#, 0),
        (r#""UPDATE runs SET verdict_source = ?""#, 0),
        (r#""SELECT verdict FROM runs""#, 0),
    ] {
        assert_eq!(sets_of_the_verdict(source), expected, "{source}");
    }
    let mut found = Vec::new();
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    writers(&src, &mut found);
    assert_eq!(found, [src.join("store/verdicts.rs").display().to_string()]);
}
