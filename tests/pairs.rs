//! What a night does with memories: it asks a judge about those that are near to each other, and retires those that
//! nothing has used for long.

#![allow(clippy::unwrap_used)]

mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use kuang::checks::Matter;
use kuang::config::{DecisionFormat, DecisionSettings, Embeddings, Settings};
use kuang::evolution::night::{Housekeeping, HousekeepingParts, Nights, Window};
use kuang::files::Files;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::embed::Embedder;
use kuang::memory::librarian::{Did, Job};
use kuang::memory::merge::{MergeParts, Merges};
use kuang::memory::pairs::{PairParts, Pairs};
use kuang::store::changes::{Source, Undone, What};
use kuang::store::index::Indexed;
use kuang::store::memories::{Added, MemoryState, NewMemory, Relation};
use kuang::tools::redact::Redactor;
use serde_json::{Value, json};
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use support::{TestStore, settings, store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const NOW: OffsetDateTime = datetime!(2026-12-10 02:00 UTC);
const DAY: Duration = Duration::DAY;
const MODEL: &str = "embeddinggemma-300m";

struct Bench {
    t: TestStore,
    server: ModelServer,
    by_meaning: bool,
}

async fn bench(by_meaning: bool) -> Bench {
    let server = ModelServer::start().await;
    server.follow(|request| {
        let form = &request["response_format"]["json_schema"]["schema"]["properties"];
        let answer = if form["relation"].is_null() { "yes".to_owned() } else { relation("different") };
        (std::time::Duration::ZERO, Reply::Text(answer))
    });
    Bench { t: store().await, server, by_meaning }
}

fn relation(answer: &str) -> String {
    json!({"relation": answer}).to_string()
}

fn noted(content: &str) -> NewMemory {
    NewMemory {
        content: content.to_owned(),
        source: Source::Harvest,
        stated: false,
        outside: false,
        quote: None,
        asked: None,
    }
}

impl Bench {
    fn embedder(&self) -> Option<Arc<Embedder>> {
        let embeddings = Embeddings {
            base_url: "http://127.0.0.1:1/v1".parse().unwrap(),
            api_key: None,
            model: MODEL.into(),
            dimensions: None,
            batch: 32,
            max_chars: 2000,
            min_similarity: 0.3,
            merge_similarity: 0.8,
            query_prefix: String::new(),
            document_prefix: String::new(),
        };
        self.by_meaning.then(|| Arc::new(Embedder::new(&embeddings, Redactor::new([KEY.to_owned()])).unwrap()))
    }

    fn backends(&self) -> Pool {
        let mut backend = settings().backends.remove(0);
        backend.base_url = Some(self.server.url());
        Pool::new(vec![Arc::new(NamedBackend::new(&backend).unwrap())])
    }

    /// As after a start of the server.
    fn job(&self) -> Housekeeping {
        self.job_with(&settings(), self.backends())
    }

    fn job_with(&self, settings: &Settings, backends: Pool) -> Housekeeping {
        let pairs = PairParts {
            store: self.t.store.clone(),
            embedder: self.embedder(),
            decider: support::decider(settings, backends.clone(), Path::new("/nowhere"), &self.t.store),
            backends,
            prompt: "Write one sentence.".into(),
            redactor: Redactor::new([KEY.to_owned()]),
        };
        Housekeeping::new(HousekeepingParts {
            store: self.t.store.clone(),
            files: Files::new(Path::new("/nowhere")),
            workspace: "/nowhere".into(),
            window: Window::default(),
            timezone: "UTC".into(),
            asks: true,
            asks_causes: true,
            nights: Nights::default(),
            retires: true,
            pairs: Some(Pairs::new(pairs)),
            dreams: None,
        })
    }

    /// Goes through the night of this time, or as much of it as there is still to do.
    async fn night(&self, now: OffsetDateTime) {
        self.night_with(&settings(), self.backends(), now).await;
    }

    async fn night_with(&self, settings: &Settings, backends: Pool, now: OffsetDateTime) {
        // The first one of all is never made up.
        let sql = "INSERT OR IGNORE INTO nights (day, job, ended_at) VALUES ('before', 'pairs', ?)";
        sqlx::query(sql).bind(now - Duration::days(1)).execute(&self.t.pool).await.unwrap();
        let job = self.job_with(settings, backends);
        for _ in 0..1000 {
            if job.next(now).await.unwrap() != Did::Something {
                return;
            }
        }
        panic!("it never ends");
    }

    /// The language model has been wrong about them too often.
    async fn is_poor_about_relations(&self) {
        let decider = support::decider(&settings(), self.backends(), Path::new("/nowhere"), &self.t.store);
        let sql =
            "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at, is_poor)
             VALUES (?, 'relation', ?, 1, 1, 1, 1, '2026-01-01T00:00:00Z', 1)";
        let rates = sqlx::query(sql).bind(&settings().backends[0].model).bind(decider.wording(Matter::Relation));
        rates.execute(&self.t.pool).await.unwrap();
    }

    async fn add(&self, content: &str, angle: f32) -> i64 {
        self.add_memory(noted(content), angle).await
    }

    async fn add_memory(&self, memory: NewMemory, angle: f32) -> i64 {
        let Added::New(memory) = self.t.store.add_memory(memory, NOW).await.unwrap() else { panic!() };
        let vector = [angle.to_radians().cos(), angle.to_radians().sin()];
        self.t.store.set_vector(Indexed::Memory, memory.id, MODEL, &vector).await.unwrap();
        memory.id
    }

    /// The two texts of each question how two relate, in the order in which they were asked about.
    fn asked(&self) -> Vec<[String; 2]> {
        let requests = self.server.requests();
        let of = requests
            .iter()
            .filter(|request| !request["response_format"]["json_schema"]["schema"]["properties"]["relation"].is_null());
        of.map(texts).collect()
    }

    async fn state(&self, id: i64) -> MemoryState {
        self.t.store.memory(id).await.unwrap().unwrap().state
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned())).execute(&self.t.pool).await.unwrap();
    }

    /// A run that ended then, that a message of the owner has begun, and whose prompt had this memory.
    async fn shown(&self, memory: i64, at: OffsetDateTime) {
        self.runs(memory, at, 1, false).await;
    }

    /// So many of them. A report is a hidden message.
    async fn runs(&self, memory: i64, at: OffsetDateTime, count: usize, is_report: bool) {
        let thread = self.t.store.thread(self.t.user, Some("t"), kuang::store::Origin::Web).await.unwrap().id;
        let mut tx = self.t.pool.begin().await.unwrap();
        for _ in 0..count {
            let sql =
                "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?1, 'chat', 'done', ?2, ?2)";
            let run = sqlx::query(sql).bind(thread).bind(at).execute(&mut *tx).await.unwrap().last_insert_rowid();
            let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, created_at)
                       VALUES (?, ?, 'user', 'Hi', ?, ?)";
            sqlx::query(sql).bind(thread).bind(run).bind(is_report).bind(at).execute(&mut *tx).await.unwrap();
            let sql = "INSERT INTO shown (run_id, kind, item, place) VALUES (?, 'memory', ?, 1)";
            sqlx::query(sql).bind(run).bind(memory).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
    }
}

