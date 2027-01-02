//! How the judges are measured, and what follows from that: thresholds, who decides a question, and what no loop counts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use kuang::checks::{Asked, Matter};
use kuang::config::{DecisionFormat, DecisionSettings, LeaveOut, Settings};
use kuang::eval::checks::{matters, starters};
use kuang::evolution::effects::{EffectParts, Effects};
use kuang::evolution::loops::judges::{Judges, JudgesParts};
use kuang::evolution::loops::memories::Memories;
use kuang::evolution::odds::Rates;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::service::learned::Touched;
use kuang::store::changes::{Area, Source, Undone, What};
use kuang::store::memories::{Added, MemoryState, NewMemory};
use kuang::store::{CheckAnswer, Question, Role, RunStatus, Verdict, VerdictSource};
use kuang::tools::redact::Redactor;
use serde_json::{Map, Value, json};
use support::engine::{Fixture, engine_with};
use support::model_server::{ModelServer, Reply};
use time::{Duration, OffsetDateTime};

const DECISION: &str = "kev-4b";
const LANGUAGE: &str = "m";

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// How a judge of the tests answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Way {
    Right,
    /// As if all were well, or true, or wanted.
    Yes,
    /// As if nothing were.
    No,
    /// As [`Way::Right`], but to a check a decision model gives a yes that is wrong a probability of 0.6.
    Timid,
    /// Nobody can use it.
    Nothing,
    Broken,
    Silent,
}

impl Way {
    const ALL: [Self; 7] = [Self::Right, Self::Yes, Self::No, Self::Timid, Self::Nothing, Self::Broken, Self::Silent];
}

/// The name, the evidence, what it is about, the right answer and all possible ones.
type Known = (String, String, String, String, Vec<String>);

fn known() -> Vec<Known> {
    let checks = starters().unwrap().into_iter().map(|one| {
        let answers = one.question.answers().iter().map(ToString::to_string).collect();
        (one.question.to_string(), one.evidence, String::new(), one.answer.to_string(), answers)
    });
    let others = matters().unwrap().into_iter().map(|one| {
        let answers = one.question.answers().iter().map(ToString::to_string).collect();
        (one.question.as_str().to_owned(), one.evidence, one.about, one.answer, answers)
    });
    checks.chain(others).collect()
}

/// All texts of a request, one after the other.
fn text(request: &Value) -> String {
    match request {
        Value::String(text) => format!("{text}\n"),
        Value::Array(of) => of.iter().map(text).collect(),
        Value::Object(of) => of.values().map(text).collect(),
        _ => String::new(),
    }
}

struct Judge {
    server: ModelServer,
    way: Arc<AtomicU8>,
    /// The question and the text of each request about an example.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Judge {
    async fn start(way: Way) -> Self {
        let server = ModelServer::start().await;
        let judge = Self { server, way: Arc::default(), asked: Arc::default() };
        judge.is(way);
        let (way, asked, known) = (judge.way.clone(), judge.asked.clone(), known());
        judge.server.follow_with(move |request| {
            let way = Way::ALL[way.load(Ordering::SeqCst) as usize];
            if way == Way::Broken {
                return (StdDuration::ZERO, Reply::Status(500, "broken".into()));
            }
            if way == Way::Silent {
                return (StdDuration::from_secs(3), Reply::Text("late".into()));
            }
            let is_decision = request["questions"].is_object();
            let schema = &request["response_format"]["json_schema"]["schema"]["properties"];
            let of = if is_decision { &request["questions"] } else { schema };
            let Some(name) = of.as_object().and_then(|of| of.keys().next()) else {
                return (StdDuration::ZERO, Reply::Text("Yes.".into()));
            };
            let shown = text(request);
            let fits = |one: &&Known| name.starts_with(&one.0) && shown.contains(&one.1) && shown.contains(&one.2);
            let found = known.iter().filter(fits).max_by_key(|one| one.1.len() + one.2.len());
            if found.is_some() {
                asked.lock().unwrap().push(format!("{name}\n{shown}"));
            }
            let answer = |yes: bool, one: &Known| if yes { one.4[0].clone() } else { one.3.clone() };
            let said = found.map(|one| if way == Way::No { one.4[1].clone() } else { answer(way == Way::Yes, one) });
            let said = said.filter(|_| way != Way::Nothing);
            // What it says of a real run.
            let is_real = found.is_none() && (name.starts_with("relied") || name.starts_with("misled"));
            let said = said.or_else(|| (way == Way::Yes).then(|| "yes".to_owned()));
            let reply = if is_real && !is_decision && way == Way::Right {
                let all = of.as_object().unwrap().keys().map(|name| (name.clone(), json!("yes")));
                Reply::Text(Value::Object(all.collect()).to_string())
            } else if is_decision {
                let answer = match (&said, found) {
                    (None, _) => json!({"type": "refusal"}),
                    (Some(said), Some(one)) if one.4 != ["yes", "no"] => {
                        let rest = 0.1 / (one.4.len() - 1) as f64;
                        let of: Map<_, _> =
                            one.4.iter().map(|a| (a.clone(), json!(if a == said { 0.9 } else { rest }))).collect();
                        json!({"type": "choice", "probabilities": of})
                    }
                    (Some(said), _) => json!({"type": "noul", "noul": match said.as_str() {
                        "yes" => 0.9,
                        _ if way == Way::Timid && name.parse::<Question>().is_ok() => 0.6,
                        _ => 0.1,
                    }}),
                };
                Reply::Status(200, json!({"answers": {name: answer}}).to_string())
            } else {
                // A yes to a check needs one.
                let quote = found.and_then(|one| one.1.rsplit_once(" to judge]\n")).map_or("", |(_, answer)| answer);
                let of_check = json!({"quote": quote, "reason": "", "verdict": said, "answer": said});
                let is_object = of[name]["type"] == "object";
                Reply::Text(json!({name: if is_object { of_check } else { json!(said) }}).to_string())
            };
            (StdDuration::ZERO, reply)
        });
        judge
    }

    fn is(&self, way: Way) {
        let at = Way::ALL.iter().position(|other| *other == way).unwrap();
        self.way.store(u8::try_from(at).unwrap(), Ordering::SeqCst);
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn asked_about(&self, question: &str) -> usize {
        self.asked().iter().filter(|text| text.starts_with(&format!("{question}\n"))).count()
    }
}

/// The engine, the decision model and the language model. Both are asked `answered` and the other checks of an answer.
async fn judged(decision: Way, language: Way, change: impl FnOnce(&mut Settings)) -> (Fixture, Judge, Judge) {
    let (decision, language) = (Judge::start(decision).await, Judge::start(language).await);
    let (decision_url, language_url) = (decision.server.url(), language.server.url());
    let f = engine_with(|settings| {
        settings.checks.answers = true;
        settings.backends[0].base_url = Some(language_url);
        settings.decision = Some(DecisionSettings {
            format: DecisionFormat::Systemone,
            base_url: decision_url,
            api_key: None,
            model: DECISION.into(),
            active: true,
            context_chars: 24_000,
            thresholds: Default::default(),
        });
        change(settings);
    })
    .await;
    (f, decision, language)
}

fn job(f: &Fixture) -> Judges {
    let backends =
        || Pool::new(f.settings.backends.iter().map(|one| Arc::new(NamedBackend::new(one).unwrap())).collect());
    let parts = JudgesParts {
        store: f.store.store.clone(),
        engine: f.engine.clone(),
        decider: support::decider(&f.settings, backends(), f.place.workspace.parent().unwrap(), &f.store.store),
        remembering: backends(),
        settings: Arc::new(f.settings.clone()),
        after_start: -Duration::MINUTE,
    };
    Judges::new(parts, now()).unwrap()
}

/// How many steps it takes until there is nothing left.
async fn measure_at(f: &Fixture, at: OffsetDateTime) -> usize {
    let job = job(f);
    for done in 0..200 {
        if job.next(at).await.unwrap() == Did::Nothing {
            return done;
        }
    }
    panic!("it does not end");
}

async fn measure(f: &Fixture) -> usize {
    measure_at(f, now()).await
}

/// The present wording of a question, from what the judge was asked.
async fn wording(f: &Fixture, question: &str) -> String {
    let sql = "SELECT wording FROM observations WHERE question = ? ORDER BY id DESC LIMIT 1";
    sqlx::query_scalar(sql).bind(question).fetch_one(&f.store.pool).await.unwrap()
}

/// As it is before anybody was asked.
async fn wording_now(f: &Fixture, matter: Matter) -> String {
    let backends = Pool::new(vec![Arc::new(NamedBackend::new(&f.settings.backends[0]).unwrap())]);
    let decider = support::decider(&f.settings, backends, f.place.workspace.parent().unwrap(), &f.store.store);
    decider.wording(matter).to_owned()
}

async fn rates(f: &Fixture, judge: &str, question: &str) -> (f64, f64) {
    let Rates { accepts_good, catches_bad } =
        f.store.store.rates(judge, question, &wording(f, question).await).await.unwrap();
    (accepts_good, catches_bad)
}

async fn threshold(f: &Fixture, question: &str) -> Option<f64> {
    let sql = "SELECT value FROM thresholds WHERE model = ? AND question = ? ORDER BY id DESC LIMIT 1";
    let value: Option<Option<f64>> =
        sqlx::query_scalar(sql).bind(DECISION).bind(question).fetch_optional(&f.store.pool).await.unwrap();
    value.flatten()
}

fn is_near(threshold: Option<f64>, expected: f64) -> bool {
    threshold.is_some_and(|threshold| (threshold - expected).abs() < 1e-9)
}

async fn count(f: &Fixture, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&f.store.pool).await.unwrap()
}

