//! How the judges are measured, and what follows from that: thresholds, who decides a question, and what no loop counts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use kuang::checks::{Asked, Matter};
use kuang::config::{DecisionFormat, DecisionSettings, Settings};
use kuang::eval::checks::{matters, starters};
use kuang::evolution::loops::judges::{Judges, JudgesParts};
use kuang::evolution::loops::memories::Memories;
use kuang::evolution::odds::Rates;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::service::learned::Touched;
use kuang::store::changes::{Area, Source, Undone, What};
use kuang::store::memories::{Added, MemoryState, NewMemory};
use kuang::store::{CheckAnswer, Question, Verdict, VerdictSource};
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
    /// Nobody can use it.
    Nothing,
    Broken,
    Silent,
}

impl Way {
    const ALL: [Self; 5] = [Self::Right, Self::Yes, Self::Nothing, Self::Broken, Self::Silent];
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
            let said = found.map(|one| answer(way == Way::Yes, one)).filter(|_| way != Way::Nothing);
            let said = said.or_else(|| (way == Way::Yes).then(|| "yes".to_owned()));
            let reply = if is_decision {
                let answer = match (&said, found) {
                    (None, _) => json!({"type": "refusal"}),
                    (Some(said), Some(one)) if one.4 != ["yes", "no"] => {
                        let of: Map<_, _> =
                            one.4.iter().map(|a| (a.clone(), json!(if a == said { 0.9 } else { 0.05 }))).collect();
                        json!({"type": "choice", "probabilities": of})
                    }
                    (Some(said), _) => json!({"type": "noul", "noul": if said == "yes" { 0.9 } else { 0.1 }}),
                };
                Reply::Status(200, json!({"answers": {name: answer}}).to_string())
            } else {
                let of_check = json!({"quote": "", "reason": "", "verdict": said, "answer": said});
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
    let backends = || Pool::new(vec![Arc::new(NamedBackend::new(&f.settings.backends[0]).unwrap())]);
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
    f.store.store.judge_run(run, by, Some(verdict), None, None, now()).await.unwrap();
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
    let (f, decision, language) = judged(Way::Right, Way::Right, everything).await;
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
        assert_eq!(threshold(&f, question.as_str()).await, Some(0.9), "{question}");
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
    assert_eq!(count(&f, "SELECT COUNT(*) FROM observations WHERE said IS NOT NULL").await, 0);
    // Nothing is known of it, so what is assumed counts.
    assert_eq!(rates(&f, DECISION, "answered").await, (Rates::ASSUMED.accepts_good, Rates::ASSUMED.catches_bad));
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
    let (mut f, decision, _) = judged(Way::Right, Way::Right, |_| {}).await;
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
    let wording = wording(&f, "claimed_task").await;
    let run = ended(&f).await;
    let (pool, at) = (&f.store.pool, now());
    let sql =
        "INSERT INTO messages (thread_id, run_id, role, content, created_at) VALUES (?, ?, 'assistant', 'Yes', ?)";
    let message = sqlx::query(sql).bind(f.thread).bind(run).bind(at).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO steps (run_id, seq, kind, status, name, input, started_at)
               VALUES (?, 1, 'check', 'done', 'check', '{}', ?)";
    let step = sqlx::query(sql).bind(run).bind(at).execute(pool).await.unwrap().last_insert_rowid();
    let sql = "INSERT INTO evidence (step_id, text) VALUES (?, 'A SECRET OF THE OWNER')";
    let evidence = sqlx::query(sql).bind(step).execute(pool).await.unwrap().last_insert_rowid();
    let sql =
        "INSERT INTO checks (user_id, run_id, step_id, message_id, question, wording, evidence_id, outside, answer,
                 judge, backend, model, language_answer, decision_model, probabilities, created_at)
               VALUES (?, ?, ?, ?, 'claimed_task', ?, ?, 0, 'yes', 'decision', 'local', 'm', 'no', 'kev-4b',
                 '{\"yes\":0.9}', ?)";
    let row = sqlx::query(sql).bind(f.store.user).bind(run).bind(step).bind(message).bind(&wording).bind(evidence);
    let check = row.bind(at).execute(pool).await.unwrap().last_insert_rowid();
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
    assert_eq!(threshold(&f, "answered").await, Some(0.9));
    marked(&f, 0.7, true, 40).await;
    marked(&f, 0.6, false, 40).await;
    measure(&f).await;
    // Not before the week is over.
    assert_eq!(threshold(&f, "answered").await, Some(0.9));
    assert_eq!(rates(&f, DECISION, "answered").await, (0.0, 1.0));
    measure_at(&f, in_a_week()).await;
    assert_eq!(threshold(&f, "answered").await, Some(0.7));
    assert_eq!(rates(&f, DECISION, "answered").await, (1.0, 1.0));