fn texts(request: &Value) -> [String; 2] {
    let asked = request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap();
    ["First: ", "Second: "].map(|label| {
        let line = asked.lines().find_map(|line| line.strip_prefix(label)).unwrap();
        serde_json::from_str(line).unwrap()
    })
}

fn pairs(of: &[[&str; 2]]) -> Vec<[String; 2]> {
    of.iter().map(|pair| pair.map(str::to_owned)).collect()
}

// Pairs

#[tokio::test]
async fn all_that_are_near_are_asked_about_once_and_the_nearest_first() {
    let b = bench(true).await;
    // The first and the last are too far from each other.
    for (text, angle) in [("A", 0.0), ("B", 30.0), ("C", 40.0)] {
        b.add(text, angle).await;
    }
    b.night(NOW).await;
    assert_eq!(b.asked(), pairs(&[["B", "C"], ["A", "B"]]));
    b.night(NOW + DAY).await;
    assert_eq!(b.asked().len(), 2);

    b.add("D", 41.0).await;
    b.night(NOW + DAY * 2).await;
    assert_eq!(b.asked()[2..], pairs(&[["C", "D"], ["B", "D"]]));
}

#[tokio::test]
async fn what_one_memory_says_for_both_can_be_undone_and_is_not_asked_again() {
    let b = bench(true).await;
    let (one, other) = (b.add("A", 0.0).await, b.add("B", 1.0).await);
    b.server.reply(Reply::Text(relation("second_says_all")));
    b.night(NOW).await;
    assert_eq!((b.state(one).await, b.state(other).await), (MemoryState::Replaced, MemoryState::Active));
    let change = &b.t.store.changes(1, None).await.unwrap()[0];
    assert_eq!(change.what, What::Merged);
    assert!(matches!(b.t.store.undo(change.id, NOW).await.unwrap(), Undone::Done(_)));
    b.night(NOW + DAY).await;
    assert_eq!((b.state(one).await, b.asked().len()), (MemoryState::Active, 1));
}

