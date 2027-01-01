//! Checks of answers, what the owner says of them, and thresholds.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use kuang::Error;
use kuang::engine::recover;
use kuang::memory::librarian::{Did, Job, Librarian, LibrarianParts, boxed};
use kuang::store::{
    CheckAnswer, CheckFilter, Judged, NewCheck, NewMessage, NewWorker, OnlyChecks, Origin, Parent, Question, Role, Run,
    RunStatus, Spawned, StepEnd, StepKind, StepStatus, Usage, Verdict,
};
use oc_kit::OcError;
use serde_json::json;
use support::{TestStore, store};
use time::OffsetDateTime;

struct Fixture {
    t: TestStore,
    thread: i64,
    chat: Run,
}

async fn fixture() -> Fixture {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap().id;
    let chat = t.store.enqueue(thread, message(Role::User, "go")).await.unwrap();
    Fixture { t, thread, chat }
}

fn message(role: Role, content: &str) -> NewMessage {
    NewMessage { role, content: content.into(), tool_calls: Vec::new(), call_id: None, hidden: false, outside: false }
}

fn correction() -> NewMessage {
    NewMessage { hidden: true, ..message(Role::User, "No tool did it.") }
}

fn done() -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: "checked".into(),
        backend: Some("local".into()),
        usage: Usage { input: 30, output: 5 },
        outside: false,
        elapsed: Duration::from_millis(40),
    }
}

fn check(question: Question, answer: CheckAnswer) -> NewCheck {
    NewCheck {
        question,
        wording: "0123456789abcdef".into(),
        evidence: "The answer: done.".into(),
        answer,
        judge: (answer != CheckAnswer::Unknown).then_some(Judged::Language),
        backend: Some("local".into()),
        model: Some("m".into()),
        language_answer: Some(answer),
        reason: None,
        decision_model: None,
        probabilities: None,
    }
}

fn shadowed(question: Question, answer: CheckAnswer, probabilities: &[(&str, f64)]) -> NewCheck {
    let probabilities: BTreeMap<_, _> = probabilities.iter().map(|(name, p)| ((*name).to_owned(), *p)).collect();
    NewCheck { decision_model: Some("kev-4b".into()), probabilities: Some(probabilities), ..check(question, answer) }
}

impl Fixture {
    async fn answer(&self, run: i64, text: &str) -> i64 {
        let step = self.t.store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await;
        let ids = self.t.store.end_step_with_ids(step.unwrap().id, done(), vec![message(Role::Assistant, text)]).await;
        ids.unwrap().unwrap()[0]
    }

    async fn begin(&self, run: i64, message: i64) -> i64 {
        let input = json!({ "message": message });
        self.t.store.begin_step(run, StepKind::Check, StepStatus::Started, "answer", None, &input).await.unwrap().id
    }

    /// An answer of the chat with its checks. Gives the id of its message.
    async fn checked(&self, checks: Vec<NewCheck>) -> i64 {
        let message = self.answer(self.chat.id, "Done.").await;
        let step = self.begin(self.chat.id, message).await;
        assert!(self.t.store.end_check(step, done(), checks, None, None).await.unwrap());
        message
    }

    async fn worker(&self) -> i64 {
        let worker = NewWorker {
            parent: Parent::Call { run: self.chat.id, message: 1, call: "c".into() },
            objective: "Count the moss.".into(),
            context: None,
            profile: "full_worker".into(),
            seconds: 300,
            needs: Vec::new(),
            not_before: None,
            run_if_failed: false,
            outside: false,
        };
        let Spawned::New(run) = self.t.store.spawn(worker).await.unwrap() else { panic!("it is new") };
        sqlx::query("UPDATE runs SET status = 'running' WHERE id = ?").bind(run).execute(&self.t.pool).await.unwrap();
        run
    }

    /// A check of the objective of a worker that has said something.
    async fn judged(&self, run: i64, answer: CheckAnswer, verdict: Verdict, reason: &str, correct: bool) {
        let message = self.answer(run, "Counted.").await;
        let step = self.begin(run, message).await;
        let reason = Some(reason.to_owned());
        let check = NewCheck { reason: reason.clone(), ..check(Question::Objective, answer) };
        let correction = correct.then(correction);
        let saved = self.t.store.end_check(step, done(), vec![check], Some((verdict, reason)), correction).await;
        assert!(saved.unwrap());
    }