    let store = &f.store.store;
    let change = store.changes_in(Area::Checks, 1, None).await.unwrap().remove(0);
    assert_eq!((change.what, change.by), (What::Edited, Source::Regulator));
    let sql = "SELECT loop, act, measured FROM acts WHERE change_id = ?";
    let (of, act, measured): (String, String, sqlx::types::Json<Value>) =
        sqlx::query_as(sql).bind(change.id).fetch_one(&f.store.pool).await.unwrap();
    assert_eq!((of.as_str(), act.as_str()), ("judges", "adjust"));
    assert_eq!(
        (&measured["uses"], &measured["line"], &measured["question"]),
        (&json!(80), &json!(0.7), &json!("answered"))
    );
    let (logged, _) = f.service().changes(&f.user().await, Some(Area::Checks), None).await.unwrap();
    let Touched::Threshold(moved) = &logged[0].items[0] else { panic!("another item") };
    assert_eq!(moved.told(), "Of kev-4b, what counts as yes to answered is now 70% or more. Before: 90% or more.");

    assert!(matches!(store.undo(change.id, now()).await.unwrap(), Undone::Done(_)));
    assert_eq!(threshold(&f, "answered").await, Some(0.9));
    // What has led to it does not lead to it again, and new runs do.
    measure_at(&f, in_a_week() + Duration::days(8)).await;
    assert_eq!(threshold(&f, "answered").await, Some(0.9));
    marked(&f, 0.8, true, 20).await;
    marked(&f, 0.6, false, 20).await;
    measure_at(&f, in_a_week() + Duration::days(16)).await;
    assert_eq!(threshold(&f, "answered").await, Some(0.8));
}

#[tokio::test]
async fn only_the_last_two_hundred_count() {
    let (f, ..) = judged(Way::Right, Way::Right, |_| {}).await;
    measure(&f).await;
    marked(&f, 0.9, false, 60).await;
    marked(&f, 0.8, true, 100).await;
    marked(&f, 0.3, false, 100).await;
    measure_at(&f, in_a_week()).await;
    assert_eq!((threshold(&f, "answered").await, rates(&f, DECISION, "answered").await), (Some(0.8), (1.0, 1.0)));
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
    assert_eq!((threshold(&f, "answered").await, threshold(&f, "claimed_task").await), (None, Some(0.9)));
    // Nothing reaches that.
    assert_eq!(rates(&f, DECISION, "answered").await, (0.0, 1.0));
}

#[tokio::test]
async fn no_round_reads_all_runs() {
    let queries = [
        ("the newest", "INDEXED BY observations_newest", "SEARCH observations USING INDEX observations_newest"),
        ("of a run", "DELETE FROM observations WHERE run_id", "SEARCH observations USING"),
        ("its checks", "c.language_answer AS \"language_answer: CheckAnswer\", c.decision_model", "SEARCH s USING"),
        ("its decisions", "question IN ('answered','follow_up')", "decisions"),
    ];
    support::assert_plans(&queries, &[]).await;
}