#[tokio::test]
async fn at_night_too_the_later_one_of_a_contradiction_stays() {
    let b = bench(true).await;
    let (one, other) = (b.add("A", 0.0).await, b.add("B", 1.0).await);
    b.server.reply(Reply::Text(relation("contradict")));
    b.night(NOW).await;
    assert_eq!((b.state(one).await, b.state(other).await), (MemoryState::Replaced, MemoryState::Active));
    let change = b.t.store.changes(1, None).await.unwrap().remove(0);
    assert!(change.is_contradiction && matches!(b.t.store.undo(change.id, NOW).await.unwrap(), Undone::Done(_)));

    // One from outside takes no place, and is not asked about again either.
    let c = b.add("C", 60.0).await;
    let d = b.add_memory(NewMemory { outside: true, ..noted("D") }, 61.0).await;
    b.server.reply(Reply::Text(relation("contradict")));
    b.night(NOW + DAY).await;
    b.night(NOW + DAY * 2).await;
    assert_eq!((b.state(c).await, b.state(d).await), (MemoryState::Active, MemoryState::Active));
    assert_eq!(b.asked(), pairs(&[["A", "B"], ["C", "D"]]));
}

#[tokio::test]
async fn a_dream_is_compared_with_all_that_is_near_but_what_it_was_made_from() {
    for by_meaning in [true, false] {
        let b = bench(by_meaning).await;
        let (a, _) = (b.add("Ada mends clocks", 0.0).await, b.add("Ada mends clocks often", 25.0).await);
        let one = support::dream(&b.t, "Ada mends clocks gladly", &[a], NOW).await;
        let other = support::dream(&b.t, "Ada mends clocks quietly", &[a], NOW).await;
        for (dream, angle) in [(one, 10.0_f32), (other, 15.0)] {
            let vector = [angle.to_radians().cos(), angle.to_radians().sin()];
            b.t.store.set_vector(Indexed::Memory, dream, MODEL, &vector).await.unwrap();
        }
        b.night(NOW).await;
        let mut asked = b.asked();
        asked.sort();
        let all = [
            ["Ada mends clocks", "Ada mends clocks often"],
            ["Ada mends clocks gladly", "Ada mends clocks quietly"],
            ["Ada mends clocks often", "Ada mends clocks gladly"],
            ["Ada mends clocks often", "Ada mends clocks quietly"],
        ];
        assert_eq!(asked, pairs(&all), "{by_meaning}");
    }
}

#[tokio::test]
async fn a_dream_of_a_merge_is_not_compared_with_its_parts_once_that_is_undone() {
    let b = bench(false).await;
    let (one, other) = (b.add("Ada mends clocks", 0.0).await, b.add("Ada mends clocks often", 0.0).await);
    let both = Relation::BothNeeded("Ada often mends clocks at home".into());
    assert!(b.t.store.merge(one, other, &both, None, &[], NOW).await.unwrap());
    let merge = b.t.store.changes(1, None).await.unwrap()[0].id;
    support::dream(&b.t, "Ada mends clocks gladly", &[other + 1], NOW).await;
    b.t.store.undo(merge, NOW).await.unwrap();
    b.night(NOW).await;
    assert_eq!(b.asked(), pairs(&[]));
}