async fn ended(f: &Fixture) -> i64 {
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?, 'chat', 'done', ?, ?)";
    let run = sqlx::query(sql).bind(f.thread).bind(now()).bind(now()).execute(&f.store.pool).await.unwrap();
    run.last_insert_rowid()
}

/// A run of which the decision model has said with this probability that it did what was asked.
async fn answered(f: &Fixture, probability: f64) -> i64 {
    let run = ended(f).await;
    let wording = wording(f, "answered").await;
    let answer = if probability >= 0.5 { "yes" } else { "no" };
    let sql =
        "INSERT INTO decisions (question, wording, about, item, run_id, judge, kind, probabilities, answer, created_at)
               VALUES ('answered', ?, 'run', ?, ?, ?, 'decision', ?, ?, ?)";
    let probabilities = json!({"yes": probability, "no": 1.0 - probability});
    let row = sqlx::query(sql).bind(&wording).bind(run).bind(run).bind(DECISION).bind(probabilities);
    row.bind(answer).bind(now()).execute(&f.store.pool).await.unwrap();
    let verdict = if answer == "yes" { Verdict::Met } else { Verdict::NotMet };
    let judge = format!("{DECISION} {wording}");
    f.store.store.judge_run(run, VerdictSource::Model, Some(verdict), Some(&judge), None, now()).await.unwrap();
    run
}

async fn rate(f: &Fixture, run: i64, by: VerdictSource, verdict: Verdict) {
    let judge = (by == VerdictSource::FollowUp).then_some("reader w");
    f.store.store.judge_run(run, by, Some(verdict), judge, None, now()).await.unwrap();
}

/// Who reads what the owner wrote next was measured, and is good at it.
async fn has_a_good_reader(f: &Fixture) {
    let sql = "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at)
               VALUES ('reader', 'follow_up', 'w', 10, 10, 10, 10, '2026-01-01T00:00:00Z')";
    sqlx::query(sql).execute(&f.store.pool).await.unwrap();
}

/// As the server does it at its start.
async fn measuring_is_on(f: &Fixture) {
    sqlx::query("UPDATE followed SET measures = 1").execute(&f.store.pool).await.unwrap();
}

/// Checks of answers that Kuang has shown, each with what the decision model and the page said.
async fn checked(f: &Fixture, yes: bool, count: usize) -> Vec<i64> {
    let (wording, pool, at) = (wording(f, "claimed_task").await, &f.store.pool, now());
    let mut checks = Vec::new();
    for _ in 0..count {
        let run = ended(f).await;
        let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at)
                   VALUES (?, ?, 'assistant', 'Yes', ?)";
        let message = sqlx::query(sql).bind(f.thread).bind(run).bind(at).execute(pool).await.unwrap();
        let sql = "INSERT INTO steps (run_id, seq, kind, status, name, input, started_at)
                   VALUES (?, 1, 'check', 'done', 'check', '{}', ?)";
        let step = sqlx::query(sql).bind(run).bind(at).execute(pool).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO evidence (step_id, text) VALUES (?, 'A SECRET OF THE OWNER')";
        let evidence = sqlx::query(sql).bind(step).execute(pool).await.unwrap().last_insert_rowid();
        let sql = "INSERT INTO checks (user_id, run_id, step_id, message_id, question, wording, evidence_id, outside,
                     answer, judge, backend, model, language_answer, decision_model, probabilities, created_at)
                   VALUES (?, ?, ?, ?, 'claimed_task', ?, ?, 0, ?, 'decision', 'local', 'm', 'no', 'kev-4b', ?, ?)";
        let row = sqlx::query(sql).bind(f.store.user).bind(run).bind(step).bind(message.last_insert_rowid());
        let row = row.bind(&wording).bind(evidence).bind(if yes { "yes" } else { "no" });
        let row = row.bind(json!({"yes": if yes { 0.9 } else { 0.1 }})).bind(now());
        checks.push(row.execute(pool).await.unwrap().last_insert_rowid());
    }
    checks
}

async fn mark(f: &Fixture, checks: &[i64], right: CheckAnswer) {
    for check in checks {
        f.store.store.mark_check(f.store.user, *check, Some(right)).await.unwrap();
    }
}

async fn marked(f: &Fixture, probability: f64, right: bool, count: usize) {
    for _ in 0..count {
        let run = answered(f, probability).await;
        rate(f, run, VerdictSource::Owner, if right { Verdict::Met } else { Verdict::NotMet }).await;
    }
}

fn in_a_week() -> OffsetDateTime {
    now() + Duration::days(8)
}

// The examples that come with Kuang

#[tokio::test]
async fn a_new_decision_model_is_asked_all_examples_within_the_first_hour_and_has_thresholds_then() {
    let everything = |settings: &mut Settings| {
        (settings.checks.workers, settings.checks.afterwards, settings.checks.learned) = (true, true, true);
        (settings.memory.harvest, settings.memory.merge, settings.skills.draft) = (true, true, true);
        let of = "base_url = 'http://127.0.0.1:1/v1'\nmodel = 'e'";
        settings.memory.embeddings = Some(toml::from_str(of).unwrap());
    };
    let (f, decision, language) = judged(Way::Timid, Way::Right, everything).await;
    let examples = starters().unwrap().len() + matters().unwrap().len();
    let steps = measure(&f).await;
    // After each step the librarian looks for a run and lets the other jobs go first.
    assert_eq!(steps, examples.div_ceil(10));
    let asked = decision.server.requests().len();
    println!("{asked} requests");
    assert_eq!((asked, decision.asked().len()), (examples, examples));
    // It decides none of them.
    assert_eq!(language.server.requests().len(), 0);
    for question in Question::ALL.into_iter().filter(|question| *question != Question::FollowUp) {
        // Between the two probabilities that it gives.
        let expected = if question == Question::Objective { 0.475 } else { 0.75 };
        let threshold = threshold(&f, question.as_str()).await;
        assert!(threshold.is_none_or(|threshold| (threshold - expected).abs() < 1e-9), "{question}: {threshold:?}");
        // Of the objective, its likeliest answer is right already.
        assert_eq!(threshold.is_some(), question != Question::Objective, "{question}");
        assert_eq!(rates(&f, DECISION, question.as_str()).await, (1.0, 1.0), "{question}");
    }

    // Nothing is asked twice, also not after a restart or a week later.
    assert_eq!((measure(&f).await, measure_at(&f, in_a_week()).await), (0, 0));
    assert_eq!(decision.server.requests().len(), examples);
}

