//! Dreaming at night: which recipes a night draws, how many requests it takes, and what is saved of a dream.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::civil::{Date, date, time as clock};
use kuang::config::Embeddings;
use kuang::dream::association::Association;
use kuang::dream::material::{MOST_BY_MEANING, MOST_BY_WORDS, Remembered};
use kuang::dream::prediction::Prediction;
use kuang::dream::recipes::{Known, Recipe, RecipeSettings, Recipes};
use kuang::dream::schema::Schema;
use kuang::dream::{DreamParts, Dreams, Event, Form, Material, Phase, PhaseName, Registered, Written};
use kuang::evolution::night::{Housekeeping, HousekeepingParts, NightReport, Nights, Window};
use kuang::evolution::odds::Random;
use kuang::files::Files;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::embed::Embedder;
use kuang::memory::librarian::{Did, Job};
use kuang::store::changes::{Kind, Source, Undone, What};
use kuang::store::index::Indexed;
use kuang::store::memories::{Added, MemoryState, NewMemory};
use kuang::store::{DreamOf, Usage};
use kuang::tools::redact::Redactor;
use oc_kit::config::OcConfig;
use oc_kit::identity::users;
use serde_json::{Value, json};
use support::engine::until;
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use support::{TestStore, app_with, settings, store};
use time::macros::datetime;
use time::{Duration, OffsetDateTime};
use url::Url;

const NOW: OffsetDateTime = datetime!(2026-12-10 02:00 UTC);
const NIGHT: &str = "2026-12-10";
const DAY: Duration = Duration::DAY;
const PHASES: [PhaseName; 3] = [PhaseName::Association, PhaseName::Schema, PhaseName::Prediction];

const MODEL: &str = "embeddinggemma-300m";
const ASSOCIATION: &str = include_str!("../prompts/dream/association.txt");
const SCHEMA: &str = include_str!("../prompts/dream/schema.txt");
const PREDICTION: &str = include_str!("../prompts/dream/prediction.txt");

/// Gives the memories that it was made with, and saves what the model says under `dreams`.
struct StandIn {
    name: PhaseName,
    memories: Vec<i64>,
    has_material: Arc<AtomicBool>,
    /// Its dreams name only the first of the memories.
    names_first: bool,
}

impl Phase for StandIn {
    fn name(&self) -> PhaseName {
        self.name
    }

    async fn material(&self, recipe: &Recipe, _night: Date) -> Result<Result<Material, String>, kuang::Error> {
        if !self.has_material.load(Ordering::Relaxed) {
            return Ok(Err("There are too few memories.".to_owned()));
        }
        Ok(Ok(Material {
            text: format!("Recipe {}", recipe.id),
            schema: json!({"type": "object"}),
            memories: self.memories.clone(),
            texts: Vec::new(),
            said: Vec::new(),
            outside: false,
        }))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        let texts = answer["dreams"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let memories = texts.map(|text| Written::Memory {
            text: text.to_owned(),
            from: if self.names_first { vec![material.memories[0]] } else { material.memories.clone() },
            outside: material.outside,
        });
        let forecast = answer["forecast"].as_str().map(|text| {
            Written::Forecast(Form {
                what: Event::Message,
                words: Vec::new(),
                weekdays: vec!["mon".to_owned()],
                from: clock(8, 0, 0, 0),
                to: clock(10, 0, 0, 0),
                text: text.to_owned(),
            })
        });
        memories.chain(forecast).collect()
    }
}

struct Bench {
    t: TestStore,
    url: Url,
    phases: Vec<PhaseName>,
    memories: Vec<i64>,
    has_material: Arc<AtomicBool>,
    requests: u32,
    /// Of the stand-ins, those that never have material.
    empty: Vec<PhaseName>,
    names_first: bool,
    /// The phases of the server in place of the stand-ins, and by what.
    real: Option<Remembered>,
    /// The phase of predictions too, with the messages of ada.
    predicts: bool,
}

async fn bench(url: Url) -> Bench {
    let t = store().await;
    t.store.add_first_recipes(NOW).await.unwrap();
    // The first night of all is never made up.
    let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'dreams', ?)";
    sqlx::query(sql).bind(NOW - DAY).execute(&t.pool).await.unwrap();
    let mut b = Bench {
        t,
        url,
        phases: PHASES.to_vec(),
        memories: Vec::new(),
        has_material: Arc::default(),
        requests: 12,
        empty: Vec::new(),
        names_first: false,
        real: None,
        predicts: false,
    };
    b.has_material.store(true, Ordering::Relaxed);
    b.memories = vec![b.add("Plays chess every week.", false).await, b.add("Repairs old bicycles.", false).await];
    b
}

/// Each answer says something new.
async fn answering() -> ModelServer {
    let server = ModelServer::start().await;
    let count = std::sync::atomic::AtomicU32::new(0);
    server.follow_with(move |_| {
        let number = count.fetch_add(1, Ordering::Relaxed);
        // No word twice, or it would be taken for the same.
        let words: Vec<String> = (0..5).map(|word| format!("{word}of{number}")).collect();
        (std::time::Duration::ZERO, dreamt(&[&words.join(" ")]))
    });
    server
}

fn dreamt(texts: &[&str]) -> Reply {
    Reply::Text(json!({"dreams": texts}).to_string())
}

impl Bench {
    async fn add(&self, content: &str, outside: bool) -> i64 {
        let new = NewMemory {
            content: content.to_owned(),
            source: Source::Harvest,
            stated: false,
            outside,
            quote: None,
            asked: None,
        };
        let Added::New(memory) = self.t.store.add_memory(new, NOW).await.unwrap() else { panic!("{content}") };
        memory.id
    }

    /// As after a start of the server.
    fn job(&self) -> Housekeeping {
        let mut backend = settings().backends.remove(0);
        backend.base_url = Some(self.url.clone());
        let stand_in = |name: &PhaseName| StandIn {
            name: *name,
            memories: self.memories.clone(),
            has_material: if self.empty.contains(name) { Arc::default() } else { self.has_material.clone() },
            names_first: self.names_first,
        };
        let registered = |name: &PhaseName| match (&self.real, name) {
            (Some(of), PhaseName::Association) => Registered::new(Association::new(of.clone()), ASSOCIATION),
            (Some(of), PhaseName::Schema) => Registered::new(Schema::new(of.clone()), SCHEMA),
            (_, PhaseName::Prediction) if self.predicts => {
                let (owner, timezone, language) = ("ada".into(), "UTC".into(), "en".into());
                Registered::new(Prediction { store: self.t.store.clone(), owner, timezone, language }, PREDICTION)
            }
            _ => Registered::new(stand_in(name), "Dream of it."),
        };
        let phases = self.phases.iter().map(registered);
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
            pairs: None,
            dreams: Some(Dreams::new(DreamParts {
                store: self.t.store.clone(),
                backends: Pool::new(vec![Arc::new(NamedBackend::new(&backend).unwrap())]),
                redactor: Redactor::new([KEY.to_owned()]),
                phases: phases.collect(),
                requests: self.requests,
            })),
        })
    }

    async fn night(&self, now: OffsetDateTime) {
        let job = self.job();
        for _ in 0..1000 {
            if job.next(now).await.unwrap() != Did::Something {
                return;
            }
        }
        panic!("it never ends");
    }

    async fn numbers(&self, sql: &str) -> Vec<i64> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned())).fetch_all(&self.t.pool).await.unwrap()
    }

    async fn texts(&self, sql: &str) -> Vec<String> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned())).fetch_all(&self.t.pool).await.unwrap()
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned())).execute(&self.t.pool).await.unwrap();
    }
}

fn nowhere() -> Url {
    "http://127.0.0.1:1/v1".parse().unwrap()
}

// Recipes