#[tokio::test]
async fn at_night_a_dream_goes_unless_both_are_needed_and_what_no_dream_has_written_stays() {
    for (answer, becomes) in [
        ("contradict", MemoryState::Replaced),
        ("first_says_all", MemoryState::Replaced),
        ("second_says_all", MemoryState::Replaced),
        ("both_needed", MemoryState::Active),
    ] {
        let b = bench(true).await;
        b.server.follow_with(move |_| (std::time::Duration::ZERO, Reply::Text(relation(answer))));
        let known = b.add("Ada mends clocks", 0.0).await;
        let dream = support::dream(&b.t, "Ada mends no clocks", &[], NOW + DAY).await;
        b.t.store.set_vector(Indexed::Memory, dream, MODEL, &[1.0, 0.0]).await.unwrap();
        b.night(NOW).await;
        assert_eq!((b.state(known).await, b.state(dream).await), (MemoryState::Active, becomes), "{answer}");
        assert_eq!(b.server.requests().len(), 1, "no sentence is asked for");
    }
}

#[tokio::test]
async fn without_vectors_the_words_say_what_is_near() {
    let b = bench(false).await;
    for text in [
        "Likes green tea with honey.",
        "Lives in Bonn near the river.",
        "Likes green tea.",
        "Likes green apples with honey.",
    ] {
        b.add(text, 0.0).await;
    }
    b.night(NOW).await;
    // Three of four words before two of four.
    let [honey, green, apples] = ["Likes green tea with honey.", "Likes green tea.", "Likes green apples with honey."];
    assert_eq!(b.asked(), pairs(&[[honey, green], [honey, apples], [green, apples]]));
}

#[tokio::test]
async fn one_night_asks_about_fifty_pairs_and_the_next_one_goes_on() {
    let b = bench(true).await;
    // 66 pairs.
    for number in 0..12_u8 {
        b.add(&format!("Fact {number}"), f32::from(number)).await;
    }
    b.night(NOW).await;
    assert_eq!(b.asked().len(), 50);
    // The same night, after a stop.
    b.run("UPDATE nights SET ended_at = NULL, job = 'pairs' WHERE day <> 'before'").await;
    b.night(NOW).await;
    assert_eq!(b.asked().len(), 50);
    b.night(NOW + DAY).await;
    assert_eq!(b.asked().len(), 66);
    let mut once = b.asked();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), 66);
}

#[tokio::test]
async fn by_day_and_by_night_no_pair_is_asked_about_twice() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 5.0).await;
    let backends = b.backends();
    let by_day = Merges::new(MergeParts {
        store: b.t.store.clone(),
        embedder: b.embedder().unwrap(),
        decider: support::decider(&settings(), backends.clone(), Path::new("/nowhere"), &b.t.store),
        backends,
        prompt: "Write one sentence.".into(),
        redactor: Redactor::new([KEY.to_owned()]),
    });
    while by_day.next(NOW).await.unwrap() == Did::Something {}
    assert_eq!(b.asked().len(), 1);
    b.add("C", 20.0).await;
    b.night(NOW).await;
    assert_eq!(b.asked().len(), 3);
    while by_day.next(NOW).await.unwrap() == Did::Something {}
    assert_eq!(b.asked().len(), 3);
}

#[tokio::test]
async fn a_model_that_is_away_costs_no_pair_its_turn_and_bad_answers_cost_three_nights() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 1.0).await;
    b.server.follow(|_| (std::time::Duration::ZERO, Reply::Status(500, "{}".into())));
    let job = b.job();
    let mut failed = 0;
    for _ in 0..4 {
        failed += i32::from(job.next(NOW).await.is_err());
    }
    assert_eq!(failed, 4);

    b.server.follow(|request| {
        let asks = |request: &Value| !request["response_format"].is_null();
        (std::time::Duration::ZERO, Reply::Text(if asks(request) { "what?" } else { "yes" }.into()))
    });
    let before = b.asked().len();
    let mut of_nights = Vec::new();
    for night in 0..4 {
        let before = b.asked().len();
        b.night(NOW + DAY * night).await;
        of_nights.push(b.asked().len() > before);
    }
    assert_eq!(of_nights, [true, true, true, false]);
    assert!(b.asked().len() > before);
}