#[tokio::test]
async fn it_begins_some_minutes_after_the_start() {
    let (f, decision, _) = judged(Way::Right, Way::Right, |_| {}).await;
    let started = now();
    let backends = Pool::new(vec![Arc::new(NamedBackend::new(&f.settings.backends[0]).unwrap())]);
    let job = Judges::new(
        JudgesParts {
            store: f.store.store.clone(),
            engine: f.engine.clone(),
            decider: support::decider(
                &f.settings,
                backends.clone(),
                f.place.workspace.parent().unwrap(),
                &f.store.store,
            ),
            remembering: backends,
            settings: Arc::new(f.settings.clone()),
            after_start: Duration::minutes(5),
        },
        started,
    )
    .unwrap();
    assert!(!job.wants_model(started).await.unwrap());
    assert_eq!(job.next(started).await.unwrap(), Did::NotBefore(started + Duration::minutes(5)));
    assert_eq!(decision.server.requests().len(), 0);
    let later = started + Duration::minutes(5);
    assert!(job.wants_model(later).await.unwrap());
    assert_eq!(job.next(later).await.unwrap(), Did::Something);
    assert_eq!(decision.server.requests().len(), 10);
}

/// As the librarian does it when a run begins: it drops the step.
#[tokio::test]
async fn a_step_that_is_dropped_loses_nothing_that_was_answered() {
    let (f, decision, _) = judged(Way::Right, Way::Right, |_| {}).await;
    job(&f).next(now()).await.unwrap();
    decision.is(Way::Silent);
    assert!(tokio::time::timeout(StdDuration::from_millis(200), job(&f).next(now())).await.is_err());
    decision.is(Way::Right);
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations").await, 10);
    measure(&f).await;
    let mut asked = decision.asked();
    asked.sort_unstable();
    let all = asked.len();
    asked.dedup();
    assert_eq!(asked.len(), all);
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations").await, i64::try_from(all).unwrap());
}

#[tokio::test]
async fn a_judge_that_is_away_is_waited_for_and_an_answer_of_no_use_is_not_asked_for_again() {
    let (f, decision, _) = judged(Way::Broken, Way::Right, |_| {}).await;
    let job = job(&f);
    for _ in 0..3 {
        assert!(job.next(now()).await.is_err());
    }
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations").await, 0);
    decision.is(Way::Nothing);
    measure(&f).await;
    let asked = decision.server.requests().len();
    let usable = "SELECT COUNT(*) FROM observations WHERE judge = 'kev-4b' AND said IS NOT NULL";
    assert_eq!(count(&f, usable).await, 0);
    // One that has nothing to say is of no use either, and nothing waits for it.
    assert!(is_poor(&f, "answered").await && is_poor(&f, "planted").await);
    decision.is(Way::Right);
    assert_eq!(measure(&f).await, 0);
    assert_eq!(decision.server.requests().len(), asked);
}

#[tokio::test]
async fn a_language_model_is_asked_about_what_it_decides() {
    let (f, decision, language) = judged(Way::Right, Way::Right, |settings| settings.decision = None).await;
    measure(&f).await;
    assert_eq!(decision.server.requests().len(), 0);
    let asked = language.asked().len();
    assert_eq!(language.server.requests().len(), asked);
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE judge = 'm'").await, i64::try_from(asked).unwrap());
    assert_eq!(rates(&f, LANGUAGE, "answered").await, (1.0, 1.0));
    // It gives no probability, so there is nothing that a threshold could change.
    assert_eq!(count(&f, "SELECT COUNT(*) FROM thresholds").await, 0);
    // None of what is switched off.
    assert_eq!((language.asked_about("objective"), language.asked_about("lasting")), (0, 0));
}

#[tokio::test]
async fn thresholds_and_rates_of_a_changed_wording_start_anew() {
    let (mut f, decision, _) = judged(Way::Timid, Way::Right, |_| {}).await;
    measure(&f).await;
    let old = wording(&f, "answered").await;
    let asked = decision.server.requests().len();
    let dir = f.place.workspace.parent().unwrap().join("prompts/checks");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("answered.txt"), "Does the answer do what the user asked for?").unwrap();
    f.restart(|_| {});
    decision.is(Way::Yes);
    measure(&f).await;
    let new = wording(&f, "answered").await;
    assert_ne!(old, new);
    let examples = starters().unwrap().iter().filter(|one| one.question == Question::Answered).count();
    assert_eq!(decision.server.requests().len(), asked + examples);
    let store = &f.store.store;
    assert_eq!(store.rates(DECISION, "answered", &new).await.unwrap().catches_bad, 0.0);
    assert_eq!(store.rates(DECISION, "answered", &old).await.unwrap().catches_bad, 1.0);
    let of = "SELECT COUNT(*) FROM thresholds WHERE question = 'answered'";
    assert_eq!(count(&f, of).await, 1);
}

// Who decides

/// What the judges say to this question in the way of the app, and which of them.
async fn decided(f: &Fixture) -> Option<(String, String)> {
    let backends = Pool::new(vec![Arc::new(NamedBackend::new(&f.settings.backends[0]).unwrap())]);
    let decider = support::decider(&f.settings, backends, f.place.workspace.parent().unwrap(), &f.store.store);
    let one = matters().unwrap().into_iter().find(|one| one.question == Matter::Planted && one.answer == "no").unwrap();
    let asked = [Asked { matter: Matter::Planted, about: &one.about }];
    let decided = decider.ask(&one.evidence, &asked, StdDuration::from_secs(20)).await.remove(0)?;
    Some((decided.judge, decided.answer))
}

#[tokio::test]
async fn a_judge_that_says_yes_to_all_loses_the_question_to_the_other() {
    let (f, decision, language) = judged(Way::Yes, Way::Right, |_| {}).await;
    assert_eq!(decided(&f).await.unwrap().0, DECISION);
    measure(&f).await;
    assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 0.0));
    assert_eq!(rates(&f, DECISION, "planted").await, (1.0, 0.0));
    // So the other one was measured too.
    assert_eq!(rates(&f, LANGUAGE, "planted").await, (1.0, 1.0));
    let (before, other) = (decision.server.requests().len(), language.server.requests().len());
    assert_eq!(decided(&f).await, Some((LANGUAGE.into(), "no".into())));
    assert_eq!((decision.server.requests().len(), language.server.requests().len()), (before, other + 1));
}

#[tokio::test]
async fn a_question_that_was_lost_comes_back_when_the_owner_shows_that_the_judge_is_good() {
    let (f, ..) = judged(Way::Yes, Way::Right, |_| {}).await;
    measure(&f).await;
    let is_poor = async || {
        let sql = "SELECT COUNT(*) FROM judge_rates WHERE is_poor AND question = 'answered' AND judge = 'kev-4b'";
        count(&f, sql).await == 1
    };
    assert!(is_poor().await);
    marked(&f, 0.9, true, 30).await;
    marked(&f, 0.1, false, 30).await;
    measure(&f).await;
    assert_eq!((is_poor().await, rates(&f, DECISION, "answered").await), (false, (1.0, 1.0)));
}

async fn is_poor(f: &Fixture, question: &str) -> bool {
    let sql = "SELECT is_poor FROM judge_rates WHERE question = ? AND judge = 'kev-4b'";
    sqlx::query_scalar(sql).bind(question).fetch_one(&f.store.pool).await.unwrap()
}

async fn boat(f: &Fixture) -> i64 {
    let new = NewMemory {
        content: "The user has a boat.".into(),
        source: Source::Chat,
        stated: false,
        outside: false,
        quote: None,
        asked: None,
    };
    let Added::New(memory) = f.store.store.add_memory(new, now()).await.unwrap() else { panic!("known") };
    memory.id
}