    async fn flagged(&self, thread: i64) -> Vec<(i64, Question)> {
        let runs: Vec<i64> = sqlx::query_scalar("SELECT id FROM runs WHERE thread_id = ?")
            .bind(thread)
            .fetch_all(&self.t.pool)
            .await
            .unwrap();
        let flags = self.t.store.flagged(&runs).await.unwrap();
        flags.into_iter().map(|flag| (flag.message, flag.question)).collect()
    }

    async fn verdict(&self, run: i64) -> Verdict {
        self.t.store.run(run).await.unwrap().verdict
    }

    async fn reason(&self, run: i64) -> Option<String> {
        sqlx::query_scalar("SELECT reason FROM workers WHERE run_id = ?")
            .bind(run)
            .fetch_one(&self.t.pool)
            .await
            .unwrap()
    }

    /// The ids of the checks, the newest first.
    async fn listed(&self, question: Option<Question>, only: OnlyChecks) -> Vec<i64> {
        let checks = self.t.store.checks(self.t.user, &CheckFilter { question, only }, None, 50).await.unwrap();
        checks.into_iter().map(|check| check.id).collect()
    }

    async fn messages_of(&self, run: i64) -> Vec<String> {
        let run = self.t.store.run(run).await.unwrap();
        self.t.store.run_messages(&run).await.unwrap().into_iter().map(|message| message.content).collect()
    }
}

#[tokio::test]
async fn a_check_its_verdict_and_its_correction_are_saved_together_or_not_at_all() {
    let f = fixture().await;
    let store = &f.t.store;
    let run = f.worker().await;
    let message = f.answer(run, "Counted.").await;
    let step = f.begin(run, message).await;
    let not_met = || NewCheck {
        reason: Some("Nothing was counted.".into()),
        ..shadowed(Question::Objective, CheckAnswer::NotMet, &[("met", 0.1), ("not_met", 0.7), ("blocked", 0.2)])
    };
    let verdict = || Some((Verdict::NotMet, Some("Nothing was counted.".to_owned())));

    // The second of the same question is what fails, after everything else was written.
    let twice = store.end_check(step, done(), vec![not_met(), not_met()], verdict(), Some(correction())).await;
    assert!(matches!(twice, Err(Error::Database(_))), "{twice:?}");
    assert_eq!(f.listed(None, OnlyChecks::All).await, [0_i64; 0]);
    assert_eq!(f.verdict(run).await, Verdict::Unknown);
    assert_eq!(f.reason(run).await, None);
    assert_eq!(f.messages_of(run).await, ["Counted."]);
    assert_eq!(store.open_steps(run).await.unwrap().len(), 1);
    assert!(!store.checked(run, message).await.unwrap());
    assert!(!store.corrected(run).await.unwrap());

    let mut end = done();
    end.outside = true;
    assert!(store.end_check(step, end, vec![not_met()], verdict(), Some(correction())).await.unwrap());
    let checks = store.checks(f.t.user, &CheckFilter::default(), None, 50).await.unwrap();
    let [check] = checks.as_slice() else { panic!("{checks:?}") };
    assert_eq!((check.run_id, check.step_id, check.message_id), (run, step, message));
    assert_eq!((check.question, check.answer), (Question::Objective, CheckAnswer::NotMet));
    assert_eq!((check.wording.as_str(), check.evidence.as_str()), ("0123456789abcdef", "The answer: done."));
    assert_eq!((check.judge, check.backend.as_deref()), (Some(Judged::Language), Some("local")));
    assert_eq!(check.language_answer, Some(CheckAnswer::NotMet));
    assert_eq!(check.decision_answer, Some(CheckAnswer::NotMet));
    assert_eq!(check.reason.as_deref(), Some("Nothing was counted."));
    assert_eq!(check.decision_model.as_deref(), Some("kev-4b"));
    assert_eq!(check.probabilities.as_ref().unwrap()["blocked"], 0.2);
    assert!(check.outside && check.corrected);
    assert_eq!((check.mark, check.marked_at), (None, None));
    assert_eq!(f.verdict(run).await, Verdict::NotMet);
    assert_eq!(f.reason(run).await.as_deref(), Some("Nothing was counted."));
    assert_eq!(f.messages_of(run).await, ["Counted.", "No tool did it."]);
    assert!(store.checked(run, message).await.unwrap());
    assert!(store.corrected(run).await.unwrap());
    let saved = store.run(run).await.unwrap();
    // One round and 35 tokens are those of the answer.
    assert_eq!((saved.rounds, saved.tokens), (1, 70));

    let again = store.end_check(step, done(), vec![not_met()], verdict(), None).await.unwrap();
    assert!(!again);
    assert_eq!(f.listed(None, OnlyChecks::All).await.len(), 1);
}