/// Every request fails from that one on that has this text, until somebody starts the server of the model again.
#[tokio::test]
async fn a_pair_that_ends_the_server_of_the_model_is_asked_about_once_a_night_and_three_times_in_all() {
    let b = bench(true).await;
    for (text, angle) in [("A", 0.0), ("B", 1.0), ("C", 90.0), ("D", 92.0)] {
        b.add(text, angle).await;
    }
    let is_down = Arc::new(AtomicBool::new(false));
    let down = is_down.clone();
    b.server.follow_with(move |request| {
        let asks = !request["response_format"]["json_schema"]["schema"]["properties"]["relation"].is_null();
        if asks && texts(request) == ["A", "B"] {
            down.store(true, Ordering::SeqCst);
        }
        let reply = if down.load(Ordering::SeqCst) {
            Reply::Status(500, "{}".into())
        } else {
            Reply::Text(if asks { relation("different") } else { "yes".to_owned() })
        };
        (std::time::Duration::ZERO, reply)
    });
    b.run("INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', '2026-12-09T02:00:00Z')").await;
    let mut of_nights = Vec::new();
    for night in 0..5 {
        let before = b.asked().len();
        for turn in 0.. {
            assert!(turn < 20, "it has no end");
            // After an error the job pauses, and Kuang may be started again too.
            match b.job().next(NOW + DAY * night).await {
                Ok(Did::Something) => {}
                Ok(_) => break,
                Err(_) => is_down.store(false, Ordering::SeqCst),
            }
        }
        is_down.store(false, Ordering::SeqCst);
        of_nights.push(b.asked().len() - before);
    }
    // In the first one, once more to find out that it was not the server, and the other pair.
    assert_eq!(of_nights, [3, 1, 1, 0, 0]);
}

#[tokio::test]
async fn without_a_judge_that_is_good_enough_the_pairs_wait() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 1.0).await;
    b.is_poor_about_relations().await;
    for night in 0..4 {
        b.night(NOW + DAY * night).await;
    }
    assert_eq!(b.server.requests().len(), 0);
    b.run("UPDATE judge_rates SET is_poor = 0").await;
    b.night(NOW + DAY * 4).await;
    assert_eq!(b.asked().len(), 1);
}

fn with_decision_model(judge: &ModelServer) -> Settings {
    let mut with_judge = settings();
    with_judge.decision = Some(DecisionSettings {
        format: DecisionFormat::Systemone,
        base_url: judge.url(),
        api_key: None,
        model: "kev-4b".into(),
        active: true,
        context_chars: 24_000,
        thresholds: Default::default(),
    });
    with_judge
}

fn away(_: &Value) -> (std::time::Duration, Reply) {
    (std::time::Duration::ZERO, Reply::Status(500, "{}".into()))
}

/// Another model that is there, but is not asked about it, says nothing about why the judge has not answered.
#[tokio::test]
async fn while_the_only_good_model_is_away_no_pair_loses_a_try() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 1.0).await;
    b.is_poor_about_relations().await;
    let good = ModelServer::start().await;
    good.follow(away);
    let backends = || {
        let mut config = settings().backends.remove(0);
        (config.name, config.model, config.base_url) = ("good".into(), "good".into(), Some(good.url()));
        let mut poor = settings().backends.remove(0);
        poor.base_url = Some(b.server.url());
        Pool::new([config, poor].iter().map(|config| Arc::new(NamedBackend::new(config).unwrap())).collect())
    };
    b.run("INSERT INTO nights (day, job, ended_at) VALUES ('before', 'pairs', '2026-12-09T02:00:00Z')").await;
    for night in 0..4 {
        let job = b.job_with(&settings(), backends());
        for _ in 0..5 {
            // It fails, and the librarian pauses.
            let _ = job.next(NOW + DAY * night).await;
        }
    }
    let tries: i64 = sqlx::query_scalar("SELECT tries FROM asked_pairs").fetch_one(&b.t.pool).await.unwrap();
    assert_eq!(tries, 0);
    good.follow(|request| {
        let asks = !request["response_format"].is_null();
        (std::time::Duration::ZERO, Reply::Text(if asks { relation("contradict") } else { "yes".into() }))
    });
    b.night_with(&settings(), backends(), NOW + DAY * 4).await;
    assert_eq!((b.state(1).await, b.state(2).await), (MemoryState::Replaced, MemoryState::Active));
    assert_eq!(b.asked().len(), 0);
}