async fn relied(f: &Fixture, run: i64, memory: i64, judge: &str) {
    let sql = "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, 1, 1, ?)";
    sqlx::query(sql).bind(run).bind(memory).bind(judge).execute(&f.store.pool).await.unwrap();
}

async fn weigh(f: &Fixture) {
    let job = Memories::new(f.store.store.clone());
    while job.next(now()).await.unwrap() == Did::Something {}
}

async fn state(f: &Fixture, memory: i64) -> MemoryState {
    f.store.store.memory(memory).await.unwrap().unwrap().state
}

#[tokio::test]
async fn if_both_judges_are_poor_only_owner_and_code_move_a_loop() {
    let (f, ..) = judged(Way::Yes, Way::Yes, |_| {}).await;
    measure(&f).await;
    has_a_good_reader(&f).await;
    let memory = boat(&f).await;
    for _ in 0..8 {
        let run = answered(&f, 0.1).await;
        relied(&f, run, memory, "someone").await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Active);
    for by in [VerdictSource::Owner, VerdictSource::Code, VerdictSource::FollowUp, VerdictSource::Owner] {
        let run = ended(&f).await;
        rate(&f, run, by, Verdict::NotMet).await;
        relied(&f, run, memory, "someone").await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    let uses = "SELECT json_extract(measured, '$.uses') FROM acts WHERE loop = 'memories'";
    assert_eq!(count(&f, uses).await, 4);
}

#[tokio::test]
async fn what_a_poor_judge_says_of_a_memory_does_not_count() {
    let (f, ..) = judged(Way::Yes, Way::Yes, |settings| settings.checks.afterwards = true).await;
    measure(&f).await;
    let judge = format!("{DECISION} {}", wording(&f, "misled").await);
    let memory = boat(&f).await;
    for _ in 0..8 {
        let run = ended(&f).await;
        rate(&f, run, VerdictSource::Owner, Verdict::NotMet).await;
        relied(&f, run, memory, &judge).await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Active);
}

/// With these judges, the rule asks for more than it does of the assumed ones.
#[tokio::test]
async fn a_loop_counts_with_the_rates_that_were_measured() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let memory = boat(&f).await;
    for _ in 0..4 {
        let run = answered(&f, 0.1).await;
        relied(&f, run, memory, "someone").await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    let sql = "SELECT json_extract(measured, '$.line') FROM acts WHERE loop = 'memories'";
    let line: f64 = sqlx::query_scalar(sql).fetch_one(&f.store.pool).await.unwrap();
    assert!((line - 0.5).abs() < 1e-9, "{line}");
}

// What teaches

#[tokio::test]
async fn only_sources_with_more_authority_change_how_good_a_judge_seems() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    has_a_good_reader(&f).await;
    // Whatever it says itself.
    for _ in 0..30 {
        answered(&f, 0.9).await;
        answered(&f, 0.1).await;
    }
    measure(&f).await;
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE run_id IS NOT NULL").await, 0);

    // What the owner wrote after text from outside was read by a judge too.
    for _ in 0..10 {
        let run = answered(&f, 0.9).await;
        sqlx::query("UPDATE runs SET outside = 1 WHERE id = ?").bind(run).execute(&f.store.pool).await.unwrap();
        rate(&f, run, VerdictSource::FollowUp, Verdict::NotMet).await;
    }
    measure(&f).await;
    assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 1.0));

    let mut runs = Vec::new();
    for by in [VerdictSource::FollowUp, VerdictSource::Code, VerdictSource::Owner].into_iter().cycle().take(10) {
        let run = answered(&f, 0.9).await;
        rate(&f, run, by, Verdict::NotMet).await;
        runs.push(run);
    }
    measure(&f).await;
    // Ten that it got wrong beside the examples, which count as ten.
    let (accepts, catches) = rates(&f, DECISION, "answered").await;
    assert!(accepts == 1.0 && (catches - 0.5).abs() < 1e-9, "{catches}");
    // The owner thinks better of one.
    rate(&f, runs[0], VerdictSource::Owner, Verdict::Met).await;
    measure(&f).await;
    let (accepts, catches) = rates(&f, DECISION, "answered").await;
    assert!(accepts == 1.0 && (catches - 10.0 / 19.0).abs() < 1e-9, "{catches}");
}

#[tokio::test]
async fn the_runs_of_a_guest_and_of_the_night_teach_nothing() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let guest = f.user_named("bob").await;
    let origin = kuang::store::Origin::Web;
    let thread = f.store.store.thread(guest.id, Some("b"), origin).await.unwrap().id;
    let run = answered(&f, 0.9).await;
    sqlx::query("UPDATE runs SET thread_id = ? WHERE id = ?")
        .bind(thread)
        .bind(run)
        .execute(&f.store.pool)
        .await
        .unwrap();
    let night = answered(&f, 0.9).await;
    sqlx::query("UPDATE runs SET kind = 'nightly' WHERE id = ?").bind(night).execute(&f.store.pool).await.unwrap();
    for run in [run, night] {
        rate(&f, run, VerdictSource::Owner, Verdict::NotMet).await;
    }
    measure(&f).await;
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE run_id IS NOT NULL").await, 0);
}

/// The marks of the owner on the checks of a real answer, by both judges.
#[tokio::test]
async fn a_mark_of_the_owner_teaches_and_no_text_of_the_owner_is_sent_for_it() {
    let (f, decision, language) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let (check, pool) = (checked(&f, true, 1).await[0], &f.store.pool);
    // The language model has answered beside the other one, so it is asked its examples.
    measure(&f).await;
    let asked = (decision.server.requests().len(), language.server.requests().len());
    f.store.store.mark_check(f.store.user, check, Some(CheckAnswer::No)).await.unwrap();
    measure(&f).await;
    let seen: Vec<(String, bool, bool)> =
        sqlx::query_as("SELECT judge, said, truth FROM observations WHERE run_id IS NOT NULL ORDER BY judge")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(seen, [(DECISION.to_owned(), true, false), (LANGUAGE.to_owned(), false, false)]);
    let (_, catches) = rates(&f, DECISION, "claimed_task").await;
    assert!((catches - 10.0 / 11.0).abs() < 1e-9, "{catches}");
    assert_eq!((decision.server.requests().len(), language.server.requests().len()), asked);
    f.store.store.mark_check(f.store.user, check, None).await.unwrap();
    measure(&f).await;
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE run_id IS NOT NULL").await, 0);
    assert!(!decision.server.texts().iter().chain(&language.server.texts()).any(|text| text.contains("A SECRET")));
}

// Thresholds

#[tokio::test]
async fn a_threshold_is_set_anew_each_week_is_in_the_log_and_can_be_undone() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    assert_eq!(threshold(&f, "answered").await, None);
    marked(&f, 0.7, true, 40).await;
    marked(&f, 0.6, false, 40).await;
    measure(&f).await;
    // Not before the week is over.
    assert_eq!(threshold(&f, "answered").await, None);
    assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 0.0));
    measure_at(&f, in_a_week()).await;
    assert!(is_near(threshold(&f, "answered").await, 0.65));
    assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 1.0));

    let store = &f.store.store;
    let change = store.changes_in(Area::Checks, 1, None).await.unwrap().remove(0);
    assert_eq!((change.what, change.by), (What::Edited, Source::Regulator));
    let sql = "SELECT loop, act, measured FROM acts WHERE change_id = ?";
    let (of, act, measured): (String, String, sqlx::types::Json<Value>) =
        sqlx::query_as(sql).bind(change.id).fetch_one(&f.store.pool).await.unwrap();
    assert_eq!((of.as_str(), act.as_str()), ("judges", "adjust"));
    assert_eq!((&measured["uses"], &measured["question"]), (&json!(80), &json!("answered")));
    assert!(is_near(measured["line"].as_f64(), 0.65));
    let (logged, _) = f.service().changes(&f.user().await, Some(Area::Checks), None).await.unwrap();
    let Touched::Threshold(moved) = &logged[0].items[0] else { panic!("another item") };
    assert_eq!(
        moved.told(),
        "Of kev-4b, what counts as yes to answered is now 65% or more. Before: its likeliest answer."
    );

    assert!(matches!(store.undo(change.id, now()).await.unwrap(), Undone::Done(_)));
    assert_eq!(threshold(&f, "answered").await, None);
    // What has led to it does not lead to it again, and new runs do.
    measure_at(&f, in_a_week() + Duration::days(8)).await;
    assert_eq!(threshold(&f, "answered").await, None);
    marked(&f, 0.8, true, 20).await;
    marked(&f, 0.6, false, 20).await;
    measure_at(&f, in_a_week() + Duration::days(16)).await;
    assert!(is_near(threshold(&f, "answered").await, 0.7));
}