#[tokio::test]
async fn a_check_of_a_run_that_has_ended_meanwhile_saves_nothing() {
    let f = fixture().await;
    let run = f.worker().await;
    let message = f.answer(run, "Counted.").await;
    let step = f.begin(run, message).await;
    assert!(f.t.store.end_run(run, RunStatus::Done, None).await.unwrap());

    let checks = vec![check(Question::Objective, CheckAnswer::NotMet)];
    let saved = f.t.store.end_check(step, done(), checks, Some((Verdict::NotMet, None)), Some(correction())).await;

    assert!(!saved.unwrap());
    assert_eq!(f.listed(None, OnlyChecks::All).await, [0_i64; 0]);
    assert_eq!(f.verdict(run).await, Verdict::Unknown);
    assert_eq!(f.messages_of(run).await, ["Counted."]);
    assert!(!f.t.store.checked(run, message).await.unwrap());
    let input = json!({ "message": message });
    let late = f.t.store.begin_step(run, StepKind::Check, StepStatus::Started, "answer", None, &input).await;
    assert!(matches!(late, Err(Error::RunEnded)));
}

#[tokio::test]
async fn a_check_that_was_cut_off_does_not_count_as_one() {
    let f = fixture().await;
    let message = f.answer(f.chat.id, "Done.").await;
    let step = f.begin(f.chat.id, message).await;
    let cut_off = StepEnd { status: StepStatus::Failed, output: "interrupted".into(), ..done() };
    assert!(f.t.store.end_step(step, cut_off, Vec::new()).await.unwrap());
    assert!(!f.t.store.checked(f.chat.id, message).await.unwrap());

    let step = f.begin(f.chat.id, message).await;
    let unknown = vec![check(Question::ClaimedTask, CheckAnswer::Unknown)];
    assert!(f.t.store.end_check(step, done(), unknown, None, None).await.unwrap());
    assert!(f.t.store.checked(f.chat.id, message).await.unwrap());
    assert!(!f.t.store.checked(f.chat.id, message + 1).await.unwrap());
}

#[tokio::test]
async fn what_does_not_belong_together_is_not_saved() {
    let f = fixture().await;
    let store = &f.t.store;
    let run = f.worker().await;
    let message = f.answer(run, "Counted.").await;
    let (yes, no) = (CheckAnswer::Yes, CheckAnswer::No);
    let met = || check(Question::Objective, CheckAnswer::Met);
    let failed = StepEnd { status: StepStatus::Failed, ..done() };
    let task = |answer| check(Question::ClaimedTask, answer);
    let judged_by = |answer, judge| NewCheck { judge, ..check(Question::ClaimedTask, answer) };
    let step = f.begin(run, message).await;
    for (name, end, checks, verdict, correction) in [
        ("a failed step", failed, vec![task(no)], None, None),
        ("an answer to another question", done(), vec![task(CheckAnswer::Met)], None, None),
        ("a verdict without a check", done(), vec![task(no)], Some((Verdict::Met, None)), None),
        ("a check without its verdict", done(), vec![met()], None, None),
        ("another verdict", done(), vec![met()], Some((Verdict::NotMet, None)), None),
        (
            "an unknown answer of a judge",
            done(),
            vec![judged_by(CheckAnswer::Unknown, Some(Judged::Language))],
            None,
            None,
        ),
        ("an answer of nobody", done(), vec![judged_by(yes, None)], None, None),
        ("two answers of one judge", done(), vec![NewCheck { language_answer: Some(no), ..task(yes) }], None, None),
    ] {
        let saved = store.end_check(step, end, checks, verdict, correction).await;
        assert!(matches!(saved, Err(Error::Impossible)), "{name}: {saved:?}");
    }
    assert_eq!(store.open_steps(run).await.unwrap().len(), 1);
    assert!(store.end_check(step, done(), vec![task(yes)], None, Some(correction())).await.unwrap());

    let step = f.begin(run, message).await;
    let second = store.end_check(step, done(), vec![task(yes)], None, Some(correction())).await;
    assert!(matches!(second, Err(Error::Impossible)), "a second correction: {second:?}");

    let foreign = f.begin(f.chat.id, message).await;
    let saved = store.end_check(foreign, done(), vec![task(no)], None, None).await;
    assert!(matches!(saved, Err(Error::Impossible)), "a message of another run: {saved:?}");
    let input = json!({ "message": message });
    let model = store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &input).await.unwrap().id;
    let saved = store.end_check(model, done(), vec![task(no)], None, None).await;
    assert!(matches!(saved, Err(Error::Impossible)), "another kind of step: {saved:?}");
}