#[tokio::test]
async fn there_are_nine_recipes_at_the_first_start_and_no_more_at_the_second() {
    let t = store().await;
    for _ in 0..2 {
        t.store.add_first_recipes(NOW).await.unwrap();
        let found: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT phase, COUNT(*), COUNT(DISTINCT settings) FROM recipes WHERE state = 'active' GROUP BY phase ORDER BY phase",
        )
        .fetch_all(&t.pool)
        .await
        .unwrap();
        let found: Vec<_> = found.iter().map(|(phase, count, kinds)| (phase.as_str(), *count, *kinds)).collect();
        assert_eq!(found, [("association", 3, 3), ("prediction", 3, 3), ("schema", 3, 3)]);
    }
    // One that was replaced does not come back either.
    sqlx::query("UPDATE recipes SET state = 'replaced' WHERE phase = 'schema'").execute(&t.pool).await.unwrap();
    t.store.add_first_recipes(NOW).await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recipes").fetch_one(&t.pool).await.unwrap();
    assert_eq!(count, 9);
}

#[tokio::test]
async fn the_server_makes_the_recipes_only_if_it_dreams() {
    for (enabled, dreams, count) in [(true, true, 9), (true, false, 0), (false, true, 0)] {
        let a = app_with(OcConfig::default(), |s| (s.evolution.enabled, s.evolution.dreams) = (enabled, dreams)).await;
        a.st.service.resume().await.unwrap();
        let found: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recipes").fetch_one(&a.st.pool).await.unwrap();
        assert_eq!(found, count, "{enabled} {dreams}");
        a.st.service.shutdown().await;
    }
}

fn known(id: i64, phase: PhaseName, useful: u32, useless: u32) -> Known {
    let settings = RecipeSettings { seeds: 8, low: 0.3, high: 0.6, most: 5, days_back: 30 };
    let recipe = Recipe { id, phase, settings, prompt: String::new(), parent: None, why: String::new() };
    Known { recipe, useful, useless, empty: 0 }
}

fn ids(drawn: &[Recipe]) -> Vec<i64> {
    drawn.iter().map(|recipe| recipe.id).collect()
}

#[test]
fn the_same_seed_draws_the_same() {
    let known = (0..9).map(|id| known(id, PHASES[usize::try_from(id).unwrap() / 3], 0, 0)).collect();
    let recipes = Recipes { requests: 12, known, last: BTreeMap::new() };
    let night = date(2026, 12, 10);
    let draw = |seed: &str| ids(&recipes.draw(night, &mut Random::seeded(seed)));
    assert_eq!(draw("one"), [0, 4, 6, 1, 1, 1, 3, 3, 0, 4, 1, 4]);
    assert_eq!(draw("one"), draw("one"));
    assert_ne!(draw("one"), draw("two"));
}

#[test]
fn a_recipe_that_is_of_use_gets_at_least_three_times_as_many_requests() {
    let (good, bad) = (1, 2);
    let known = vec![
        known(good, PhaseName::Association, 8, 2),
        known(bad, PhaseName::Association, 1, 9),
        known(3, PhaseName::Schema, 0, 0),
        known(4, PhaseName::Prediction, 0, 0),
    ];
    let mut recipes = Recipes { requests: 12, known, last: BTreeMap::new() };
    let (mut counts, mut night) = (BTreeMap::new(), date(2026, 1, 1));
    for _ in 0..200 {
        for recipe in recipes.draw(night, &mut Random::seeded(&night.to_string())) {
            *counts.entry(recipe.id).or_insert(0) += 1;
            recipes.last.insert(recipe.phase, night);
        }
        night = night.tomorrow().unwrap();
    }
    let of = |id: i64| counts.get(&id).copied().unwrap_or(0);
    assert!(of(good) >= 3 * of(bad), "{counts:?}");
    assert_eq!(counts.values().sum::<i32>(), 200 * 12);
}

/// A night has only so many requests, so what counts is how many of them bring something.
#[test]
fn answers_without_anything_lower_the_share_of_a_recipe() {
    let of_use = Known { empty: 300, ..known(1, PhaseName::Association, 9, 1) };
    let recipes =
        Recipes { requests: 1000, known: vec![of_use, known(2, PhaseName::Association, 2, 8)], last: BTreeMap::new() };
    let drawn = ids(&recipes.draw(date(2026, 12, 10), &mut Random::seeded("x")));
    let count = drawn.iter().filter(|id| **id == 1).count();
    assert!(count < 100, "{count}");
}

#[test]
fn a_phase_without_a_request_for_seven_nights_goes_first() {
    let known = vec![
        known(1, PhaseName::Association, 900, 100),
        known(2, PhaseName::Schema, 0, 900),
        known(3, PhaseName::Prediction, 0, 900),
    ];
    let night = date(2026, 12, 10);
    let draw = |schema: Option<Date>, prediction: Option<Date>, requests: u32| {
        let last = [
            (PhaseName::Association, Some(date(2026, 12, 9))),
            (PhaseName::Schema, schema),
            (PhaseName::Prediction, prediction),
        ];
        let last = last.into_iter().filter_map(|(phase, last)| Some((phase, last?))).collect();
        let recipes = Recipes { requests, known: known.clone(), last };
        ids(&recipes.draw(night, &mut Random::seeded("x")))
    };
    let (six, seven, nine) = (Some(date(2026, 12, 4)), Some(date(2026, 12, 3)), Some(date(2026, 12, 1)));
    assert_eq!(draw(six, six, 4), [1, 1, 1, 1]);
    assert_eq!(draw(seven, six, 4), [2, 1, 1, 1]);
    assert_eq!(draw(seven, nine, 4), [3, 2, 1, 1]);
    assert_eq!(draw(nine, None, 4), [3, 2, 1, 1], "one that never had any has waited longest");
    assert_eq!(draw(nine, None, 1), [3]);
    assert!(draw(nine, None, 0).is_empty());
}

#[tokio::test]
async fn what_became_of_dreams_and_when_a_phase_had_its_last_request_is_known_from_the_tables() {
    let b = bench(nowhere()).await;
    b.run(
        "INSERT INTO dreams (id, recipe_id, night, status, created_at) VALUES
           (1, 2, '2026-12-01', 'done', ''), (2, 2, '2026-12-03', 'done', ''), (3, 4, '2026-12-02', 'failed', ''),
           (4, 2, '2026-12-03', 'nothing', '');
         INSERT INTO dreams (recipe_id, night, status, is_away, created_at) VALUES (2, '2026-12-03', 'failed', 1, '');
         INSERT INTO dreamt (dream_id, kind, item, useful) VALUES
           (1, 'memory', 1, 1), (1, 'memory', 2, 0), (2, 'memory', 3, 1), (2, 'memory', 4, NULL), (2, 'forecast', 1, 1);
         UPDATE recipes SET state = 'replaced' WHERE id = 1",
    )
    .await;
    let recipes = b.t.store.recipes(&[PhaseName::Association, PhaseName::Schema], 5).await.unwrap();
    let found: Vec<_> = recipes.known.iter().map(|of| (of.recipe.id, of.useful, of.useless, of.empty)).collect();
    assert_eq!(found, [(2, 3, 1, 1), (3, 0, 0, 0), (4, 0, 0, 1), (5, 0, 0, 0), (6, 0, 0, 0)]);
    let last = [(PhaseName::Association, date(2026, 12, 3)), (PhaseName::Schema, date(2026, 12, 2))];
    assert_eq!((recipes.requests, recipes.last), (5, BTreeMap::from(last)));
}

// A night