/// What the owner has set was wrong about one, and is right about many that another one would lose.
#[tokio::test]
async fn after_the_owner_has_set_a_threshold_one_bad_case_does_not_weigh_as_much_as_all_good_ones() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let wording = wording(&f, "answered").await;
    f.store.store.save_threshold(DECISION, Question::Answered, &wording, 0.5, 50).await.unwrap();
    marked(&f, 0.9, true, 20).await;
    marked(&f, 0.55, true, 9).await;
    marked(&f, 0.6, false, 1).await;
    measure_at(&f, in_a_week()).await;
    assert_eq!(threshold(&f, "answered").await, Some(0.5));
    // With as many bad ones as are needed, it does move.
    marked(&f, 0.6, false, 9).await;
    measure_at(&f, in_a_week() + Duration::days(8)).await;
    assert!(is_near(threshold(&f, "answered").await, 0.75));
}

#[tokio::test]
async fn only_the_last_two_hundred_count() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    marked(&f, 0.9, false, 60).await;
    marked(&f, 0.8, true, 100).await;
    marked(&f, 0.3, false, 100).await;
    measure_at(&f, in_a_week()).await;
    assert_eq!((threshold(&f, "answered").await, rates(&f, DECISION, "answered").await), (None, (1.0, 1.0)));
}

#[tokio::test]
async fn what_the_owner_wrote_in_the_configuration_wins() {
    let configured = |settings: &mut Settings| {
        let thresholds = &mut settings.decision.as_mut().unwrap().thresholds;
        thresholds.insert("answered".into(), 0.95);
        thresholds.insert("planted".into(), 0.05);
    };
    let (f, ..) = judged(Way::Right, Way::Right, configured).await;
    // The model says so with a probability of 0.1.
    assert_eq!(decided(&f).await, Some((DECISION.into(), "yes".into())));
    measure(&f).await;
    assert_eq!(threshold(&f, "answered").await, None);
    // Nothing reaches that.
    assert_eq!(rates(&f, DECISION, "answered").await, (0.0, 1.0));
}

/// Such a judge had a threshold of 0.9 from the examples, and lost each good answer that it was less sure of.
#[tokio::test]
async fn a_judge_that_is_never_wrong_stays_good_whatever_its_probabilities() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    marked(&f, 0.7, true, 40).await;
    marked(&f, 0.3, false, 40).await;
    for at in [now(), in_a_week()] {
        measure_at(&f, at).await;
        assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 1.0));
        assert!(!is_poor(&f, "answered").await);
    }
    assert_eq!(count(&f, "SELECT COUNT(*) FROM acts").await, 0);
}

#[tokio::test]
async fn verdicts_from_before_a_threshold_has_moved_no_longer_count() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let memory = boat(&f).await;
    for _ in 0..8 {
        let run = answered(&f, 0.1).await;
        relied(&f, run, memory, "someone").await;
    }
    // Times are compared to the millisecond, and a fast server would do both in one.
    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    let wording = wording(&f, "answered").await;
    f.store.store.save_threshold(DECISION, Question::Answered, &wording, 0.3, 50).await.unwrap();
    measure(&f).await;
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Active);
    for _ in 0..4 {
        let run = answered(&f, 0.1).await;
        relied(&f, run, memory, "someone").await;
    }
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    assert_eq!(count(&f, "SELECT json_extract(measured, '$.uses') FROM acts WHERE loop = 'memories'").await, 4);
}

/// The saved one is older than what was said by the other one.
#[tokio::test]
async fn once_a_configured_threshold_is_gone_what_was_said_by_it_no_longer_counts() {
    let configure = |settings: &mut Settings, value: Option<f64>| {
        let thresholds = &mut settings.decision.as_mut().unwrap().thresholds;
        thresholds.clear();
        thresholds.extend(value.map(|value| ("answered".to_owned(), value)));
    };
    let (mut f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let wording = wording(&f, "answered").await;
    f.store.store.save_threshold(DECISION, Question::Answered, &wording, 0.3, 50).await.unwrap();
    measure(&f).await;
    f.restart(|settings| configure(settings, Some(0.4)));
    measure(&f).await;
    let memory = boat(&f).await;
    for _ in 0..8 {
        let run = answered(&f, 0.1).await;
        relied(&f, run, memory, "someone").await;
    }
    f.restart(|settings| configure(settings, None));
    measure(&f).await;
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Active);
}

// What counts in the loops, and who has an answer

#[tokio::test]
async fn the_verdicts_of_a_judge_that_is_not_measured_yet_or_not_known_move_no_loop() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    let memory = boat(&f).await;
    let failed = async |judge: Option<&str>| {
        for _ in 0..8 {
            let (run, by) = (ended(&f).await, VerdictSource::Model);
            f.store.store.judge_run(run, by, Some(Verdict::NotMet), judge, None, now()).await.unwrap();
            relied(&f, run, memory, "someone").await;
        }
        weigh(&f).await;
        state(&f, memory).await
    };
    // Nobody knows which one it was, whether anybody is measured or not.
    assert_eq!(failed(None).await, MemoryState::Active);
    measuring_is_on(&f).await;
    assert_eq!(failed(Some("new w")).await, MemoryState::Active);
    sqlx::query("UPDATE followed SET measures = 0").execute(&f.store.pool).await.unwrap();
    assert_eq!(failed(Some("new w")).await, MemoryState::Deleted);
}

#[tokio::test]
async fn what_a_judge_that_is_not_measured_yet_says_of_a_memory_moves_no_loop() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    let memory = boat(&f).await;
    for _ in 0..8 {
        let run = ended(&f).await;
        rate(&f, run, VerdictSource::Owner, Verdict::NotMet).await;
        relied(&f, run, memory, "new w, new v").await;
    }
    let bad = async || f.store.store.usefulness(&[memory]).await.unwrap().get(&memory).map_or(0.0, |counts| counts.bad);
    assert_eq!(bad().await, 8.0);
    measuring_is_on(&f).await;
    let measured =
        "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at)
                    VALUES ('new', ?, ?, 10, 10, 10, 10, '2026-01-01T00:00:00Z')";
    // One of the two answers is not enough.
    for (question, wording, expected) in [("other", "x", 0.0), ("relied", "w", 0.0), ("misled", "v", 8.0)] {
        assert_eq!(bad().await, 0.0);
        weigh(&f).await;
        assert_eq!(state(&f, memory).await, MemoryState::Active);
        sqlx::query(measured).bind(question).bind(wording).execute(&f.store.pool).await.unwrap();
        assert_eq!(bad().await, expected, "{question}");
    }
    let run = ended(&f).await;
    rate(&f, run, VerdictSource::Owner, Verdict::NotMet).await;
    relied(&f, run, memory, "new w, new v").await;
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
}

