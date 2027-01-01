//! Dreaming at night: which recipes a night draws, how many requests it takes, and what is saved of a dream.

#![allow(clippy::unwrap_used)]

mod support;

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::civil::{Date, date, time as clock};
use kuang::dream::recipes::{Known, Recipe, RecipeSettings, Recipes};
use kuang::dream::{DreamParts, Dreams, Event, Form, Material, Phase, PhaseName, Registered, Written};
use kuang::evolution::night::{Housekeeping, HousekeepingParts, NightReport, Nights, Window};
use kuang::evolution::odds::Random;
use kuang::files::Files;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::store::changes::{Kind, Source, Undone, What};
use kuang::store::memories::{Added, MemoryState, NewMemory};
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

/// Gives the memories that it was made with, and saves what the model says under `dreams`.
struct StandIn {
    name: PhaseName,
    memories: Vec<i64>,
    has_material: Arc<AtomicBool>,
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
            outside: false,
        }))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        let texts = answer["dreams"].as_array().into_iter().flatten().filter_map(Value::as_str);
        let memories = texts.map(|text| Written::Memory {
            text: text.to_owned(),
            from: material.memories.clone(),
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
}

async fn bench(url: Url) -> Bench {
    let t = store().await;
    t.store.add_first_recipes(NOW).await.unwrap();
    // The first night of all is never made up.
    let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'dreams', ?)";
    sqlx::query(sql).bind(NOW - DAY).execute(&t.pool).await.unwrap();
    let mut b =
        Bench { t, url, phases: PHASES.to_vec(), memories: Vec::new(), has_material: Arc::default(), requests: 12 };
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
        (std::time::Duration::ZERO, dreamt(&[&format!("Thought number {number} about chess and bicycles.")]))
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
            has_material: self.has_material.clone(),
        };
        let phases = self.phases.iter().map(|name| Registered::new(stand_in(name), "Dream of it."));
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
    Known { recipe, useful, useless }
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
           (1, 2, '2026-12-01', 'done', ''), (2, 2, '2026-12-03', 'done', ''), (3, 4, '2026-12-02', 'failed', '');
         INSERT INTO dreamt (dream_id, kind, item, useful) VALUES
           (1, 'memory', 1, 1), (1, 'memory', 2, 0), (2, 'memory', 3, 1), (2, 'memory', 4, NULL), (2, 'forecast', 1, 1);
         UPDATE recipes SET state = 'replaced' WHERE id = 1",
    )
    .await;
    let recipes = b.t.store.recipes(&[PhaseName::Association, PhaseName::Schema], 5).await.unwrap();
    let found: Vec<_> = recipes.known.iter().map(|of| (of.recipe.id, of.useful, of.useless)).collect();
    assert_eq!(found, [(2, 3, 1), (3, 0, 0), (4, 0, 0), (5, 0, 0), (6, 0, 0)]);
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
        (s.evolution.housekeeping, s.evolution.dreams) = (true, true);
        s.backends[0].base_url = Some(server.url());
    })
    .await;
    let sql = "INSERT INTO nights (day, job, ended_at) VALUES ('before', 'dreams', ?)";
    sqlx::query(sql).bind(OffsetDateTime::now_utc() - DAY).execute(&a.st.pool).await.unwrap();
    a.st.service.resume().await.unwrap();
    let user = users::by_username(&a.st.pool, "alice").await.unwrap().unwrap();
    let NightReport { done, left, undreamt } = a.st.service.night(&user).await.unwrap();
    assert!(done.is_empty() && left.is_empty(), "{done:?} {left:?}");
    assert_eq!(undreamt.unwrap(), "Kuang did not dream, because it has no way to do that yet.");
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
    assert_eq!(b.texts("SELECT status FROM dreams").await, ["nothing"]);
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
async fn a_request_that_the_model_refuses_counts_and_the_next_recipe_has_its_turn() {
    let server = ModelServer::start().await;
    server.follow(|request| {
        let is_probe = request["max_tokens"] == json!(16);
        (std::time::Duration::ZERO, if is_probe { Reply::Text("yes".into()) } else { Reply::Status(400, "{}".into()) })
    });
    let mut b = bench(server.url()).await;
    b.requests = 4;
    b.night(NOW).await;
    assert_eq!(b.texts("SELECT status FROM dreams").await, ["failed"; 4]);
    assert!(b.numbers("SELECT COUNT(DISTINCT recipe_id) FROM dreams").await[0] >= 3);
    b.night(NOW).await;
    assert_eq!(b.numbers("SELECT requests FROM dream_nights").await, [4]);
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