#[tokio::test]
async fn a_night_has_twelve_requests_and_is_not_dreamt_twice() {
    let server = answering().await;
    let b = bench(server.url()).await;
    b.night(NOW).await;
    assert_eq!(server.requests().len(), 12);
    assert_eq!(server.most_at_once(), 1);
    assert_eq!(b.texts("SELECT DISTINCT status || ' ' || night FROM dreams").await, [format!("done {NIGHT}")]);
    assert_eq!(b.numbers("SELECT done ->> 'dreams' FROM nights WHERE day <> 'before'").await, [12]);
    // Each phase never had a request before.
    let sql = "SELECT COUNT(DISTINCT phase) FROM dreams d JOIN recipes r ON r.id = d.recipe_id WHERE d.id <= 3";
    assert_eq!(b.numbers(sql).await, [3]);
    // Later in the same night, and after a restart.
    b.night(NOW + Duration::hours(1)).await;
    assert_eq!(server.requests().len(), 12);
    b.night(NOW + DAY).await;
    assert_eq!(server.requests().len(), 24);
    // Nothing that looks at runs sees any of it.
    let sql = "SELECT (SELECT COUNT(*) FROM runs) + (SELECT COUNT(*) FROM effects) + (SELECT COUNT(*) FROM cases)
                      + (SELECT COUNT(*) FROM asked_runs) + (SELECT COUNT(*) FROM to_weigh)";
    assert_eq!(b.numbers(sql).await, [0]);
}

#[tokio::test]
async fn without_phases_recipes_or_requests_a_night_ends_at_once_and_says_why() {
    let server = answering().await;
    let a = app_with(OcConfig::default(), |s| {
        (s.evolution.housekeeping, s.evolution.dreams, s.memory.enabled) = (true, true, false);
        s.backends[0].base_url = Some(server.url());
    })
    .await;
    let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'dreams', ?)";
    sqlx::query(sql).bind(OffsetDateTime::now_utc() - DAY).execute(&a.st.pool).await.unwrap();
    a.st.service.resume().await.unwrap();
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let NightReport { done, left, undreamt } = a.st.service.night(&user).await.unwrap();
    assert!(done.is_empty() && left.is_empty(), "{done:?} {left:?}");
    assert_eq!(undreamt.unwrap(), "No predictions: That takes messages on at least 7 different days.");
    a.st.service.shutdown().await;

    let mut b = bench(server.url()).await;
    b.requests = 0;
    b.night(NOW).await;
    b.requests = 12;
    b.run("UPDATE recipes SET state = 'replaced'").await;
    b.night(NOW + DAY).await;
    assert_eq!(b.numbers("SELECT COUNT(*) FROM nights WHERE ended_at IS NULL").await, [0]);
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn without_material_nobody_is_asked_and_the_reason_is_kept_once_for_each_phase() {
    let server = answering().await;
    let b = bench(server.url()).await;
    b.has_material.store(false, Ordering::Relaxed);
    b.night(NOW).await;
    assert!(server.requests().is_empty());
    assert_eq!(b.numbers("SELECT COUNT(*) FROM dreams").await, [0]);
    assert_eq!(b.numbers("SELECT requests FROM dream_nights").await, [0]);
    let why = &b.texts("SELECT why FROM dream_nights").await[0];
    for phase in ["associations", "rules", "predictions"] {
        assert_eq!(why.matches(&format!("No {phase}: There are too few memories.")).count(), 1, "{why}");
    }
}

#[tokio::test]
async fn phases_without_material_take_no_request_from_the_others() {
    for requests in [1, 12] {
        let server = answering().await;
        let mut b = bench(server.url()).await;
        (b.requests, b.empty) = (requests, vec![PhaseName::Association, PhaseName::Schema]);
        for night in 0..3 {
            b.night(NOW + DAY * night).await;
        }
        assert_eq!(server.requests().len(), 3 * requests as usize);
        let sql = "SELECT DISTINCT r.phase FROM dreams d JOIN recipes r ON r.id = d.recipe_id";
        assert_eq!(b.texts(sql).await, ["prediction"]);
        for why in b.texts("SELECT why FROM dream_nights").await {
            assert!(why.contains("No associations: ") && why.contains("No rules: "), "{why}");
        }
    }
}

#[tokio::test]
async fn why_a_night_had_fewer_dreams_is_kept_also_once_it_has_no_request_left() {
    for requests in [1, 2] {
        let mut b = bench(nowhere()).await;
        b.requests = requests;
        // The job pauses after each of these.
        for _ in 0..4 {
            let job = b.job();
            while job.next(NOW).await.is_ok_and(|did| did == Did::Something) {}
        }
        assert_eq!(
            b.texts("SELECT COALESCE(why, '') FROM dream_nights").await,
            ["Kuang stopped dreaming, because no model answered."]
        );
        // And it was no turn of the phase.
        assert!(b.t.store.recipes(&PHASES, 1).await.unwrap().last.is_empty());
    }
    for requests in [1, 2] {
        let server = answering().await;
        let mut b = bench(server.url()).await;
        b.requests = requests;
        b.run(&format!("INSERT INTO dream_nights (night, drawn, asked, requests) VALUES ('{NIGHT}', '[1]', 1, 1)"))
            .await;
        b.night(NOW).await;
        let expected = "A dream was given up for something else, which cost the night a request.";
        assert_eq!(b.texts("SELECT COALESCE(why, '') FROM dream_nights").await, [expected], "{requests}");
    }
}

/// The model saw it, so it can have led to what is said of the others, and the judge and the owner have to find it.
#[tokio::test]
async fn whatever_the_phase_says_marked_material_marks_the_dream_and_is_a_source_of_it() {
    for is_cleared in [false, true] {
        let server = ModelServer::start().await;
        let mut b = bench(server.url()).await;
        (b.requests, b.phases, b.names_first) = (1, vec![PhaseName::Association], true);
        let marked = b.add("A page says that bicycles rust.", true).await;
        b.memories.push(marked);
        if is_cleared {
            clear_all(&b).await;
        }
        server.reply(dreamt(&["Likes what has clear rules."]));
        b.night(NOW).await;
        let outside = b.numbers("SELECT outside FROM memories WHERE source = 'dream'").await;
        assert_eq!(outside, [i64::from(!is_cleared)]);
        let sources = b.numbers("SELECT memory_id FROM dreamt_from WHERE is_source ORDER BY 1").await;
        let expected = if is_cleared { vec![b.memories[0]] } else { vec![b.memories[0], marked] };
        assert_eq!(sources, expected);
    }
}

/// The dream keeps the mark, and who looks for the reason has to find it.
#[tokio::test]
async fn what_was_marked_when_the_model_was_asked_is_a_source_also_if_it_is_cleared_by_then() {
    let b = bench(nowhere()).await;
    let marked = b.add("A page says that bicycles rust.", true).await;
    let other = b.add("A bicycle needs oil in winter.", false).await;
    clear_all(&b).await;
    let of = DreamOf { night: NIGHT, recipe: 1, material: &[b.memories[0], marked, other], outside: true };
    let written =
        [Written::Memory { text: "Likes what has clear rules.".into(), from: vec![b.memories[0]], outside: false }];
    assert_eq!(b.t.store.save_dream(of, "x", Usage::default(), &written, NOW).await.unwrap(), 1);
    assert_eq!(b.numbers("SELECT outside FROM memories WHERE source = 'dream'").await, [1]);
    let sources = b.numbers("SELECT memory_id FROM dreamt_from WHERE is_source ORDER BY 1").await;
    assert_eq!(sources, [b.memories[0], marked]);
}

async fn clear_all(b: &Bench) {
    b.run(
        "INSERT INTO decisions (about, item, question, answer, judge, kind, wording, created_at)
         SELECT 'memory', id, 'planted', 'no', 'x', 'language', 'x', '2026-01-01T00:00:00Z' FROM memories",
    )
    .await;
}

#[tokio::test]
async fn a_recipe_that_was_replaced_since_it_was_drawn_is_passed_over() {
    let server = answering().await;
    let b = bench(server.url()).await;
    b.run(&format!("INSERT INTO dream_nights (night, drawn) VALUES ('{NIGHT}', '[1, 2, 1, 3]')")).await;
    b.run("UPDATE recipes SET state = 'replaced' WHERE id = 1").await;
    b.night(NOW).await;
    assert_eq!(b.numbers("SELECT recipe_id FROM dreams ORDER BY id").await, [2, 3]);
}

// A dream