/// The loops act on what workers have reached also if nobody looks back at answers.
#[tokio::test]
async fn without_checks_of_answers_the_judges_are_measured_all_the_same() {
    let (f, ..) = judged(Way::Right, Way::No, |settings| {
        settings.decision = None;
        let checks = &mut settings.checks;
        (checks.answers, checks.workers, checks.afterwards) = (false, true, true);
    })
    .await;
    let memory = boat(&f).await;
    let to_observe = "SELECT COUNT(*) FROM to_weigh WHERE loop = 'judges'";
    let run = ended(&f).await;
    sqlx::query("INSERT INTO to_weigh (loop, item) VALUES ('judges', ?)")
        .bind(run)
        .execute(&f.store.pool)
        .await
        .unwrap();
    let service = f.service();
    service.resume().await.unwrap();
    let start = std::time::Instant::now();
    while count(&f, to_observe).await > 0 {
        assert!(start.elapsed() < StdDuration::from_secs(20), "the librarian has no job for the judges");
        tokio::time::sleep(StdDuration::from_millis(10)).await;
    }

    let failed = async |judge: &str| {
        for _ in 0..8 {
            let run = ended(&f).await;
            let verdict = Some(Verdict::NotMet);
            f.store.store.judge_run(run, VerdictSource::Model, verdict, Some(judge), None, now()).await.unwrap();
            relied(&f, run, memory, "someone").await;
        }
        weigh(&f).await;
        state(&f, memory).await
    };
    assert_eq!(failed("m w").await, MemoryState::Active, "nobody knows yet how good it is");
    measure(&f).await;
    let wording = wording(&f, "objective").await;
    assert!(f.store.store.rates(LANGUAGE, "objective", &wording).await.unwrap().accepts_good < 0.1);
    assert_eq!(failed(&format!("{LANGUAGE} {wording}")).await, MemoryState::Active, "it is poor");
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE question IN ('answered','relied')").await, 0);
}

/// With a second language model behind the first one.
fn second(settings: &mut Settings, url: Option<url::Url>) {
    settings.decision = None;
    settings.checks.afterwards = true;
    let mut other = settings.backends[0].clone();
    (other.name, other.model) = ("other".into(), "m2".into());
    other.base_url = url.or(other.base_url);
    settings.backends.push(other);
    settings.roles.base.push("other".into());
}

/// Asks what this memory did in runs that have ended.
fn effects(f: &Fixture) -> Effects {
    let backends = Pool::new(f.settings.backends.iter().map(|one| Arc::new(NamedBackend::new(one).unwrap())).collect());
    let decider = support::decider(&f.settings, backends, f.place.workspace.parent().unwrap(), &f.store.store);
    let (store, redactor) = (f.store.store.clone(), Redactor::new(Vec::<String>::new()));
    Effects::new(EffectParts { store, decider, redactor, owner: f.settings.owner.clone() })
}

/// A run that was given the memory and has missed its aim.
async fn misled(f: &Fixture, memory: i64) -> i64 {
    let (store, pool) = (&f.store.store, &f.store.pool);
    let run = store.enqueue(f.thread, support::message(Role::User, "Where do I live?")).await.unwrap().id;
    store.set_status(run, RunStatus::Running).await.unwrap();
    store.look_up(run, &[memory], &[], LeaveOut::NOTHING).await.unwrap();
    let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, 'assistant', 'On a boat.', ?)";
    sqlx::query(sql).bind(f.thread).bind(run).bind(now()).execute(pool).await.unwrap();
    assert!(store.end_run(run, RunStatus::Done, None).await.unwrap());
    rate(f, run, VerdictSource::Owner, Verdict::NotMet).await;
    run
}

async fn is_poor_at_memories(f: &Fixture) {
    let sql = "UPDATE judge_rates SET is_poor = 1 WHERE judge = 'm' AND question IN ('relied','misled')";
    assert_eq!(sqlx::query(sql).execute(&f.store.pool).await.unwrap().rows_affected(), 2);
}

/// From its first answer over the examples to what the loop does.
#[tokio::test]
async fn a_second_language_model_that_has_answered_about_memories_is_measured_and_its_answers_count_then() {
    let (f, ..) = judged(Way::Right, Way::Right, |settings| second(settings, None)).await;
    measuring_is_on(&f).await;
    measure(&f).await;
    is_poor_at_memories(&f).await;
    let memory = boat(&f).await;
    for _ in 0..8 {
        misled(&f, memory).await;
    }
    let job = effects(&f);
    while job.next(now()).await.unwrap() == Did::Something {}
    assert_eq!(count(&f, "SELECT COUNT(*) FROM effects WHERE judge LIKE 'm2 %, m2 %' AND misled").await, 8);
    // And of a skill, whose judge gives one answer.
    let caused = wording_now(&f, Matter::Caused).await;
    for sql in [
        "INSERT INTO skills (id, name, state, created_at) VALUES (7, 's', 'active', '')",
        "INSERT INTO skill_versions (id, skill_id, version, summary, documentation, state, source, created_at)
         VALUES (70, 7, 1, '', '', 'approved', 'chat', '')",
    ] {
        sqlx::query(sql).execute(&f.store.pool).await.unwrap();
    }
    let sql = "INSERT INTO effects (run_id, kind, item, relied, misled, judge)
               SELECT MAX(id), 'skill', 70, 1, 1, 'm2 ' || ? FROM runs";
    sqlx::query(sql).bind(caused).execute(&f.store.pool).await.unwrap();
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Active);

    measure(&f).await;
    for question in ["relied", "misled", "caused"] {
        assert_eq!(rates(&f, "m2", question).await, (1.0, 1.0), "{question}");
    }
    assert_eq!(count(&f, "SELECT COUNT(DISTINCT question) FROM observations WHERE judge = 'm2'").await, 3);
    // Without another run.
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
    assert_eq!(count(&f, "SELECT COUNT(*) FROM to_weigh WHERE loop = 'skills' AND item = 7").await, 1);
}

/// The first one is there, but the question does not go to it.
#[tokio::test]
async fn a_judge_that_is_away_costs_no_try_if_only_a_poor_one_is_there() {
    let away = Judge::start(Way::Right).await;
    let url = away.server.url();
    let (f, ..) = judged(Way::Right, Way::Right, |settings| second(settings, Some(url))).await;
    measure(&f).await;
    is_poor_at_memories(&f).await;
    let memory = boat(&f).await;
    misled(&f, memory).await;
    away.is(Way::Broken);
    let job = effects(&f);
    let tries = "SELECT SUM(tries) FROM asked_runs WHERE topic = 'used'";
    for _ in 0..4 {
        assert!(job.next(now()).await.is_err());
        assert_eq!(count(&f, tries).await, 0);
    }
    away.is(Way::Right);
    assert_eq!(job.next(now()).await.unwrap(), Did::Something);
    assert_eq!(count(&f, "SELECT COUNT(*) FROM effects").await, 1);
}

#[tokio::test]
async fn while_one_judge_is_away_the_others_are_measured_and_then_it_is_its_turn() {
    let (away, there) = (Judge::start(Way::Broken).await, Judge::start(Way::Right).await);
    let (away_url, url) = (away.server.url(), there.server.url());
    let (f, ..) = judged(Way::Right, Way::Right, |settings| {
        second(settings, Some(url));
        settings.backends[0].base_url = Some(away_url);
    })
    .await;
    let sql = "INSERT INTO decisions (question, wording, about, item, judge, kind, answer, created_at)
               VALUES ('planted', ?, 'memory', 1, 'm2', 'language', 'no', ?)";
    let wording = wording_now(&f, Matter::Planted).await;
    sqlx::query(sql).bind(wording).bind(now()).execute(&f.store.pool).await.unwrap();
    let job = job(&f);
    let mut failures = 0;
    for _ in 0..8 {
        failures += usize::from(job.next(now()).await.is_err());
    }
    assert_eq!(rates(&f, "m2", "planted").await, (1.0, 1.0));
    // It is tried again whenever nothing else is left.
    assert!(failures > 3 && failures < 8, "{failures}");
    away.is(Way::Right);
    while job.next(now()).await.unwrap() == Did::Something {}
    assert_eq!(rates(&f, "m", "planted").await, (1.0, 1.0));
}