#[tokio::test]
async fn the_decision_model_is_asked_again_also_while_a_poor_language_model_is_away() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 1.0).await;
    b.is_poor_about_relations().await;
    b.server.follow(away);
    let judge = ModelServer::start().await;
    let says = |answer: Value| Reply::Status(200, json!({"answers": {"relation": answer}}).to_string());
    judge.reply(says(json!({"type": "refusal"})));
    b.night_with(&with_decision_model(&judge), b.backends(), NOW).await;
    assert_eq!(b.state(1).await, MemoryState::Active);
    judge.reply(says(json!({"type": "choice", "probabilities": {
        "first_says_all": 0.0, "second_says_all": 0.0, "both_needed": 0.0, "contradict": 1.0, "different": 0.0}})));
    b.night_with(&with_decision_model(&judge), b.backends(), NOW + DAY).await;
    assert_eq!((b.state(1).await, b.state(2).await), (MemoryState::Replaced, MemoryState::Active));
}

/// Only the decision model is good enough here. It may be away, so that costs no try, but not for ever.
#[tokio::test]
async fn a_pair_that_the_judge_never_answers_is_asked_about_in_seven_nights() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 1.0).await;
    let judge = ModelServer::start().await;
    judge.follow(|_| {
        let refusal = json!({"answers": {"relation": {"type": "refusal"}}});
        (std::time::Duration::ZERO, Reply::Status(200, refusal.to_string()))
    });
    let with_judge = with_decision_model(&judge);
    b.is_poor_about_relations().await;
    let night = async |night: i32| {
        let before = judge.requests().len();
        b.night_with(&with_judge, b.backends(), NOW + DAY * night).await;
        judge.requests().len() - before
    };
    let mut asked = Vec::new();
    for number in 0..9 {
        // Doing the first one again is no other night.
        if number == 0 {
            night(0).await;
            b.run("UPDATE nights SET ended_at = NULL, job = 'pairs' WHERE day <> 'before'").await;
        }
        asked.push(night(number).await > 0);
    }
    assert_eq!(asked, [true, true, true, true, true, true, true, false, false]);

    // Another one is asked about all the same.
    b.add("C", 2.0).await;
    assert!(night(9).await > 0);
}

#[tokio::test]
async fn a_pair_without_an_answer_keeps_no_other_from_its_question_but_three_in_a_row_end_the_night() {
    let answered = async |b: &Bench| -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM asked_pairs WHERE done").fetch_one(&b.t.pool).await.unwrap()
    };
    let refusal = || json!({"type": "refusal"});
    let different = || {
        json!({"type": "choice", "probabilities": {
            "first_says_all": 0.0, "second_says_all": 0.0, "both_needed": 0.0, "contradict": 0.0, "different": 1.0}})
    };
    let say = |answer: Value| {
        let answer = json!({"answers": {"relation": answer}}).to_string();
        (std::time::Duration::ZERO, Reply::Status(200, answer))
    };
    let b = bench(true).await;
    for (number, name) in ["A", "B", "C", "D", "E"].into_iter().enumerate() {
        b.add(name, f32::from(u8::try_from(number).unwrap())).await;
    }
    b.is_poor_about_relations().await;
    let judge = ModelServer::start().await;
    let settings = with_decision_model(&judge);
    judge.follow_with(move |_| say(refusal()));
    b.night_with(&settings, b.backends(), NOW).await;
    assert_eq!((judge.requests().len(), answered(&b).await), (3, 0));

    // Two in a row, and then one that is answered, and so on: nobody is away.
    let count = std::sync::atomic::AtomicUsize::new(0);
    judge.follow_with(move |_| {
        say(if count.fetch_add(1, Ordering::Relaxed) % 3 == 2 { different() } else { refusal() })
    });
    b.night_with(&settings, b.backends(), NOW + DAY).await;
    assert_eq!((judge.requests().len(), answered(&b).await), (13, 3));
    // The owner is told of those alone that were compared.
    let sql = "SELECT COALESCE(done ->> 'pairs', 0) FROM nights WHERE day <> 'before' ORDER BY day";
    let told: Vec<i64> = sqlx::query_scalar(sql).fetch_all(&b.t.pool).await.unwrap();
    assert_eq!(told, [0, 3]);
}