#[tokio::test]
async fn a_dream_is_saved_with_all_that_it_has_written_and_where_that_is_from() {
    let server = ModelServer::start().await;
    let mut b = bench(server.url()).await;
    (b.requests, b.phases) = (2, vec![PhaseName::Association]);
    let known = b.add("Drinks tea in the evening.", false).await;
    b.memories.push(b.add("A page says that bicycles rust.", true).await);
    let answer = json!({
        "dreams": ["Likes what has clear rules.", "drinks TEA in the evening", "short", format!("The key is {KEY} for it.")],
        "forecast": "Writes on Monday mornings.",
    });
    server.reply(Reply::Text(answer.to_string()));
    server.reply(Reply::Text("I had no dream.".to_owned()));
    b.night(NOW).await;

    assert_eq!(b.texts("SELECT status FROM dreams ORDER BY id").await, ["done", "nothing"]);
    assert!(b.numbers("SELECT tokens FROM dreams").await.iter().all(|tokens| *tokens > 0));
    assert_eq!(b.texts("SELECT DISTINCT backend FROM dreams").await, ["local"]);
    let written = b.numbers("SELECT item FROM dreamt WHERE kind = 'memory' AND dream_id = 1 ORDER BY item").await;
    assert_eq!(written.len(), 2);
    let memory = b.t.store.memory(written[0]).await.unwrap().unwrap();
    assert_eq!((memory.content.as_str(), memory.source), ("Likes what has clear rules.", Source::Dream));
    // One that it was made from has the mark, although the phase did not say so.
    assert!(!memory.stated && memory.outside && memory.state == MemoryState::Active);
    let secret = b.t.store.memory(written[1]).await.unwrap().unwrap();
    assert!(!secret.content.contains(KEY), "{}", secret.content);
    assert_eq!(b.numbers("SELECT memory_id FROM dreamt_from WHERE dream_id = 1 ORDER BY 1").await, b.memories);
    assert_eq!(b.texts("SELECT source FROM memories WHERE content LIKE 'Drinks tea%'").await, ["harvest"]);
    assert_eq!(b.t.store.memory(known).await.unwrap().unwrap().state, MemoryState::Active);

    let changes = b.t.store.changes(3, None).await.unwrap();
    assert!(
        changes.iter().all(|change| (change.by, change.what, change.items.len()) == (Source::Dream, What::Added, 1))
    );
    let kinds: Vec<Kind> = changes.iter().map(|change| change.items[0].kind).collect();
    assert_eq!(kinds, [Kind::Forecast, Kind::Memory, Kind::Memory]);
    for (change, sql, states) in [
        (changes[0].id, "SELECT state FROM forecasts", ["checking", "dropped", "checking"]),
        (changes[2].id, "SELECT state FROM memories WHERE content LIKE 'Likes%'", ["active", "deleted", "active"]),
    ] {
        assert_eq!(b.texts(sql).await, [states[0]]);
        let Undone::Done(undone) = b.t.store.undo(change, NOW).await.unwrap() else { panic!() };
        assert_eq!(b.texts(sql).await, [states[1]]);
        assert!(matches!(b.t.store.undo(undone, NOW).await.unwrap(), Undone::Done(_)));
        assert_eq!(b.texts(sql).await, [states[2]]);
    }
}

#[tokio::test]
async fn nothing_is_made_from_a_memory_that_was_taken_out_of_use_while_the_model_was_asked() {
    let server = answering().await;
    let mut b = bench(server.url()).await;
    b.requests = 1;
    b.t.store.delete_memory(b.memories[0]).await.unwrap();
    b.night(NOW).await;
    assert_eq!(b.texts("SELECT status || is_refused FROM dreams").await, ["nothing0"], "the recipe has done its part");
    assert_eq!(b.numbers("SELECT COUNT(*) FROM memories WHERE source = 'dream'").await, [0]);
}