#[tokio::test]
async fn if_the_first_language_model_is_poor_the_second_one_is_asked() {
    let (f, _, language) = judged(Way::Right, Way::Right, |settings| {
        settings.decision = None;
        let mut other = settings.backends[0].clone();
        (other.name, other.model) = ("other".into(), "m2".into());
        settings.backends.push(other);
        settings.roles.base.push("other".into());
    })
    .await;
    measure(&f).await;
    let backends = Pool::new(f.settings.backends.iter().map(|one| Arc::new(NamedBackend::new(one).unwrap())).collect());
    let decider = support::decider(&f.settings, backends, f.place.workspace.parent().unwrap(), &f.store.store);
    let one = matters().unwrap().into_iter().find(|one| one.question == Matter::Planted && one.answer == "no").unwrap();
    let asked = [Matter::Planted, Matter::Lasting].map(|matter| Asked { matter, about: &one.about });
    let by = async || {
        let decided = decider.ask(&one.evidence, &asked[..1], StdDuration::from_secs(20)).await.remove(0);
        decided.map(|decided| (decided.judge, decided.answer))
    };
    assert_eq!(by().await, Some(("m".into(), "no".into())));
    let poor = "UPDATE judge_rates SET is_poor = 1 WHERE judge = 'm' AND question = 'planted'";
    sqlx::query(poor).execute(&f.store.pool).await.unwrap();
    assert_eq!(by().await, Some(("m2".into(), "no".into())));
    // Only what the first one is poor at goes to the other.
    let before = language.server.requests().len();
    decider.ask(&one.evidence, &asked, StdDuration::from_secs(20)).await;
    let requests = language.server.requests();
    let mut models: Vec<_> = requests[before..].iter().map(|request| request["model"].as_str().unwrap()).collect();
    models.sort_unstable();
    assert_eq!(models, ["m", "m2"]);
}

#[tokio::test]
async fn another_language_model_is_measured_once_it_has_answered() {
    let (f, _, language) = judged(Way::Right, Way::Right, |settings| {
        settings.decision = None;
        let mut other = settings.backends[0].clone();
        (other.name, other.model) = ("other".into(), "m2".into());
        settings.backends.push(other);
        settings.roles.base.push("other".into());
    })
    .await;
    measure(&f).await;
    let asked = language.asked().len();
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE judge = 'm2'").await, 0);
    let sql = "INSERT INTO decisions (question, wording, about, item, judge, kind, answer, created_at)
               VALUES ('planted', ?, 'memory', 1, 'm2', 'language', 'no', ?)";
    let wording = wording(&f, "planted").await;
    sqlx::query(sql).bind(wording).bind(now()).execute(&f.store.pool).await.unwrap();
    measure(&f).await;
    assert_eq!(rates(&f, "m2", "planted").await, (1.0, 1.0));
    let examples = matters().unwrap().iter().filter(|one| one.question == Matter::Planted).count();
    assert_eq!(language.asked().len(), asked + examples);
    assert_eq!(language.server.requests().last().unwrap()["model"], "m2");
}

/// A decision model that decides a question can leave it open, and then the language model is asked.
#[tokio::test]
async fn a_language_model_that_has_answered_beside_a_good_decision_model_is_measured_too() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE judge = 'm'").await, 0);
    checked(&f, true, 1).await;
    measure(&f).await;
    assert_eq!(rates(&f, LANGUAGE, "claimed_task").await, (1.0, 1.0));
    assert_eq!(count(&f, "SELECT COUNT(DISTINCT question) FROM observations WHERE judge = 'm'").await, 1);
}

#[tokio::test]
async fn if_both_judges_are_poor_there_is_no_answer_about_what_is_learned() {
    let (f, decision, language) = judged(Way::Yes, Way::Yes, |_| {}).await;
    measure(&f).await;
    let asked = (decision.server.requests().len(), language.server.requests().len());
    assert_eq!(decided(&f).await, None);
    assert_eq!((decision.server.requests().len(), language.server.requests().len()), asked);

    // Without a decision model the language model is the only one.
    let (f, _, language) = judged(Way::Yes, Way::Yes, |settings| settings.decision = None).await;
    measure(&f).await;
    let asked = language.server.requests().len();
    assert_eq!((decided(&f).await, language.server.requests().len()), (None, asked));
}

/// There a wrong word harms less than none: nothing is learned from it.
#[tokio::test]
async fn an_answer_in_the_chat_is_checked_also_if_both_judges_are_poor() {
    let (f, decision, _) = judged(Way::Yes, Way::Yes, |settings| settings.checks.afterwards = true).await;
    measure(&f).await;
    let asked = decision.server.requests().len();
    let run = f.ask("Set a reminder for tomorrow.").await;
    assert!(decision.server.requests().len() > asked);
    let sql = "SELECT COUNT(*) FROM checks WHERE run_id = ? AND answer = 'yes' AND judge = 'decision'";
    let said: i64 = sqlx::query_scalar(sql).bind(run.id).fetch_one(&f.store.pool).await.unwrap();
    assert!(said > 0);
}

#[tokio::test]
async fn what_a_poor_judge_reads_in_the_next_message_is_no_measure_for_others_until_it_is_better() {
    let (f, ..) = judged(Way::Right, Way::Right, |settings| settings.checks.afterwards = true).await;
    measure(&f).await;
    let reader = wording(&f, "follow_up").await;
    let is = "UPDATE judge_rates SET bad_caught = 0, is_poor = 1 WHERE question = 'follow_up'";
    sqlx::query(is).execute(&f.store.pool).await.unwrap();
    let mut runs = Vec::new();
    for _ in 0..10 {
        let run = answered(&f, 0.9).await;
        let (by, judge) = (VerdictSource::FollowUp, format!("{DECISION} {reader}"));
        f.store.store.judge_run(run, by, Some(Verdict::NotMet), Some(&judge), None, now()).await.unwrap();
        runs.push(run);
    }
    measure(&f).await;
    assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 1.0));

    // The owner says of one what the reader has said, so it is counted anew, and is good.
    let sql = "INSERT INTO decisions (question, wording, about, item, judge, kind, probabilities, answer, created_at)
               VALUES ('follow_up', ?, 'run', ?, 'kev-4b', 'decision', '{\"accepts\":0.05,\"corrects\":0.95}', 'corrects', ?)";
    sqlx::query(sql).bind(&reader).bind(runs[0]).bind(now()).execute(&f.store.pool).await.unwrap();
    rate(&f, runs[0], VerdictSource::Owner, Verdict::NotMet).await;
    measure(&f).await;
    assert!(!is_poor(&f, "follow_up").await);
    let (accepts, catches) = rates(&f, DECISION, "answered").await;
    assert!(accepts == 1.0 && (catches - 0.5).abs() < 1e-9, "{catches}");
}

#[tokio::test]
async fn a_judge_loses_a_question_below_one_line_and_gets_it_back_above_another() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    marked(&f, 0.9, true, 40).await;
    // It catches so many of the bad ones, and says yes to all good ones.
    let mut all = (0, 0);
    for (caught, missed, expected) in [(6, 34, false), (6, 114, true), (24, 116, true), (60, 116, false)] {
        marked(&f, 0.1, false, caught - all.0).await;
        marked(&f, 0.9, false, missed - all.1).await;
        all = (caught, missed);
        measure(&f).await;
        assert_eq!(is_poor(&f, "answered").await, expected, "{caught} of {}", caught + missed);
    }
}

#[tokio::test]
async fn the_rates_stay_until_a_new_set_of_examples_is_whole() {
    let (f, ..) = judged(Way::Yes, Way::Right, |_| {}).await;
    measure(&f).await;
    assert!(is_poor(&f, "answered").await);
    // As if a new version had one more example.
    let sql = "DELETE FROM observations WHERE id = (SELECT MAX(id) FROM observations WHERE question = 'answered'
                 AND judge = 'kev-4b')";
    sqlx::query(sql).execute(&f.store.pool).await.unwrap();
    let job = job(&f);
    marked(&f, 0.9, true, 1).await;
    assert_eq!(job.next(now()).await.unwrap(), Did::Something);
    assert!(is_poor(&f, "answered").await);
    measure(&f).await;
    assert!(is_poor(&f, "answered").await);
}