#[tokio::test]
async fn a_pair_that_was_interrupted_is_asked_about_in_the_same_night_also_as_the_last_one() {
    let b = bench(true).await;
    for number in 0..12_u8 {
        b.add(&format!("Fact {number}"), f32::from(number)).await;
    }
    b.night(NOW).await;
    assert_eq!(b.asked().len(), 50);
    b.run("UPDATE asked_pairs SET done = 0 WHERE (one, other) = (SELECT one, other FROM asked_pairs LIMIT 1)").await;
    b.run("UPDATE nights SET ended_at = NULL, job = 'pairs' WHERE day <> 'before'").await;
    b.night(NOW).await;
    assert_eq!(b.asked().len(), 51);
}

#[tokio::test]
async fn a_pair_that_fails_counts_once_a_night_however_often_that_is_done() {
    let b = bench(true).await;
    b.add("A", 0.0).await;
    b.add("B", 1.0).await;
    b.server.follow(|request| {
        let asks = !request["response_format"].is_null();
        (std::time::Duration::ZERO, Reply::Text(if asks { "what?" } else { "yes" }.into()))
    });
    let mut asked = Vec::new();
    for _ in 0..4 {
        b.run("UPDATE nights SET ended_at = NULL, job = 'pairs' WHERE day <> 'before'").await;
        b.night(NOW).await;
        asked.push(b.asked().len());
    }
    assert!(asked[0] > 0 && asked.iter().all(|count| *count == asked[0]), "{asked:?}");
    let tries: i64 = sqlx::query_scalar("SELECT tries FROM asked_pairs").fetch_one(&b.t.pool).await.unwrap();
    assert_eq!(tries, 1);
}

// What nothing has used

/// One that another was shown beside, often enough in each of the last seven months.
async fn old(b: &Bench, now: OffsetDateTime) -> [i64; 2] {
    let (old, used) = (b.add("Has a canoe.", 0.0).await, b.add("Likes tea.", 90.0).await);
    let long_ago = now - DAY * 400;
    for sql in ["UPDATE memories SET created_at = ?, recalled_at = NULL", "UPDATE changes SET created_at = ?"] {
        sqlx::query(sql).bind(long_ago).execute(&b.t.pool).await.unwrap();
    }
    for month in 0..7 {
        b.runs(used, now - DAY * (30 * month + 1), 20, false).await;
    }
    [old, used]
}

#[tokio::test]
async fn a_memory_that_nothing_has_used_for_180_days_is_retired_and_can_be_brought_back() {
    let b = bench(true).await;
    let [unused, used] = old(&b, NOW).await;
    b.night(NOW).await;
    assert_eq!((b.state(unused).await, b.state(used).await), (MemoryState::Deleted, MemoryState::Active));
    assert_eq!(b.t.store.retired_among(&[unused, used]).await.unwrap(), [unused]);
    assert_eq!(b.t.store.unused_among(&[unused, used]).await.unwrap(), [unused]);
    let change = b.t.store.changes(1, None).await.unwrap()[0].id;
    assert!(matches!(b.t.store.undo(change, NOW + DAY * 29).await.unwrap(), Undone::Done(_)));
    assert_eq!(b.t.store.unused_among(&[unused]).await.unwrap(), Vec::<i64>::new());
    // The owner has said that it is to stay, so it does, however long nothing uses it.
    for month in 1..=14 {
        b.runs(used, NOW + DAY * (30 * month - 1), 20, false).await;
    }
    b.night(NOW + DAY * 420).await;
    assert_eq!(b.state(unused).await, MemoryState::Active);
}