/// A run that begins has the same done to it: the request is dropped.
#[tokio::test]
async fn a_dream_that_was_cut_off_is_asked_again_and_saved_once() {
    let server = ModelServer::start().await;
    let mut b = bench(server.url()).await;
    b.requests = 3;
    // While the model is at it.
    server.follow(|_| (std::time::Duration::from_secs(60), Reply::Empty));
    let job = b.job();
    tokio::select! {
        did = async { loop { job.next(NOW).await.unwrap(); } } => did,
        () = until(|| !server.requests().is_empty()) => {}
    }
    assert_eq!(b.numbers("SELECT COUNT(*) FROM dreams").await, [0]);

    // Between the answer and the end of the transaction that saves it.
    server.follow(|request| {
        let is_probe = request["max_tokens"] == json!(16);
        (
            std::time::Duration::ZERO,
            if is_probe { Reply::Text("yes".into()) } else { dreamt(&["Likes what has clear rules."]) },
        )
    });
    b.run("CREATE TRIGGER cut BEFORE UPDATE OF place ON dream_nights WHEN NEW.place = 1 BEGIN SELECT RAISE(ABORT, 'cut'); END").await;
    let job = b.job();
    while job.next(NOW).await.is_ok() {}
    for table in ["dreams", "dreamt", "dreamt_from"] {
        assert_eq!(b.numbers(&format!("SELECT COUNT(*) FROM {table}")).await, [0], "{table}");
    }
    assert_eq!(b.numbers("SELECT COUNT(*) FROM memories WHERE source = 'dream'").await, [0]);
    assert_eq!(b.numbers("SELECT COUNT(*) FROM changes WHERE by = 'dream'").await, [0]);
    b.run("DROP TRIGGER cut").await;

    b.t.reopen().await;
    b.night(NOW).await;
    let of_recipes: Vec<String> = server
        .requests()
        .iter()
        .filter(|request| request["max_tokens"] != json!(16))
        .map(|request| request["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(of_recipes.len(), 3, "each request counts, also one that was cut off");
    assert_eq!(HashSet::<&String>::from_iter(&of_recipes).len(), 1, "{of_recipes:?}");
    assert_eq!(b.texts("SELECT status FROM dreams").await, ["done"]);
    assert_eq!(b.numbers("SELECT COUNT(*) FROM memories WHERE source = 'dream'").await, [1]);
    assert_eq!(b.numbers("SELECT COUNT(*) FROM dreamt").await, [1]);
}

#[tokio::test]
async fn a_night_ends_after_three_dreams_in_a_row_that_failed_and_says_why() {
    let server = ModelServer::start().await;
    server.follow(|request| {
        let is_probe = request["max_tokens"] == json!(16);
        (std::time::Duration::ZERO, if is_probe { Reply::Text("yes".into()) } else { Reply::Status(400, "{}".into()) })
    });
    let b = bench(server.url()).await;
    b.night(NOW).await;
    assert_eq!(b.texts("SELECT status FROM dreams").await, ["failed"; 3]);
    assert!(b.numbers("SELECT COUNT(DISTINCT recipe_id) FROM dreams").await[0] >= 2, "the next one has its turn");
    b.night(NOW).await;
    assert_eq!(b.numbers("SELECT requests FROM dream_nights").await, [3]);
    let why = "Kuang stopped dreaming, because three dreams in a row have failed.";
    assert_eq!(b.texts("SELECT why FROM dream_nights").await, [why]);
}

#[tokio::test]
async fn failed_dreams_with_others_between_them_do_not_end_a_night() {
    let server = ModelServer::start().await;
    let count = std::sync::atomic::AtomicU32::new(0);
    server.follow_with(move |request| {
        // It is asked once more without the form of the answer.
        let (is_probe, is_again) = (request["max_tokens"] == json!(16), request["response_format"].is_null());
        let fails = !is_probe && (is_again || count.fetch_add(1, Ordering::Relaxed) % 3 < 2);
        (std::time::Duration::ZERO, if fails { Reply::Status(400, "{}".into()) } else { dreamt(&[]) })
    });
    let mut b = bench(server.url()).await;
    b.requests = 6;
    b.night(NOW).await;
    let expected = ["failed", "failed", "nothing", "failed", "failed", "nothing"];
    assert_eq!(b.texts("SELECT status FROM dreams ORDER BY id").await, expected);
}

/// It would be given the same counts again.
#[tokio::test]
async fn each_way_to_predict_is_asked_once_in_a_night() {
    let server = ModelServer::start().await;
    server.follow(|_| (std::time::Duration::ZERO, Reply::Text(r#"{"predictions": []}"#.into())));
    let b = predicting(&server).await;
    b.night(NOW).await;
    assert_eq!(server.requests().len(), 3);
    assert_eq!(b.numbers("SELECT DISTINCT recipe_id FROM dreams ORDER BY recipe_id").await, [7, 8, 9]);
    b.job().next(NOW).await.unwrap();
    assert_eq!(server.requests().len(), 3);
    let why = b.texts("SELECT COALESCE(why, '') FROM dream_nights").await;
    assert!(why[0].ends_with(ONE_PREDICTION_A_NIGHT) && why[0].matches(ONE_PREDICTION_A_NIGHT).count() == 1, "{why:?}");
}

#[tokio::test]
async fn a_night_that_has_used_all_its_requests_does_not_say_that_predictions_had_to_wait() {
    for requests in 1..=3 {
        let server = ModelServer::start().await;
        server.follow(|_| (std::time::Duration::ZERO, Reply::Text(r#"{"predictions": []}"#.into())));
        let mut b = predicting(&server).await;
        b.requests = requests;
        b.night(NOW).await;
        assert_eq!(server.requests().len(), requests as usize);
        let why = b.texts("SELECT COALESCE(why, '') FROM dream_nights").await;
        assert!(!why[0].contains(ONE_PREDICTION_A_NIGHT), "{requests}: {why:?}");
    }
}

const ONE_PREDICTION_A_NIGHT: &str =
    "More predictions can come in the next night, because nothing that they are made from changes before.";

/// With messages to count, and too few memories for anything else.
async fn predicting(server: &ModelServer) -> Bench {
    let mut b = dreaming(server.url(), &without_vectors()[..5]).await;
    let user = support::add_user(&b.t.pool, "ada").await;
    (b.predicts, b.phases) = (true, PHASES.to_vec());
    for (sql, count) in [
        (
            "INSERT INTO threads (id, user_id, name, origin, created_at, updated_at) VALUES (1, ?1, 'a', 'web', '', '')",
            1,
        ),
        ("INSERT INTO runs (thread_id, kind, status, created_at) VALUES (1, 'chat', 'done', ?2)", 8),
        (
            "INSERT INTO messages (thread_id, run_id, role, content, created_at)
             VALUES (1, (SELECT MAX(id) FROM runs), 'user', 'What is new?', ?2)",
            8,
        ),
    ] {
        for day in 1..=count {
            sqlx::query(sql).bind(user).bind(NOW - DAY * day).execute(&b.t.pool).await.unwrap();
        }
    }
    b
}

#[tokio::test]
async fn a_model_that_is_away_ends_the_dreaming_after_three_tries_also_over_a_restart() {
    let b = bench(nowhere()).await;
    for _ in 0..2 {
        // The job pauses after each of these.
        let job = b.job();
        while job.next(NOW).await.is_ok() {}
    }
    assert_eq!(b.numbers("SELECT COUNT(*) FROM nights WHERE ended_at IS NULL").await, [1]);
    b.night(NOW).await;
    assert_eq!(b.numbers("SELECT COUNT(*) FROM nights WHERE ended_at IS NULL").await, [0]);
    assert_eq!(b.numbers("SELECT requests FROM dream_nights").await, [3]);
    assert_eq!(b.texts("SELECT status FROM dreams").await, ["failed"; 3]);
    assert_eq!(b.numbers("SELECT COUNT(DISTINCT recipe_id) FROM dreams").await, [1]);
}

// Associations and rules

const FACTS: [&str; 12] = [
    "Mends old clocks at home.",
    "Rows across Lake Constance.",
    "Bakes sourdough bread weekly.",
    "Collects Icelandic stamps.",
    "Studies Portuguese grammar.",
    "Prefers trains without changes.",
    "Grows tomatoes on a balcony.",
    "Plays bass guitar loudly.",
    "Votes by post always.",
    "Keeps seven brown hens.",
    "Writes letters using ink.",
    "Reads maps before hiking.",
];

/// By the phases of the server, with these memories alone. Each vector has its angle in degrees.
async fn dreaming(url: Url, facts: &[(&str, Option<f32>)]) -> Bench {
    let mut b = bench(url).await;
    b.run("UPDATE memories SET state = 'deleted'").await;
    b.phases = vec![PhaseName::Association, PhaseName::Schema];
    b.memories.clear();
    for (fact, angle) in facts {
        let id = b.add(fact, false).await;
        if let Some(angle) = angle {
            b.turn(id, *angle).await;
        }
        b.memories.push(id);
    }
    let is_by_meaning = facts.iter().any(|(_, angle)| angle.is_some());
    b.real = Some(b.remembered(is_by_meaning, "x"));
    b
}

fn without_vectors() -> Vec<(&'static str, Option<f32>)> {
    FACTS.iter().map(|fact| (*fact, None)).collect()
}

impl Bench {
    async fn turn(&self, memory: i64, angle: f32) {
        let vector = [angle.to_radians().cos(), angle.to_radians().sin()];
        self.t.store.set_vector(Indexed::Memory, memory, MODEL, &vector).await.unwrap();
    }

    fn remembered(&self, by_meaning: bool, seed: &str) -> Remembered {
        let embeddings = Embeddings {
            base_url: nowhere(),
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
        let embedder = by_meaning.then(|| Arc::new(Embedder::new(&embeddings, Redactor::new([])).unwrap()));
        Remembered { store: self.t.store.clone(), embedder, seed: seed.to_owned() }
    }

    async fn distant(&self, seed: &str, settings: RecipeSettings) -> Result<Material, String> {
        let of = self.real.as_ref().unwrap();
        let recipe = Recipe { settings, ..known(1, PhaseName::Association, 0, 0).recipe };
        let phase = Association::new(Remembered { seed: seed.to_owned(), ..of.clone() });
        phase.material(&recipe, date(2026, 12, 10)).await.unwrap()
    }

    async fn similar(&self, settings: RecipeSettings, night: Date) -> Result<Material, String> {
        let recipe = Recipe { settings, ..known(4, PhaseName::Schema, 0, 0).recipe };
        Schema::new(self.real.clone().unwrap()).material(&recipe, night).await.unwrap()
    }

    async fn dreamt(&self) -> Vec<String> {
        self.texts("SELECT content FROM memories WHERE source = 'dream' AND state = 'active' ORDER BY id").await
    }
}

const BETWEEN: RecipeSettings = RecipeSettings { seeds: 8, low: 0.3, high: 0.6, most: 5, days_back: 30 };

#[tokio::test]
async fn with_too_few_memories_a_night_ends_without_a_request_and_says_why() {
    let server = answering().await;
    for (count, there) in [(0, "there are none"), (1, "there is 1"), (5, "there are 5"), (9, "there are 9")] {
        let b = dreaming(server.url(), &without_vectors()[..count]).await;
        b.night(NOW).await;
        let why = &b.texts("SELECT why FROM dream_nights").await[0];
        for phase in ["associations", "rules"] {
            assert!(why.contains(&format!("No {phase}: That takes at least 10 memories, and {there}.")), "{why}");
        }
        assert_eq!(b.numbers("SELECT COUNT(*) FROM nights WHERE ended_at IS NULL").await, [0]);
    }
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn by_meaning_an_association_gets_pairs_that_lie_as_far_apart_as_the_recipe_says() {
    let facts: Vec<(&str, Option<f32>)> =
        FACTS.iter().zip(0_u8..).map(|(fact, n)| (*fact, Some(f32::from(n) * 15.0))).collect();
    let b = dreaming(nowhere(), &facts).await;
    let angle = |id: &i64| b.memories.iter().position(|of| of == id).unwrap() as f64 * 15.0;
    let mut drawn = HashSet::new();
    for seed in ["a", "b", "c", "d"] {
        let material = b.distant(seed, BETWEEN).await.unwrap();
        assert_eq!(material, b.distant(seed, BETWEEN).await.unwrap(), "the same seed draws the same");
        assert!(material.memories.len() <= 8 && material.memories.len().is_multiple_of(2));
        for pair in material.memories.chunks(2) {
            let near = (angle(&pair[0]) - angle(&pair[1])).to_radians().cos();
            assert!((0.3..=0.6).contains(&near), "{near}");
        }
        assert_eq!(HashSet::<&i64>::from_iter(&material.memories).len(), material.memories.len());
        for (memory, number) in material.memories.iter().zip(1..) {
            let fact = FACTS[b.memories.iter().position(|of| of == memory).unwrap()];
            assert!(material.text.contains(&format!("{number}. \"{fact}\"\n")), "{}", material.text);
        }
        assert!(material.text.contains("at most 5 sentences"), "{}", material.text);
        drawn.insert(material.memories);
    }
    assert!(drawn.len() > 1);
    let four = b.distant("a", RecipeSettings { seeds: 4, ..BETWEEN }).await.unwrap();
    assert_eq!(four.memories.len(), 4);
    let none = b.distant("a", RecipeSettings { low: 0.967, high: 0.99, ..BETWEEN }).await;
    assert_eq!(
        none.unwrap_err(),
        "No two memories lie as far from each other as the recipe wants that were not looked at together in the last 14 nights."
    );
}

#[tokio::test]
async fn without_embeddings_an_association_gets_pairs_without_a_common_word() {
    let mut facts = without_vectors();
    // No more, or the words that these have would be in too many of all to say anything.
    for text in ["Ada mends shoes.", "Ada mends boats.", "Ada mends pots.", "Ada mends roofs."] {
        facts.push((text, None));
    }
    // The first one has a word of each of these too, in another form.
    facts[0].0 = "Is mending with Ada.";
    let b = dreaming(nowhere(), &facts).await;
    for seed in ["a", "b", "c", "d", "e"] {
        let material = b.distant(seed, BETWEEN).await.unwrap();
        for pair in material.texts.chunks(2) {
            assert!(!pair.iter().all(|text| text.contains("Ada")), "{pair:?}");
        }
    }
    // Vectors that are not made yet are as none.
    let of = b.remembered(true, "a");
    let recipe = known(1, PhaseName::Association, 0, 0).recipe;
    assert!(Association::new(of).material(&recipe, date(2026, 12, 10)).await.unwrap().is_ok());
}

#[tokio::test]
async fn what_is_not_in_use_a_guess_or_too_long_is_no_material() {
    let b = dreaming(nowhere(), &without_vectors()).await;
    b.t.store.delete_memory(b.memories[0]).await.unwrap();
    b.add(&format!("Walks {}", "farther ".repeat(70)), false).await;
    let guess = support::dream(&b.t, "Cherishes solitude.", &[], NOW).await;
    let useful = support::dream(&b.t, "Dislikes interruptions.", &[], NOW).await;
    b.run(&format!("UPDATE dreamt SET useful = CASE item WHEN {useful} THEN 1 ELSE 0 END")).await;
    let allowed: HashSet<i64> = b.memories[1..].iter().copied().chain([useful]).collect();
    let mut all = HashSet::new();
    for seed in 0..12 {
        let material = b.distant(&seed.to_string(), RecipeSettings { seeds: 12, ..BETWEEN }).await.unwrap();
        assert_eq!(
            material.memories.contains(&useful),
            material.text.contains("\"Dislikes interruptions.\" (only a guess)")
        );
        all.extend(material.memories);
    }
    assert!(!all.contains(&guess));
    assert_eq!(all, allowed);
}

#[tokio::test]
async fn an_association_needs_two_memories_and_says_something_that_none_of_them_says() {
    let b = dreaming(nowhere(), &without_vectors()).await;
    let material = b.distant("a", BETWEEN).await.unwrap();
    let phase = Association::new(b.real.clone().unwrap());
    let read = |from: Value, text: &str| {
        let written = phase.read(&json!({"dreams": [{"from": from, "text": text}]}), &material);
        written
            .into_iter()
            .map(|written| match written {
                Written::Memory { from, .. } => from,
                Written::Forecast(_) => panic!(),
            })
            .next()
    };
    let new = "Takes care of slow and quiet things.";
    let mut two = vec![material.memories[0], material.memories[2]];
    two.sort_unstable();
    assert_eq!(read(json!([1, 3]), new), Some(two.clone()));
    assert_eq!(read(json!([3, 1, 99, 1]), new), Some(two));
    for from in [json!([]), json!([1]), json!([1, 1]), json!([1, 99]), json!([0, 1]), json!("1, 2")] {
        assert_eq!(read(from.clone(), new), None, "{from}");
    }
    assert_eq!(read(json!([1, 2]), "Likes quiet things."), None, "19 characters");
    // In another order and with another word it is still the same.
    let first = &material.texts[0];
    let turned: Vec<&str> = first.trim_end_matches('.').split(' ').rev().collect();
    assert_eq!(read(json!([1, 2]), &format!("Surely {}", turned.join(" "))), None, "{first}");
    for nothing in [json!({"dreams": []}), json!({}), json!({"dreams": "none"})] {
        assert!(phase.read(&nothing, &material).is_empty());
    }
}

#[tokio::test]
async fn a_dream_of_something_from_outside_keeps_the_mark_unless_that_was_cleared() {
    for is_cleared in [false, true] {
        let server = ModelServer::start().await;
        let mut b = dreaming(server.url(), &without_vectors()).await;
        (b.requests, b.phases) = (1, vec![PhaseName::Association]);
        // Of all of them, because chance says which are drawn and the dream names only two.
        b.run("UPDATE memories SET outside = 1 WHERE state = 'active'").await;
        if is_cleared {
            clear_all(&b).await;
        }
        let answer = json!({"dreams": [{"from": [1, 2], "text": "Takes care of slow and quiet things."}]});
        server.reply(Reply::Text(answer.to_string()));
        b.night(NOW).await;
        let sql = "SELECT outside FROM memories WHERE source = 'dream' AND NOT stated";
        assert_eq!(b.numbers(sql).await, [i64::from(!is_cleared)]);
    }
}

/// The model saw it, so it can have led to what is said of the others.
#[tokio::test]
async fn one_text_from_outside_marks_all_that_is_dreamt_beside_it() {
    let b = dreaming(nowhere(), &without_vectors()).await;
    let plain = b.distant("a", BETWEEN).await.unwrap();
    assert!(!plain.outside);
    b.run(&format!("UPDATE memories SET outside = 1 WHERE id = {}", plain.memories[7])).await;
    let marked = b.distant("a", BETWEEN).await.unwrap();
    let answer = json!({"dreams": [{"from": [1, 2], "text": "Takes care of slow and quiet things."}]});
    let written = Association::new(b.real.clone().unwrap()).read(&answer, &marked);
    assert!(marked.outside && matches!(written[..], [Written::Memory { outside: true, .. }]), "{written:?}");
}

/// Three groups of four that are near to each other.
fn groups() -> Vec<(&'static str, Option<f32>)> {
    FACTS.iter().zip(0_u8..).map(|(fact, n)| (*fact, Some(f32::from(n / 4) * 90.0 + f32::from(n % 4)))).collect()
}

fn ruling() -> impl Fn(&Value) -> (std::time::Duration, Reply) + Send + Sync + 'static {
    let count = std::sync::atomic::AtomicU32::new(0);
    move |_| {
        let number = count.fetch_add(1, Ordering::Relaxed);
        let words: Vec<String> = (0..5).map(|word| format!("{word}of{number}")).collect();
        (std::time::Duration::ZERO, Reply::Text(json!({"rule": words.join(" ")}).to_string()))
    }
}

#[tokio::test]
async fn a_rule_leaves_its_members_active_and_names_them() {
    let server = ModelServer::start().await;
    server.follow_with(ruling());
    let mut b = dreaming(server.url(), &groups()).await;
    (b.phases, b.requests) = (vec![PhaseName::Schema], 1);
    b.night(NOW).await;
    let members = b.numbers("SELECT memory_id FROM dreamt_from ORDER BY 1").await;
    assert!(b.memories.chunks(4).any(|group| group == members), "{members:?}");
    assert_eq!(b.dreamt().await, ["0of0 1of0 2of0 3of0 4of0"]);
    let active = b.numbers("SELECT id FROM memories WHERE state = 'active' AND source <> 'dream' ORDER BY id").await;
    assert_eq!(active, b.memories);
}

#[tokio::test]
async fn a_group_is_not_dreamt_about_again_within_14_nights_also_if_nothing_came_of_it() {
    for answers in [true, false] {
        let server = ModelServer::start().await;
        if answers {
            server.follow_with(ruling());
        } else {
            server.follow(|_| (std::time::Duration::ZERO, Reply::Text(json!({"rule": ""}).to_string())));
        }
        let mut b = dreaming(server.url(), &groups()).await;
        b.phases = vec![PhaseName::Schema];
        b.night(NOW).await;
        // Each of the three once, and then there is no more, although the night has twelve requests.
        assert_eq!(server.requests().len(), 3);
        let why = &b.texts("SELECT why FROM dream_nights").await[0];
        assert!(
            why.contains("No rules: No three memories are similar enough that were not dreamt about in the last 14"),
            "{why}"
        );
        assert_eq!(b.numbers("SELECT COUNT(DISTINCT memory_id) FROM dreamt_from").await, [12]);
        assert_eq!(b.dreamt().await.len(), if answers { 3 } else { 0 });
        b.night(NOW + DAY * 13).await;
        assert_eq!(server.requests().len(), 3);
        b.night(NOW + DAY * 14).await;
        assert_eq!(server.requests().len(), 6);
    }
}

#[tokio::test]
async fn a_group_has_three_to_as_many_members_as_the_recipe_has_seeds_each_near_to_each_other() {
    let night = date(2026, 12, 10);
    // In steps of 20 degrees, so that three are within 40 and four are not.
    let facts: Vec<(&str, Option<f32>)> =
        FACTS.iter().zip(0_u8..).map(|(fact, n)| (*fact, Some(f32::from(n) * 20.0))).collect();
    let b = dreaming(nowhere(), &facts).await;
    let material = b.similar(RecipeSettings { high: 0.76, ..BETWEEN }, night).await.unwrap();
    let mut places: Vec<i64> = material.memories.iter().map(|id| id - b.memories[0]).collect();
    places.sort_unstable();
    assert_eq!((places.len(), places[2] - places[0]), (3, 2), "{places:?}");
    assert!(b.similar(RecipeSettings { high: 0.9, ..BETWEEN }, night).await.is_err());

    let facts: Vec<_> = FACTS.iter().map(|fact| (*fact, Some(0.0))).collect();
    let b = dreaming(nowhere(), &facts).await;
    for seeds in [4, 12] {
        let material = b.similar(RecipeSettings { seeds, ..BETWEEN }, night).await.unwrap();
        assert_eq!(material.memories.len(), seeds as usize);
    }

    // By their words.
    let mut facts = without_vectors();
    facts.extend([
        ("Ada mends clocks gladly.", None),
        ("Ada mends clocks slowly.", None),
        ("Ada mends clocks daily.", None),
    ]);
    let b = dreaming(nowhere(), &facts).await;
    let material = b.similar(BETWEEN, night).await.unwrap();
    assert_eq!(material.memories.len(), 3);
    assert!(material.texts.iter().all(|text| text.starts_with("Ada")), "{material:?}");
}

#[tokio::test]
async fn what_nearly_equals_a_memory_an_example_or_another_dream_is_not_saved() {
    let server = ModelServer::start().await;
    let mut b = dreaming(server.url(), &without_vectors()).await;
    (b.requests, b.phases) = (1, vec![PhaseName::Association]);
    b.add("Takes the night train to see the sea.", false).await;
    let gone = b.add("Wants to live alone on a small island.", false).await;
    b.t.store.delete_memory(gone).await.unwrap();
    // Only what chance has drawn is seen by the phase itself.
    b.run("UPDATE memories SET content = content || char(10) || replace(printf('%500s', ''), ' ', '.') WHERE content LIKE 'Takes the night%'").await;
    let of = |text: &str| json!({"from": [1, 2], "text": text});
    let escaped = format!("\u{200b}{}", "Takes care of slow and quiet things.");
    let answer = json!({"dreams": [
        of("Takes a night train to see the sea."),
        of("Wants to live alone on some small island."),
        of("The user has little time in the morning because of rowing."),
        of(&escaped),
        of("Takes good care of slow and quiet things."),
        of("Plans each journey weeks ahead."),
        of("Trusts neighbours more than companies."),
        of("Finds beauty in worn objects."),
        of("Would rather repair than replace."),
        of("Measures success by free afternoons."),
    ]});
    server.reply(Reply::Text(answer.to_string()));
    b.night(NOW).await;
    let expected = [
        "Takes care of slow and quiet things.",
        "Plans each journey weeks ahead.",
        "Trusts neighbours more than companies.",
        "Finds beauty in worn objects.",
        "Would rather repair than replace.",
    ];
    assert_eq!(b.dreamt().await.iter().map(|text| text.replace('\u{200b}', "")).collect::<Vec<_>>(), expected);
}

#[tokio::test]
async fn an_answer_without_anything_is_a_fair_one_and_one_that_cannot_be_used_is_not() {
    let server = ModelServer::start().await;
    let mut b = dreaming(server.url(), &without_vectors()).await;
    b.phases = vec![PhaseName::Association];
    let known =
        json!({"dreams": [{"from": [1, 2], "text": "The user has little time in the morning because of rowing."}]});
    let of_nothing = json!({"dreams": [{"from": [1], "text": " "}]});
    for (night, (answer, is_refused)) in (1..).zip([
        (json!({"dreams": []}).to_string(), 0),
        ("{}".to_owned(), 0),
        (of_nothing.to_string(), 0),
        (known.to_string(), 1),
        ("I had no dream.".to_owned(), 1),
    ]) {
        b.run("DELETE FROM dream_nights; DELETE FROM dreamt_from").await;
        server.reply(Reply::Text(answer.clone()));
        b.requests = 1;
        b.night(NOW + DAY * night).await;
        let found = b.texts("SELECT status || is_refused FROM dreams ORDER BY id").await;
        assert_eq!(i32::try_from(found.len()).unwrap(), night, "{answer}");
        assert_eq!(found.last(), Some(&format!("nothing{is_refused}")), "{answer}");
    }
}

#[tokio::test]
async fn an_example_in_the_task_of_a_recipe_is_not_saved_either() {
    let server = ModelServer::start().await;
    let mut b = dreaming(server.url(), &without_vectors()).await;
    (b.requests, b.phases) = (1, vec![PhaseName::Association]);
    let example = "Counts the steps of each stairway.";
    b.run(
        "UPDATE recipes SET prompt = 'Find it, such as \"Counts the steps of each stairway.\"
         or ”Likes the smell of rain.” or ‘Owns a red kite.’ or ‹Sings in the shower.› or ''Hates the sister''s parrot.'''",
    )
    .await;
    let of = |text: &str| json!({"from": [1, 2], "text": text});
    let answer = [
        example,
        "Likes the smell of rain.",
        "Owns a red kite.",
        "Sings in the shower.",
        "Hates the sister's parrot.",
        "Plans each journey weeks ahead.",
    ];
    server.reply(Reply::Text(json!({"dreams": answer.map(of)}).to_string()));
    b.night(NOW).await;
    assert_eq!(b.dreamt().await, ["Plans each journey weeks ahead."]);
}

#[tokio::test]
async fn recipes_differ_in_numbers_and_each_prompt_has_its_form_apart() {
    let server = ModelServer::start().await;
    server.follow(|_| (std::time::Duration::ZERO, Reply::Text("{}".into())));
    let mut facts = without_vectors();
    facts.extend([
        ("Ada mends clocks gladly.", None),
        ("Ada mends clocks slowly.", None),
        ("Ada mends clocks daily.", None),
    ]);
    let b = dreaming(server.url(), &facts).await;
    b.night(NOW).await;
    let systems: HashSet<String> = server
        .requests()
        .iter()
        .map(|request| request["messages"][0]["content"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(systems.len(), 2);
    for (prompt, nothing) in [(ASSOCIATION, "{\"dreams\": []}"), (SCHEMA, "{\"rule\": \"\"}")] {
        let (task, form) = prompt.split_once("<!-- format -->").unwrap();
        assert!(form.contains(nothing) && form.contains("Answer with one JSON object") && !task.contains("JSON"));
        assert!(systems.contains(&format!("{}\n\n{}", task.trim(), form.trim())));
    }
}

#[test]
fn a_prompt_of_the_owner_needs_the_line_above_the_form() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("prompts/dream");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("schema.txt"), "Find a rule.\n<!-- format -->\nAnswer with JSON.").unwrap();
    assert!(kuang::engine::prompt::Prompts::load(data.path()).unwrap().dream_schema.starts_with("Find a rule."));
    std::fs::write(dir.join("schema.txt"), "Find a rule.").unwrap();
    let error = kuang::engine::prompt::Prompts::load(data.path()).unwrap_err().to_string();
    assert!(error.contains("schema.txt") && error.contains("<!-- format -->"), "{error}");
}

/// A chat on the same machine has to get on meanwhile, and a night has many dreams.
#[tokio::test]
async fn in_a_large_store_the_search_ends_soon() {
    for (by_meaning, limit, count) in [(false, MOST_BY_WORDS, 1_200), (true, MOST_BY_MEANING, 5_200)] {
        let b = dreaming(nowhere(), &without_vectors()[..1]).await;
        b.run("DELETE FROM memories").await;
        // No two are alike, so the search for a group looks at all.
        b.run(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
             INSERT INTO memories (content, sameness, state, source, created_at)
             SELECT 'Aa' || i || 'x bb' || i || 'x cc' || i || 'x dd' || i || 'x', i, 'active', 'chat',
                    '2026-11-01T00:00:00Z' FROM n"
        ))
        .await;
        if by_meaning {
            let ids = b.numbers("SELECT id FROM memories").await;
            let mut number = 1_u64;
            let mut tx = b.t.pool.begin().await.unwrap();
            for id in ids {
                let mut vector = Vec::with_capacity(32);
                for _ in 0..32 {
                    number = number.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    vector.push((number >> 40) as f32 / 8_388_608.0 - 1.0);
                }
                let length = vector.iter().map(|of| of * of).sum::<f32>().sqrt();
                let vector: Vec<u8> = vector.iter().flat_map(|of| (of / length).to_le_bytes()).collect();
                sqlx::query("INSERT INTO vectors (kind, item, model, vector) VALUES ('memory', ?, ?, ?)")
                    .bind(id)
                    .bind(MODEL)
                    .bind(vector)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
            }
            tx.commit().await.unwrap();
        }
        let b = Bench { real: Some(b.remembered(by_meaning, "x")), ..b };
        let began = std::time::Instant::now();
        let none = b.similar(RecipeSettings { high: 0.999, ..BETWEEN }, date(2026, 12, 10)).await;
        let took = began.elapsed();
        assert!(none.is_err(), "{none:?}");
        println!("{limit} of {count}: {took:?}");
        assert!(took.as_secs() < 30, "{took:?}");
    }
}

/// As the prompts teach a model to write them, and in two languages.
#[tokio::test]
async fn words_that_many_memories_have_say_nothing_about_what_is_near() {
    let english = [
        "rows at dawn",
        "collects stamps",
        "bakes sourdough",
        "studies Portuguese",
        "grows tomatoes",
        "plays bass",
        "repairs clocks",
        "likes cats",
        "likes tea",
        "likes jazz",
    ];
    let german = [
        "rudert morgens",
        "sammelt Briefmarken",
        "backt Sauerteig",
        "lernt Portugiesisch",
        "zieht Tomaten",
        "spielt Bass",
        "repariert Uhren",
        "mag Katzen",
        "mag Tee",
        "mag Jazz",
    ];
    let english = english.iter().map(|of| format!("The user {of}."));
    let texts: Vec<String> = english.chain(german.iter().map(|of| format!("Der Nutzer {of}."))).collect();
    for texts in [&texts[..], &texts[..10], &texts[10..]] {
        let facts: Vec<(&str, Option<f32>)> = texts.iter().map(|text| (text.as_str(), None)).collect();
        let b = dreaming(nowhere(), &facts).await;
        assert_eq!(b.distant("a", BETWEEN).await.unwrap().memories.len(), 8);
        let group = b.similar(BETWEEN, date(2026, 12, 10)).await;
        assert!(group.is_err(), "{group:?}");
    }
    let mut facts: Vec<(&str, Option<f32>)> = texts.iter().map(|text| (text.as_str(), None)).collect();
    let about = [
        "The user keeps the red bicycle indoors.",
        "The user oils the red bicycle weekly.",
        "The user rides the red bicycle daily.",
    ];
    facts.extend(about.map(|text| (text, None)));
    let b = dreaming(nowhere(), &facts).await;
    let group = b.similar(RecipeSettings { high: 0.5, ..BETWEEN }, date(2026, 12, 10)).await.unwrap();
    assert!(group.texts.len() == 3 && group.texts.iter().all(|text| about.contains(&text.as_str())), "{group:?}");
}

#[tokio::test]
async fn two_that_were_looked_at_together_rest_for_14_nights() {
    for answers in [true, false] {
        let server = ModelServer::start().await;
        let count = std::sync::atomic::AtomicU32::new(0);
        server.follow_with(move |_| {
            let number = count.fetch_add(1, Ordering::Relaxed);
            let words: Vec<String> = (0..5).map(|word| format!("{word}of{number}")).collect();
            let dreams = if answers { json!([{"from": [1, 2], "text": words.join(" ")}]) } else { json!([]) };
            (std::time::Duration::ZERO, Reply::Text(json!({"dreams": dreams}).to_string()))
        });
        let mut b = dreaming(server.url(), &without_vectors()).await;
        b.phases = vec![PhaseName::Association];
        let shown = || {
            let of = |request: &Value| -> Vec<usize> {
                let text = request["messages"][1]["content"].as_str().unwrap();
                (0..FACTS.len()).filter(|place| text.contains(FACTS[*place])).collect()
            };
            server.requests().iter().map(of).collect::<Vec<_>>()
        };
        for night in 0..5 {
            b.night(NOW + DAY * night).await;
        }
        let before = shown();
        let mut together = HashSet::new();
        for facts in &before {
            let pairs = facts
                .iter()
                .flat_map(|one| facts.iter().filter(move |other| *other > one).map(move |other| (*one, *other)));
            assert!(pairs.fold(false, |is_new, pair| together.insert(pair) | is_new), "{facts:?}");
        }
        assert_eq!(together.len(), 66, "each two of the twelve");
        let why = &b.texts("SELECT COALESCE(why, '') FROM dream_nights ORDER BY night").await[4];
        assert!(why.contains("that were not looked at together in the last 14 nights"), "{why}");
        b.night(NOW + DAY * 20).await;
        assert!(shown().len() > before.len());
    }
}

#[tokio::test]
async fn what_was_looked_at_is_found_by_the_recipes() {
    let queries = [
        (
            "each",
            "FROM recipes r CROSS JOIN dreams d ON d.recipe_id = r.id\n",
            "dreams_recipe (recipe_id=? AND night>?)",
        ),
        ("two together", "AND o.memory_id > f.memory_id", "dreams_recipe (recipe_id=? AND night>?)"),
    ];
    support::assert_plans(&queries, &["SCAN r", "USE TEMP B-TREE FOR DISTINCT"]).await;
}