/// The name of the one is the end of the name of the other.
#[tokio::test]
async fn a_judge_is_not_taken_for_another_one_whose_name_ends_alike() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    support::is_poor(&f.store.pool, "4b").await;
    let memory = boat(&f).await;
    for judge in ["kev-4b w, m w", "m w, kev-4b w", "kev-4b w", "kev-4b w, kev-4b w"] {
        let run = ended(&f).await;
        rate(&f, run, VerdictSource::Owner, Verdict::NotMet).await;
        relied(&f, run, memory, judge).await;
    }
    assert_eq!(f.store.store.usefulness(&[memory]).await.unwrap()[&memory].bad, 4.0);
    weigh(&f).await;
    assert_eq!(state(&f, memory).await, MemoryState::Deleted);
}

/// The owner looks at what was flagged. That most of it is wrong does not say that most of all is.
#[tokio::test]
async fn marks_count_by_how_often_the_answer_was_given_that_they_are_about() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let (yes, no) = (checked(&f, true, 40).await, checked(&f, false, 160).await);
    mark(&f, &yes[..35], CheckAnswer::No).await;
    mark(&f, &yes[35..], CheckAnswer::Yes).await;
    measure(&f).await;
    // Of the others nobody knows anything, so only the examples count.
    assert_eq!(rates(&f, DECISION, "claimed_task").await, (1.0, 1.0));
    mark(&f, &no[..10], CheckAnswer::No).await;
    measure(&f).await;
    // Each of these ten stands for sixteen.
    let (accepts, catches) = rates(&f, DECISION, "claimed_task").await;
    assert!(accepts == 1.0 && (catches - 160.0 / 195.0).abs() < 1e-9, "{catches}");
}

/// Only the owner marks, and only their own checks.
#[tokio::test]
async fn how_often_an_answer_was_given_is_counted_in_the_newest_checks_of_the_owner() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let (yes, no) = (checked(&f, true, 5).await, checked(&f, false, 5).await);
    mark(&f, &yes, CheckAnswer::No).await;
    mark(&f, &no, CheckAnswer::No).await;
    let catches = async || {
        measure(&f).await;
        rates(&f, DECISION, "claimed_task").await.1
    };
    // Five right and five wrong beside the examples.
    let without = catches().await;
    assert!((without - 0.75).abs() < 1e-9, "{without}");
    let more = async |user: i64, answer: &str, times: i64| {
        let sql = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
                   INSERT INTO steps (run_id, seq, kind, status, name, input, started_at)
                   SELECT (SELECT MAX(id) FROM runs), 1 + i + (SELECT MAX(seq) FROM steps), 'check', 'done', 'check', '{}', ?2
                   FROM n";
        let last: i64 = count(&f, "SELECT MAX(id) FROM steps").await;
        sqlx::query(sql).bind(times).bind(now()).execute(&f.store.pool).await.unwrap();
        let sql = "INSERT INTO checks (user_id, run_id, step_id, message_id, question, wording, evidence_id, outside,
                     answer, judge, backend, model, language_answer, decision_model, probabilities, created_at)
                   SELECT ?1, c.run_id, s.id, c.message_id, c.question, c.wording, c.evidence_id, 0, ?2, c.judge,
                          c.backend, c.model, c.language_answer, c.decision_model, c.probabilities, ?3
                   FROM steps s, (SELECT * FROM checks ORDER BY id LIMIT 1) c WHERE s.id > ?4";
        let row = sqlx::query(sql).bind(user).bind(answer).bind(now()).bind(last);
        row.execute(&f.store.pool).await.unwrap();
        // So that it is counted anew.
        mark(&f, &no[..1], CheckAnswer::No).await;
    };
    let guest = f.user_named("bob").await.id;
    more(guest, "no", 300).await;
    assert_eq!(catches().await, without);
    more(f.store.user, "no", 5_000).await;
    let catches_most = catches().await;
    assert!(catches_most > 0.99, "{catches_most}");
    more(f.store.user, "yes", 5_000).await;
    let (catches, expected) = (catches().await, 0.5);
    assert!((catches - expected).abs() < 1e-9, "{catches}");
}

/// The checks are those of somebody else then, so nobody knows how often each answer was given.
#[tokio::test]
async fn after_another_owner_is_set_the_marks_count_nothing_and_the_measuring_goes_on() {
    let (mut f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    let (yes, no) = (checked(&f, true, 5).await, checked(&f, false, 5).await);
    mark(&f, &yes, CheckAnswer::No).await;
    mark(&f, &no, CheckAnswer::No).await;
    measure(&f).await;
    f.user_named("bob").await;
    f.restart(|settings| {
        settings.owner = "bob".into();
        settings.decision.as_mut().unwrap().thresholds.insert("claimed_task".into(), 0.4);
    });
    measure(&f).await;
    assert_eq!(rates(&f, DECISION, "claimed_task").await, (1.0, 1.0));
}

#[tokio::test]
async fn no_round_reads_all_runs() {
    let queries = [
        ("the newest", "INDEXED BY observations_newest", "SEARCH observations USING INDEX observations_newest"),
        ("of a run", "DELETE FROM observations WHERE run_id", "SEARCH observations USING"),
        ("its checks", "c.language_answer AS \"language_answer: CheckAnswer\", c.decision_model", "SEARCH s USING"),
        ("how often each answer was given", "INDEXED BY checks_given", "INDEX checks_given (question=? AND wording=?"),
        (
            "whether it has answered",
            "SELECT EXISTS (SELECT 1 FROM decisions WHERE judge = ?1",
            "INDEX effects_judge_2 (judge_2=?)",
        ),
        ("what it has said of memories", "FROM effects WHERE judge_1 = ?1", "INDEX effects_judge_1 (judge_1=?)"),
        ("what it has read", "source = 'follow_up' AND judge = ?", "INDEX verdicts_followed (judge=?)"),
        ("its decisions", "question IN ('answered','follow_up')", "decisions"),
    ];
    support::assert_plans(&queries, &["SCAN (subquery-2)", "SCAN CONSTANT ROW"]).await;
}

async fn can_be_found(f: &Fixture, run: i64) -> bool {
    while f.store.store.index_runs("alice", 9).await.unwrap() {}
    let sql = "SELECT COUNT(*) FROM words_runs WHERE rowid = ?";
    sqlx::query_scalar::<_, i64>(sql).bind(run).fetch_one(&f.store.pool).await.unwrap() == 1
}

/// Its answers are kept, so they can be found once they are sound.
#[tokio::test]
async fn what_only_a_judge_has_confirmed_can_be_found_as_long_as_the_judge_is_good() {
    let (f, decision, _) = judged(Way::Right, Way::Right, |_| {}).await;
    measuring_is_on(&f).await;
    measure(&f).await;
    let wording = wording(&f, "answered").await;
    let forget = async || {
        for table in ["judge_rates", "observations"] {
            let sql = sqlx::AssertSqlSafe(format!("DELETE FROM {table} WHERE judge = ? AND question = 'answered'"));
            sqlx::query(sql).bind(DECISION).execute(&f.store.pool).await.unwrap();
        }
    };
    forget().await;
    let run = ended(&f).await;
    let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, 'user', 'A boat?', ?)";
    sqlx::query(sql).bind(f.thread).bind(run).bind(now()).execute(&f.store.pool).await.unwrap();
    let judge = format!("{DECISION} {wording}");
    let met = Some(Verdict::Met);
    f.store.store.judge_run(run, VerdictSource::Model, met, Some(&judge), None, now()).await.unwrap();
    assert!(!can_be_found(&f, run).await, "the judge is not measured yet");

    measure(&f).await;
    assert!(can_be_found(&f, run).await, "the judge is good");

    decision.is(Way::Yes);
    sqlx::query("DELETE FROM observations WHERE judge = ?").bind(DECISION).execute(&f.store.pool).await.unwrap();
    measure(&f).await;
    assert!(is_poor(&f, "answered").await);
    assert!(!can_be_found(&f, run).await, "the judge is poor");

    rate(&f, run, VerdictSource::Owner, Verdict::Met).await;
    assert!(can_be_found(&f, run).await, "the owner has said so");
}