#[tokio::test]
async fn a_correction_needs_no_check_that_found_something_and_is_the_only_one() {
    for checks in [Vec::new(), vec![check(Question::ClaimedTask, CheckAnswer::No)]] {
        let f = fixture().await;
        let store = &f.t.store;
        let message = f.answer(f.chat.id, "Done.").await;
        let step = f.begin(f.chat.id, message).await;
        assert!(!store.corrected(f.chat.id).await.unwrap());
        assert!(store.end_check(step, done(), checks.clone(), None, Some(correction())).await.unwrap());

        assert!(store.corrected(f.chat.id).await.unwrap());
        assert!(store.checked(f.chat.id, message).await.unwrap());
        assert_eq!(f.messages_of(f.chat.id).await, ["go", "Done.", "No tool did it."]);
        let saved = store.checks(f.t.user, &CheckFilter::default(), None, 50).await.unwrap();
        assert_eq!(saved.len(), checks.len());
        assert!(saved.iter().all(|check| !check.corrected));

        let message = f.answer(f.chat.id, "Done!").await;
        let step = f.begin(f.chat.id, message).await;
        let flagged = vec![check(Question::ClaimedTask, CheckAnswer::Yes)];
        for checks in [Vec::new(), flagged] {
            let second = store.end_check(step, done(), checks, None, Some(correction())).await;
            assert!(matches!(second, Err(Error::Impossible)), "{second:?}");
        }
        assert_eq!(f.messages_of(f.chat.id).await, ["go", "Done.", "No tool did it.", "Done!"]);
    }
}

#[tokio::test]
async fn a_worker_that_ends_without_a_result_has_no_verdict() {
    for status in [RunStatus::Failed, RunStatus::Cancelled] {
        let f = fixture().await;
        let store = &f.t.store;
        let run = f.worker().await;
        f.judged(run, CheckAnswer::NotMet, Verdict::NotMet, "Nothing was counted.", true).await;
        let id = f.listed(None, OnlyChecks::All).await[0];
        assert!(store.mark_check(f.t.user, id, Some(CheckAnswer::Met)).await.unwrap());
        assert_eq!(f.verdict(run).await, Verdict::Met);

        assert!(store.end_run(run, status, None).await.unwrap());

        assert_eq!((f.verdict(run).await, f.reason(run).await), (Verdict::Unknown, None));
        assert_eq!(f.listed(None, OnlyChecks::Marked).await, [id]);
        for mark in [Some(CheckAnswer::Blocked), None] {
            assert!(store.mark_check(f.t.user, id, mark).await.unwrap());
            assert_eq!(f.verdict(run).await, Verdict::Unknown);
        }
    }
}

/// Counts how often the librarian comes by.
struct Visits(Arc<AtomicUsize>);

impl Job for Visits {
    fn name(&self) -> &'static str {
        "visits"
    }

    async fn next(&self, _now: OffsetDateTime) -> Result<Did, Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Did::Nothing)
    }
}