#[tokio::test]
async fn what_was_shown_recalled_changed_or_stated_is_not_retired() {
    let recent = NOW - DAY * 179;
    for what in ["shown", "recalled", "new", "changed", "stated"] {
        let b = bench(true).await;
        let [memory, _] = old(&b, NOW).await;
        let sql = match what {
            "shown" => {
                b.shown(memory, recent).await;
                "SELECT ?1"
            }
            "recalled" => "UPDATE memories SET recalled_at = ?1",
            "new" => "UPDATE memories SET created_at = ?1",
            "changed" => "UPDATE changes SET created_at = ?1",
            _ => "UPDATE memories SET stated = ?1 IS NOT NULL",
        };
        sqlx::query(sql).bind(recent).execute(&b.t.pool).await.unwrap();
        b.night(NOW).await;
        assert_eq!(b.state(memory).await, MemoryState::Active, "{what}");
    }
}

/// Otherwise a few chats, or the reports of a task that nobody reads, would retire nearly everything.
#[tokio::test]
async fn a_month_with_few_messages_of_the_owner_does_not_count_and_the_time_goes_on() {
    // Beside 190 days without it: enough messages, too few, and enough only with reports of tasks.
    for (own, reports, is_retired) in [(20, 0, true), (19, 0, false), (1, 0, false), (19, 20, false)] {
        let b = bench(true).await;
        let [memory, used] = old(&b, NOW).await;
        b.shown(memory, NOW - DAY * 190).await;
        let month = "ended_at > strftime('%Y-%m-%dT%H:%M:%SZ', '2026-12-10', '-95 days')
                     AND ended_at < strftime('%Y-%m-%dT%H:%M:%SZ', '2026-12-10', '-85 days')";
        for sql in ["DELETE FROM shown WHERE", "DELETE FROM messages WHERE"] {
            b.run(&format!("{sql} run_id IN (SELECT id FROM runs WHERE {month})")).await;
        }
        b.runs(used, NOW - DAY * 91, own, false).await;
        b.runs(used, NOW - DAY * 91, reports, true).await;
        b.night(NOW).await;
        let state = if is_retired { MemoryState::Deleted } else { MemoryState::Active };
        assert_eq!(b.state(memory).await, state, "{own} {reports}");
        if is_retired {
            continue;
        }
        // With one month more it was unused for long enough also without that one.
        b.runs(used, NOW + DAY * 29, 20, false).await;
        b.night(NOW + DAY * 30).await;
        assert_eq!(b.state(memory).await, MemoryState::Deleted, "{own} {reports}");
    }
}

/// A fact that the owner has stated can live on only in a memory that is not marked so.
#[tokio::test]
async fn what_stands_for_a_stated_memory_is_not_retired() {
    for (is_stated, is_far) in [(true, false), (true, true), (false, true)] {
        let b = bench(true).await;
        let [memory, _] = old(&b, NOW).await;
        let told = b.add_memory(NewMemory { stated: is_stated, ..noted("Owns a canoe.") }, 180.0).await;
        let between = b.add("Has a boat.", 270.0).await;
        let by = if is_far { between } else { memory };
        b.run(&format!(
            "UPDATE memories SET state = 'replaced', replaced_by = {by} WHERE id = {told};
             UPDATE memories SET state = 'replaced', replaced_by = {memory} WHERE id = {between};"
        ))
        .await;
        b.night(NOW).await;
        let state = if is_stated { MemoryState::Active } else { MemoryState::Deleted };
        assert_eq!(b.state(memory).await, state, "{is_stated} {is_far}");
    }
}

#[tokio::test]
async fn no_question_of_the_night_reads_all_runs() {
    let queries = [
        ("whether memories were in use", "FROM runs r INDEXED BY runs_by_end\n", "runs_by_end"),
        ("the pairs of a night", "COUNT(*) FROM asked_pairs", "asked_pairs_night"),
        ("the unused memories", "FROM shown s INDEXED BY shown_item CROSS JOIN runs r", "shown_item"),
    ];
    // As few as there are memories.
    support::assert_plans(
        &queries,
        &["SCAN m", "SCAN s", "SCAN stands_for_stated", "SCAN CONSTANT ROW", "SCAN (subquery"],
    )
    .await;
}