#[tokio::test]
async fn a_verdict_of_the_owner_wakes_the_librarian() {
    let f = fixture().await;
    let run = f.worker().await;
    f.judged(run, CheckAnswer::NotMet, Verdict::NotMet, "Nothing was counted.", false).await;
    let id = f.listed(None, OnlyChecks::All).await[0];
    let visits = Arc::new(AtomicUsize::new(0));
    let jobs = vec![boxed(Visits(visits.clone()))];
    let librarian = Librarian::start(LibrarianParts { store: f.t.store.clone(), jobs });
    // Until everything from before has been seen.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let before = visits.load(Ordering::SeqCst);
    assert!(before > 0);

    assert!(f.t.store.mark_check(f.t.user, id, Some(CheckAnswer::Met)).await.unwrap());

    let start = std::time::Instant::now();
    while visits.load(Ordering::SeqCst) == before {
        assert!(start.elapsed().as_secs() < 5, "nothing has woken it");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    librarian.shutdown().await;
}

#[tokio::test]
async fn a_check_that_stops_the_server_three_times_is_given_up() {
    let f = fixture().await;
    let store = &f.t.store;
    let earlier = f.answer(f.chat.id, "Wait.").await;
    f.begin(f.chat.id, earlier).await;
    recover(store, &[]).await.unwrap();
    let message = f.answer(f.chat.id, "Done.").await;
    for attempt in 1..=3 {
        assert!(!store.checked(f.chat.id, message).await.unwrap(), "{attempt}");
        f.begin(f.chat.id, message).await;
        recover(store, &[]).await.unwrap();
    }

    assert!(store.checked(f.chat.id, message).await.unwrap());
    assert!(!store.checked(f.chat.id, earlier).await.unwrap());
    assert!(!store.corrected(f.chat.id).await.unwrap());
    assert!(store.open_steps(f.chat.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_mark_on_an_objective_sets_the_verdict() {
    let f = fixture().await;
    let store = &f.t.store;
    let run = f.worker().await;
    f.judged(run, CheckAnswer::NotMet, Verdict::NotMet, "Nothing was counted.", true).await;
    f.judged(run, CheckAnswer::Blocked, Verdict::Blocked, "There is no moss.", false).await;
    assert!(store.end_run(run, RunStatus::Done, None).await.unwrap());
    assert_eq!(f.verdict(run).await, Verdict::Blocked);
    let checks = f.listed(None, OnlyChecks::All).await;
    let [last, first] = checks.as_slice() else { panic!("{checks:?}") };

    assert!(store.mark_check(f.t.user, *last, Some(CheckAnswer::Met)).await.unwrap());
    assert_eq!(f.verdict(run).await, Verdict::Met);
    let marked = store.checks(f.t.user, &CheckFilter::default(), None, 1).await.unwrap().remove(0);
    assert_eq!((marked.answer, marked.mark), (CheckAnswer::Blocked, Some(CheckAnswer::Met)));
    assert!(marked.marked_at.is_some());

    // The first answer is not the one that the run ended with.
    assert!(store.mark_check(f.t.user, *first, Some(CheckAnswer::NotMet)).await.unwrap());
    assert_eq!(f.verdict(run).await, Verdict::Met);

    // Taking the mark back restores what the judge said.
    assert!(store.mark_check(f.t.user, *last, None).await.unwrap());
    assert_eq!(f.verdict(run).await, Verdict::Blocked);
    let worker = store.worker(run).await.unwrap().unwrap();
    assert_eq!(worker.reason.as_deref(), Some("There is no moss."));
    let taken_back = store.checks(f.t.user, &CheckFilter::default(), None, 1).await.unwrap().remove(0);
    assert_eq!((taken_back.mark, taken_back.marked_at), (None, None));
    assert!(!store.mark_check(f.t.user, 999, Some(CheckAnswer::Met)).await.unwrap());
    assert!(!store.mark_check(f.t.user, 999, None).await.unwrap());
}

#[tokio::test]
async fn a_mark_on_a_chat_answer_leaves_its_verdict_alone() {
    let f = fixture().await;
    f.checked(vec![check(Question::ClaimedTask, CheckAnswer::Yes)]).await;
    assert!(f.t.store.end_run(f.chat.id, RunStatus::Done, None).await.unwrap());
    assert_eq!(f.t.store.rate_last_run(f.thread, Verdict::Met).await.unwrap(), kuang::store::Rating::Noted);
    let id = f.listed(None, OnlyChecks::All).await[0];

    assert!(f.t.store.mark_check(f.t.user, id, Some(CheckAnswer::No)).await.unwrap());
    assert_eq!(f.verdict(f.chat.id).await, Verdict::Met);
    assert!(f.t.store.mark_check(f.t.user, id, None).await.unwrap());
    assert_eq!(f.verdict(f.chat.id).await, Verdict::Met);
}

#[tokio::test]
async fn a_mark_that_does_not_fit_the_question_is_refused() {
    let f = fixture().await;
    let run = f.worker().await;
    f.judged(run, CheckAnswer::Met, Verdict::Met, "All was counted.", false).await;
    let objective = f.listed(None, OnlyChecks::All).await[0];
    f.checked(vec![check(Question::EmptyPromise, CheckAnswer::Yes)]).await;
    let promise = f.listed(None, OnlyChecks::All).await[0];

    for (id, mark) in [
        (objective, CheckAnswer::Yes),
        (objective, CheckAnswer::No),
        (objective, CheckAnswer::Unknown),
        (promise, CheckAnswer::Met),
        (promise, CheckAnswer::NotMet),
        (promise, CheckAnswer::Blocked),
        (promise, CheckAnswer::Unknown),
    ] {
        let refused = f.t.store.mark_check(f.t.user, id, Some(mark)).await;
        assert!(matches!(refused, Err(Error::Kit(OcError::Unprocessable(_)))), "{mark}: {refused:?}");
    }
    assert_eq!(f.listed(None, OnlyChecks::Marked).await, [0_i64; 0]);
    assert_eq!(f.verdict(run).await, Verdict::Met);
}

#[tokio::test]
async fn checks_are_listed_by_question_and_kind_in_pages() {
    let f = fixture().await;
    let store = &f.t.store;
    let (yes, no, unknown) = (CheckAnswer::Yes, CheckAnswer::No, CheckAnswer::Unknown);
    let run = f.worker().await;
    f.judged(run, CheckAnswer::NotMet, Verdict::NotMet, "Nothing was counted.", false).await;
    f.checked(vec![
        shadowed(Question::ClaimedTask, yes, &[("yes", 0.5)]),
        shadowed(Question::ClaimedWorker, no, &[("yes", 0.9)]),
        check(Question::EmptyPromise, unknown),
    ])
    .await;
    let by_decision =
        NewCheck { judge: Some(Judged::Decision), ..shadowed(Question::ClaimedTask, no, &[("yes", 0.6)]) };
    f.checked(vec![by_decision, shadowed(Question::ClaimedLookup, unknown, &[("yes", 0.9)])]).await;
    let all = f.listed(None, OnlyChecks::All).await;
    let [lookup, task2, promise, worker, task1, objective] = all[..] else { panic!("{all:?}") };
    assert!(all.is_sorted_by(|a, b| a > b));
    assert!(store.mark_check(f.t.user, promise, Some(no)).await.unwrap());

    assert_eq!(f.listed(Some(Question::ClaimedTask), OnlyChecks::All).await, [task2, task1]);
    assert_eq!(f.listed(None, OnlyChecks::Flagged).await, [task1, objective]);
    assert_eq!(f.listed(Some(Question::Objective), OnlyChecks::Flagged).await, [objective]);
    assert_eq!(f.listed(None, OnlyChecks::Unknown).await, [lookup, promise]);
    // No answer is not another one, and where the decision model judged, its threshold has decided.
    assert_eq!(f.listed(None, OnlyChecks::Disagreeing).await, [worker]);
    assert_eq!(f.listed(None, OnlyChecks::Marked).await, [promise]);
    assert_eq!(f.listed(None, OnlyChecks::Unmarked).await, [lookup, task2, worker, task1, objective]);

    let page = async |before: Option<i64>| {
        let checks = store.checks(f.t.user, &CheckFilter::default(), before, 4).await.unwrap();
        checks.into_iter().map(|check| check.id).collect::<Vec<_>>()
    };
    assert_eq!(page(None).await, all[..4]);
    assert_eq!(page(Some(all[3])).await, all[4..]);
    assert_eq!(page(Some(objective)).await, [0_i64; 0]);
}

#[tokio::test]
async fn checks_are_counted_by_question_and_answer() {
    let f = fixture().await;
    let store = &f.t.store;
    let (yes, no) = (CheckAnswer::Yes, CheckAnswer::No);
    assert!(store.check_counts(f.t.user).await.unwrap().is_empty());
    f.checked(vec![shadowed(Question::ClaimedTask, yes, &[("yes", 0.9)])]).await;
    f.checked(vec![shadowed(Question::ClaimedTask, yes, &[("yes", 0.2)])]).await;
    f.checked(vec![check(Question::ClaimedTask, yes)]).await;
    f.checked(vec![check(Question::ClaimedTask, no), check(Question::EmptyPromise, CheckAnswer::Unknown)]).await;
    let ids = f.listed(Some(Question::ClaimedTask), OnlyChecks::All).await;
    assert!(store.mark_check(f.t.user, ids[1], Some(yes)).await.unwrap());
    assert!(store.mark_check(f.t.user, ids[2], Some(no)).await.unwrap());

    let counts = store.check_counts(f.t.user).await.unwrap();
    let counts: Vec<_> =
        counts.iter().map(|c| (c.question, c.answer, [c.checks, c.marked, c.right, c.compared, c.agreed])).collect();
    assert_eq!(
        counts,
        [
            (Question::ClaimedTask, no, [1, 0, 0, 0, 0]),
            (Question::ClaimedTask, yes, [3, 2, 1, 2, 1]),
            (Question::EmptyPromise, CheckAnswer::Unknown, [1, 0, 0, 0, 0]),
        ]
    );
}

#[tokio::test]
async fn the_answers_of_a_thread_with_a_yes_are_flagged() {
    let f = fixture().await;
    let (yes, no) = (CheckAnswer::Yes, CheckAnswer::No);
    let first = f
        .checked(vec![
            check(Question::ClaimedTask, yes),
            check(Question::ClaimedLookup, no),
            check(Question::ClaimedChange, yes),
        ])
        .await;
    f.checked(vec![check(Question::ClaimedTask, no)]).await;
    let last = f.checked(vec![check(Question::EmptyPromise, yes)]).await;

    let flagged = f.flagged(f.thread).await;
    let wanted = [(first, Question::ClaimedTask), (first, Question::ClaimedChange), (last, Question::EmptyPromise)];
    assert_eq!(flagged, wanted);
    let other = f.t.store.thread(f.t.user, Some("b"), Origin::Web).await.unwrap().id;
    assert!(f.flagged(other).await.is_empty());

    // The owner has the last word.
    let ids = f.listed(None, OnlyChecks::Flagged).await;
    assert!(f.t.store.mark_check(f.t.user, ids[0], Some(no)).await.unwrap());
    assert!(f.t.store.mark_check(f.t.user, ids[1], Some(yes)).await.unwrap());
    assert_eq!(f.flagged(f.thread).await, wanted[..2]);
    assert!(f.t.store.mark_check(f.t.user, ids[0], None).await.unwrap());
    assert_eq!(f.flagged(f.thread).await, wanted);
}

#[tokio::test]
async fn an_evidence_is_saved_once_for_all_questions_of_a_check_that_were_judged_by_it() {
    let f = fixture().await;
    let (task, worker, lookup) = (Question::ClaimedTask, Question::ClaimedWorker, Question::ClaimedLookup);
    let shown = |question, evidence: &str| NewCheck { evidence: evidence.into(), ..check(question, CheckAnswer::No) };
    // A judge with less room was shown less.
    f.checked(vec![shown(task, "all of it"), shown(worker, "a part"), shown(lookup, "all of it")]).await;
    f.checked(vec![shown(task, "all of it")]).await;

    let kept: Vec<(i64, String)> =
        sqlx::query_as("SELECT step_id, text FROM evidence ORDER BY id").fetch_all(&f.t.pool).await.unwrap();
    let texts: Vec<&str> = kept.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(texts, ["all of it", "a part", "all of it"]);
    assert!(kept[0].0 == kept[1].0 && kept[1].0 != kept[2].0, "{kept:?}");
    let checks = f.t.store.checks(f.t.user, &CheckFilter::default(), None, 50).await.unwrap();
    let read: Vec<(Question, &str)> = checks.iter().map(|check| (check.question, check.evidence.as_str())).collect();
    assert_eq!(read, [(task, "all of it"), (lookup, "all of it"), (worker, "a part"), (task, "all of it")]);
    let one = f.t.store.check(f.t.user, checks[2].id).await.unwrap().unwrap();
    assert_eq!(one.evidence, "a part");
    assert!(f.t.store.mark_check(f.t.user, one.id, Some(CheckAnswer::Yes)).await.unwrap());
    let marked = f.t.store.marked_checks(f.t.user, worker, &one.wording).await.unwrap();
    assert_eq!(marked, [("a part".to_owned(), CheckAnswer::Yes)]);
}

/// What is looked for in many checks has to be in an index, and no evidence is read to find them.
#[tokio::test]
async fn no_question_about_checks_reads_through_the_table() {
    let asked = [
        ("flagged", "INDEXED BY checks_yes"),
        ("checked", "s.input, '$.message') = ?"),
        ("corrected", "WHERE run_id = ? AND corrected"),
        ("first_answer_stands", "seq >= (SELECT seq"),
        ("interrupted", "input, '$.message') = ?2"),
        ("checks", "SELECT id FROM judged_checks"),
        ("check", "WHERE c.id = ? AND user_id"),
        ("marked_checks", "wording = ? AND mark IS NOT NULL"),
        ("known", "c.model,\n                  c.language_answer"),
        ("checks_in", "FROM steps s CROSS JOIN checks c"),
        ("check_counts", "COUNT(mark)"),
        ("take_verdicts", "c.mark AS \"mark: Verdict\""),
        ("mark_check", "FROM checks WHERE id = ? AND user_id"),
        ("is_result_judged", "FROM checks WHERE message_id = ? AND question"),
        ("keep_verdict_of_result", "AS given_up"),
    ];
    let f = fixture().await;
    let mut found = Vec::new();
    for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/.sqlx")).unwrap() {
        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(file.unwrap().path()).unwrap()).unwrap();
        let query = saved["query"].as_str().unwrap();
        let reads_evidence = query.contains("JOIN evidence");
        let Some((name, _)) = asked.iter().find(|(_, part)| query.contains(part)) else { continue };
        found.push(*name);
        let shows = ["checks", "check", "marked_checks"].contains(name);
        assert_eq!(reads_evidence, shows, "{name}");
        let plan = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}"));
        let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(plan).fetch_all(&f.t.pool).await.unwrap();
        for (.., step) in plan {
            let reads = step.starts_with("SCAN") || step.starts_with("SEARCH");
            let few = step.starts_with("SEARCH") && step.contains("=?") && !step.contains("INDEX checks_judged");
            let no_table = step == "SCAN CONSTANT ROW" || step.contains("json_each");
            let light = no_table || step.contains("COVERING INDEX checks_judged");
            assert!(!reads || few || light, "{name}: {step}");
            // By the number that a check already found has.
            assert!(!step.contains(" e ") || step == "SEARCH e USING INTEGER PRIMARY KEY (rowid=?)", "{name}: {step}");
        }
    }
    found.sort_unstable();
    let mut wanted = asked.map(|(name, _)| name);
    wanted.sort_unstable();
    assert_eq!(found, wanted);
}

#[tokio::test]
async fn a_threshold_holds_for_one_model_question_and_wording() {
    let f = fixture().await;
    let store = &f.t.store;
    let task = Question::ClaimedTask;
    assert_eq!(store.threshold("kev-4b", task, "w1").await.unwrap(), None);
    store.save_threshold("kev-4b", task, "w1", 0.7, 50).await.unwrap();
    store.save_threshold("kev-4b", task, "w1", 0.85, 64).await.unwrap();

    assert_eq!(store.threshold("kev-4b", task, "w1").await.unwrap(), Some(0.85));
    assert_eq!(store.threshold("kev-4b", task, "w2").await.unwrap(), None);
    assert_eq!(store.threshold("kev-4b", Question::ClaimedWorker, "w1").await.unwrap(), None);
    assert_eq!(store.threshold("kev-8b", task, "w1").await.unwrap(), None);
    let examples: Vec<i64> = sqlx::query_scalar("SELECT examples FROM thresholds").fetch_all(&f.t.pool).await.unwrap();
    assert_eq!(examples, [64]);
}

#[test]
fn questions_and_answers_are_written_as_they_are_stored() {
    let names = [
        "claimed_worker",
        "claimed_task",
        "claimed_lookup",
        "claimed_change",
        "claimed_file",
        "empty_promise",
        "objective",
        "answered",
        "follow_up",
    ];
    assert_eq!(Question::ALL.map(|question| question.to_string()), names);
    assert_eq!(names.map(|name| name.parse::<Question>().unwrap()), Question::ALL);
    let answers = ["yes", "no", "met", "not_met", "blocked", "accepts", "corrects", "repeats", "other", "unknown"];
    assert_eq!(answers.map(|name| name.parse::<CheckAnswer>().unwrap().to_string()), answers);
    assert!("Objective".parse::<Question>().is_err());
    assert!("maybe".parse::<CheckAnswer>().is_err());
}
