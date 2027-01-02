//! What is left out of a prompt by chance, in which order memories come, and what is counted of both.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::config::{Evolution, LeaveOut};
use kuang::evolution::odds::{Counts, better};
use kuang::evolution::rules::SOURCE_CERTAINTY;
use kuang::store::changes::Source;
use kuang::store::memories::{Added, NewMemory};
use kuang::store::skills::{AddedVersion, NewVersion};
use kuang::store::{NewMessage, Run, RunStatus, Verdict, VerdictSource};
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine_with};
use support::model_server::Reply;
use time::macros::datetime;
use time::{Duration, OffsetDateTime};

const MORE: &str = "There can be more about the user than is listed here. NEVER say that you do not know something about the \
                    user only because it is not listed. Look for it with recall first.";
const MORE_SKILLS: &str = "There can be more skills than are listed here. Look for one with the action search of skill \
                           before you say that you have none for something.";
/// All that may be left out is, but each source is not drawn for.
const ALL: LeaveOut = LeaveOut { each: 1.0, source: 0.0 };

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Leaves out all that may be left out.
async fn leaving_out() -> Fixture {
    engine_with(|settings| settings.evolution.leave_out = ALL).await
}

async fn put(f: &Fixture, content: &str, outside: bool) -> i64 {
    let memory =
        NewMemory { content: content.into(), source: Source::Chat, stated: false, outside, quote: None, asked: None };
    let Added::New(memory) = f.store.store.add_memory(memory, OffsetDateTime::now_utc()).await.unwrap() else {
        panic!("already there")
    };
    memory.id
}

async fn put_skill(f: &Fixture, name: &str) -> i64 {
    let version = NewVersion {
        name: name.into(),
        summary: Some(format!("Does the {name}.")),
        documentation: format!("Do the {name} slowly."),
        source: Source::Chat,
        outside: true,
        asked: None,
    };
    let AddedVersion::New(added) = f.store.store.add_version(version, OffsetDateTime::now_utc()).await.unwrap() else {
        panic!("already there")
    };
    added.skill.id
}

/// Runs of another thread that were given this.
async fn uses(f: &Fixture, kind: &str, item: i64, count: usize) {
    for _ in 0..count {
        let run = ended(f, "unknown", 0).await;
        given(f, run, kind, item, false).await;
    }
}

/// A run of another thread that has ended so many days ago.
async fn ended(f: &Fixture, verdict: &str, days: i64) -> i64 {
    let thread = f.store.store.thread(f.store.user, Some("Other"), kuang::store::Origin::Web).await.unwrap().id;
    let at = OffsetDateTime::now_utc() - Duration::days(days);
    let sql =
        "INSERT INTO runs (thread_id, kind, status, verdict, created_at, ended_at) VALUES (?, 'chat', 'done', ?, ?, ?)";
    let run = sqlx::query(sql).bind(thread).bind(verdict).bind(at).bind(at).execute(&f.store.pool).await.unwrap();
    run.last_insert_rowid()
}

async fn given(f: &Fixture, run: i64, kind: &str, item: i64, withheld: bool) {
    let sql = "INSERT INTO shown (run_id, kind, item, place, version_id, met, not_met, withheld)
               SELECT ?1, ?2, ?3, 0, version_id, 0, 0, ?4
               FROM (SELECT MAX(id) AS version_id FROM skill_versions WHERE skill_id = ?3 AND ?2 = 'skill')";
    sqlx::query(sql).bind(run).bind(kind).bind(item).bind(withheld).execute(&f.store.pool).await.unwrap();
}

/// Something that could be left out of the prompt of the run, and whether the draw for its source did so.
async fn possible(f: &Fixture, run: i64, kind: &str, item: i64, left_out: bool) {
    given(f, run, kind, item, left_out).await;
    let sql = "UPDATE shown SET could_be_withheld = 1, source_withheld = ? WHERE run_id = ? AND kind = ? AND item = ?";
    sqlx::query(sql).bind(left_out).bind(run).bind(kind).bind(item).execute(&f.store.pool).await.unwrap();
}

async fn effect(f: &Fixture, memory: i64, verdict: &str, relied: bool, misled: bool) {
    let run = ended(f, verdict, 0).await;
    let sql = "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, ?, ?, 'm')";
    sqlx::query(sql).bind(run).bind(memory).bind(relied).bind(misled).execute(&f.store.pool).await.unwrap();
}

/// Kind, number and mark of what the run was given and what was left out.
async fn saved(f: &Fixture, run: &Run) -> Vec<(String, i64, bool)> {
    let sql = "SELECT kind, item, withheld FROM shown WHERE run_id = ? ORDER BY kind, place";
    sqlx::query_as(sql).bind(run.id).fetch_all(&f.store.pool).await.unwrap()
}

/// The last system prompt from the heading of the memories on, up to the next section.
fn about_user(f: &Fixture) -> Option<String> {
    let requests = f.server.requests();
    let system = requests.last().unwrap()["messages"][0]["content"].as_str().unwrap().to_owned();
    let (_, rest) = system.split_once("# What you know about the user\n\n")?;
    let end = rest.find("\n\n# ").or_else(|| rest.find("\n\nCurrent date")).unwrap();
    Some(rest[..end].split_once("not a request now.").unwrap().1.trim().to_owned())
}

async fn asks(f: &Fixture, text: &str) -> Run {
    f.server.reply(Reply::Text("Yes.".into()));
    let run = f.ask(text).await;
    assert_eq!(run.status, RunStatus::Done);
    run
}

/// Has the run make the call and gives its result.
async fn called(f: &Fixture, run: &Run, tool: &str, arguments: Value) -> String {
    f.server.reply(calls(&[(tool, arguments)]));
    for _ in 0..2 {
        f.advance(run).await;
    }
    f.last(run).await.content
}

#[tokio::test]
async fn a_memory_that_is_left_out_is_not_in_the_prompt_but_is_found() {
    let f = leaving_out().await;
    let boat = put(&f, "The user has a boat.", true).await;
    let (dog, cat) = (put(&f, "The user has a dog.", false).await, put(&f, "The user has a cat.", false).await);
    uses(&f, "memory", boat, 10).await;

    let run = f.send("What do I have?").await;
    let told = called(&f, &run, "search_web", json!({"wrong": 1})).await;
    assert!(!told.is_empty());

    assert_eq!(about_user(&f).unwrap(), format!("- The user has a dog.\n- The user has a cat.\n\n{MORE}"));
    let memory = |item, withheld| ("memory".to_owned(), item, withheld);
    assert_eq!(saved(&f, &run).await, [memory(boat, true), memory(dog, false), memory(cat, false)]);
    let shown = f.store.store.given_to(run.id).await.unwrap().memories;
    assert_eq!(shown.iter().map(|memory| memory.id).collect::<Vec<_>>(), [dog, cat]);
    assert!(!f.run(&run).await.outside, "what is not in the prompt marks nothing");

    let found = called(&f, &run, "recall", json!({"query": "boat"})).await;
    assert!(found.contains("The user has a boat."), "{found}");
    assert!(f.run(&run).await.outside);
}

#[tokio::test]
async fn a_dream_is_told_as_a_guess_in_the_prompt_and_by_recall() {
    let f = engine_with(|s| s.memory.shown = 2).await;
    put(&f, "The user has a boat.", false).await;
    support::dream(&f.store, "The user likes still water.", &[], OffsetDateTime::now_utc()).await;
    asks(&f, "Hello").await;
    let guess = "- Your own guess, NOT said by the user: The user likes still water.";
    assert_eq!(about_user(&f).unwrap(), format!("- The user has a boat.\n{guess}"));

    for text in ["The user has a dog called Rex.", "The user has a cat called Mia."] {
        put(&f, text, false).await;
    }
    let run = f.send("What of Rex and Mia?").await;
    let found = called(&f, &run, "recall", json!({"query": "still water"})).await;
    assert!(found.contains(guess), "{found}");
}

/// Or guesses would take the places of what is known.
#[tokio::test]
async fn a_prompt_has_three_dreams_at_most_without_those_that_have_proved_useful() {
    // All fit, and not all do.
    for shown in [40, 7] {
        let f = engine_with(|s| s.memory.shown = shown).await;
        put(&f, "The user has a boat.", false).await;
        for water in ["lakes", "rivers", "ponds", "seas", "springs", "falls"] {
            let text = format!("The user likes boats on {water}.");
            support::dream(&f.store, &text, &[], OffsetDateTime::now_utc()).await;
        }
        for pet in ["dog", "cat"] {
            put(&f, &format!("The user has a {pet} on the boat."), false).await;
        }
        let guesses = |f: &Fixture| about_user(f).unwrap().matches("Your own guess").count();
        asks(&f, "Which boats on lakes, rivers, ponds, seas, springs and falls do I like?").await;
        assert_eq!(guesses(&f), 3, "{shown}");
        sqlx::query("UPDATE dreamt SET useful = item < 5").execute(&f.store.pool).await.unwrap();
        asks(&f, "Which boats on lakes, rivers, ponds, seas, springs and falls do I like?").await;
        assert!(guesses(&f) > 3, "{shown}");
    }
}

#[tokio::test]
async fn with_the_only_memory_left_out_the_prompt_still_says_that_something_is_known() {
    let mut f = leaving_out().await;
    let boat = put(&f, "The user has a boat.", false).await;
    uses(&f, "memory", boat, 10).await;
    asks(&f, "Do I have a boat?").await;
    assert_eq!(about_user(&f).unwrap(), MORE);

    // No prompt names a tool that is not there.
    f.restart(|settings| {
        settings.tools.insert("recall".into(), kuang::config::Permission::Deny);
    });
    asks(&f, "Do I have a boat?").await;
    assert_eq!(about_user(&f).unwrap(), MORE.strip_suffix(" Look for it with recall first.").unwrap());
}

#[tokio::test]
async fn a_restart_keeps_what_was_left_out_and_what_was_not() {
    for (before, after) in [(ALL, LeaveOut::NOTHING), (LeaveOut::NOTHING, ALL)] {
        let mut f = engine_with(|settings| settings.evolution.leave_out = before).await;
        let boat = put(&f, "The user has a boat.", false).await;
        put(&f, "The user has a dog.", false).await;
        uses(&f, "memory", boat, 10).await;
        let run = f.send("What do I have?").await;
        called(&f, &run, "search_web", json!({"wrong": 1})).await;
        let (prompt, first) = (about_user(&f), saved(&f, &run).await);
        assert_eq!(first[0].2, before == ALL);

        f.settings.evolution.leave_out = after;
        f.reboot().await;
        f.server.reply(Reply::Text("Yes.".into()));
        f.drive(&run).await;
        assert_eq!((about_user(&f), saved(&f, &run).await), (prompt, first));
    }
}

#[tokio::test]
async fn a_skill_that_is_left_out_is_not_listed_but_is_found() {
    let f = leaving_out().await;
    let (washing, ironing) = (put_skill(&f, "washing").await, put_skill(&f, "ironing").await);
    uses(&f, "skill", washing, 10).await;
    sqlx::query("UPDATE skill_versions SET outside = 0 WHERE skill_id = ?")
        .bind(ironing)
        .execute(&f.store.pool)
        .await
        .unwrap();

    let run = f.send("Do the washing.").await;
    let found = called(&f, &run, "skill", json!({"action": "search", "query": "washing"})).await;

    let system = f.server.requests()[0]["messages"][0]["content"].as_str().unwrap().to_owned();
    assert!(system.contains("- ironing: ") && !system.contains("- washing: "), "{system}");
    assert!(system.contains(MORE_SKILLS), "{system}");
    let skill = |item, withheld| ("skill".to_owned(), item, withheld);
    assert_eq!(saved(&f, &run).await, [skill(ironing, false), skill(washing, true)]);
    assert_eq!(f.store.store.given_to(run.id).await.unwrap().skills, [("ironing".to_owned(), 1)]);
    assert!(found.contains("washing"), "{found}");
    let read = called(&f, &run, "skill", json!({"action": "read", "skill_name": "washing"})).await;
    assert!(read.contains("Do the washing slowly."), "{read}");
}

#[tokio::test]
async fn what_was_in_fewer_than_ten_prompts_is_not_left_out() {
    let f = leaving_out().await;
    let boat = put(&f, "The user has a boat.", false).await;
    uses(&f, "memory", boat, 9).await;
    // A prompt that it was left out of is none.
    given(&f, ended(&f, "met", 0).await, "memory", boat, true).await;
    assert!(!saved(&f, &asks(&f, "Hello.").await).await[0].2);
    assert!(saved(&f, &asks(&f, "Hello.").await).await[0].2);
}

#[tokio::test]
async fn nothing_from_this_conversation_and_nothing_just_saved_in_the_thread_is_left_out() {
    let f = leaving_out().await;
    let boat = put(&f, "The user has a boat.", false).await;
    uses(&f, "memory", boat, 10).await;
    let first = asks(&f, "I have a boat.").await;
    let from = async |run: i64, days: i64| {
        let sql = "UPDATE memories SET run_id = ?, created_at = ?";
        let at = OffsetDateTime::now_utc() - Duration::days(days);
        sqlx::query(sql).bind(run).bind(at).execute(&f.store.pool).await.unwrap();
    };
    let is_left_out = async || saved(&f, &asks(&f, "Go on.").await).await[0].2;

    from(first.id, 30).await;
    assert!(!is_left_out().await, "it is from this conversation");
    let hidden = NewMessage { hidden: true, ..f.first("Greet the user.") };
    let greeting = f.store.store.start_over(f.thread, hidden).await.unwrap().unwrap();
    f.server.reply(Reply::Text("Hello.".into()));
    f.drive(&greeting).await;
    assert!(is_left_out().await, "that conversation is over");
    from(first.id, 0).await;
    assert!(!is_left_out().await, "it was just saved in this thread");
    from(ended(&f, "met", 0).await, 0).await;
    assert!(is_left_out().await, "it is from another thread");
}

#[tokio::test]
async fn without_evolution_nothing_is_left_out_and_the_order_is_that_of_the_search() {
    let f = engine_with(|settings| {
        settings.evolution.leave_out = ALL;
        settings.evolution.enabled = false;
        settings.memory.shown = 1;
    })
    .await;
    let boat = put(&f, "The user has a boat.", false).await;
    let dog = put(&f, "The user has a dog that likes the boat.", false).await;
    uses(&f, "memory", boat, 10).await;
    uses(&f, "memory", dog, 10).await;
    let first = saved(&f, &asks(&f, "Where is my boat?").await).await;
    let best = first[0].1;
    for _ in 0..5 {
        effect(&f, best, "not_met", true, true).await;
    }
    assert_eq!(saved(&f, &asks(&f, "Where is my boat?").await).await, first);
}

#[tokio::test]
async fn memories_come_by_their_usefulness() {
    let f = engine_with(|settings| settings.memory.shown = 3).await;
    // By words alone the newest of equally good ones comes first.
    let [last, middle, best] =
        [put(&f, "Boat one.", false).await, put(&f, "Boat two.", false).await, put(&f, "Boat six.", false).await];
    put(&f, "Something else.", false).await;
    let order = async || -> Vec<i64> {
        saved(&f, &asks(&f, "boat").await).await.into_iter().map(|(_, item, _)| item).collect()
    };
    assert_eq!(order().await, [best, middle, last]);
    // 0.75 / 61, 1 / 62 and 1.3 / 63.
    effect(&f, best, "met", false, true).await;
    effect(&f, best, "met", false, true).await;
    for _ in 0..3 {
        effect(&f, last, "met", true, false).await;
    }
    assert_eq!(order().await, [last, middle, best]);
}

#[tokio::test]
async fn when_all_fit_they_keep_their_order() {
    let f = engine_with(|settings| settings.memory.shown = 2).await;
    let (boat, dog) = (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await);
    effect(&f, dog, "met", true, false).await;
    effect(&f, boat, "met", false, true).await;
    asks(&f, "dog").await;
    assert_eq!(about_user(&f).unwrap(), "- A boat.\n- A dog.");
}

#[tokio::test]
async fn usefulness_counts_by_the_present_verdict() {
    let f = engine_with(|_| {}).await;
    let (boat, dog, cat) =
        (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await, put(&f, "A cat.", false).await);
    for (verdict, relied, misled) in [
        ("met", true, false),
        ("met", false, false),
        ("not_met", true, false),
        ("not_met", true, true),
        ("not_met", false, false),
        ("met", false, true),
        ("blocked", true, false),
        ("unknown", true, true),
    ] {
        effect(&f, boat, verdict, relied, misled).await;
    }
    effect(&f, cat, "met", true, false).await;
    let store = &f.store.store;
    let useful = store.usefulness(&[boat, dog]).await.unwrap();
    assert_eq!(useful.get(&boat), Some(&Counts { good: 1.0, bad: 2.5 }));
    assert_eq!(useful.len(), 1);

    sqlx::query("UPDATE runs SET verdict = 'met' WHERE verdict = 'not_met'").execute(&f.store.pool).await.unwrap();
    let useful = store.usefulness(&[boat]).await.unwrap();
    assert_eq!(useful.get(&boat), Some(&Counts { good: 3.0, bad: 2.0 }));
}

#[tokio::test]
async fn only_the_last_hundred_uses_say_how_useful_a_memory_is() {
    let f = engine_with(|_| {}).await;
    let (boat, dog) = (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await);
    for _ in 0..3 {
        effect(&f, dog, "met", false, true).await;
        effect(&f, boat, "met", false, true).await;
    }
    for _ in 0..99 {
        effect(&f, boat, "met", true, false).await;
    }
    let useful = f.store.store.usefulness(&[boat, dog]).await.unwrap();
    assert_eq!(useful[&boat], Counts { good: 99.0, bad: 1.0 });
    assert_eq!(useful[&dog], Counts { good: 0.0, bad: 3.0 });
}

#[tokio::test]
async fn runs_in_which_a_source_could_be_left_out_are_compared_by_whether_it_was() {
    let f = engine_with(|_| {}).await;
    let (boat, dog) = (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await);
    let skill = put_skill(&f, "washing").await;
    let harvested = put(&f, "A cat.", false).await;
    let sql = "UPDATE memories SET source = 'harvest' WHERE id = ?";
    sqlx::query(sql).bind(harvested).execute(&f.store.pool).await.unwrap();

    // Two of them in one run count once, and one that was left out by itself does not change the side.
    let run = ended(&f, "met", 1).await;
    possible(&f, run, "memory", boat, false).await;
    possible(&f, run, "memory", dog, false).await;
    let run = ended(&f, "not_met", 1).await;
    possible(&f, run, "memory", boat, false).await;
    possible(&f, run, "memory", dog, false).await;
    sqlx::query("UPDATE shown SET withheld = 1 WHERE run_id = ? AND item = ?")
        .bind(run)
        .bind(dog)
        .execute(&f.store.pool)
        .await
        .unwrap();
    // With one that could not be left out beside it, it is still a run without the source.
    let run = ended(&f, "met", 6).await;
    possible(&f, run, "skill", skill, true).await;
    given(&f, run, "memory", boat, false).await;
    for (verdict, days) in [("met", 8), ("blocked", 1), ("unknown", 1)] {
        possible(&f, ended(&f, verdict, days).await, "memory", boat, false).await;
    }
    let run = ended(&f, "met", 1).await;
    possible(&f, run, "memory", boat, false).await;
    sqlx::query("UPDATE runs SET kind = 'nightly' WHERE id = ?").bind(run).execute(&f.store.pool).await.unwrap();
    // Nothing could be left out, or nobody knows whether it could.
    for withheld in [false, true] {
        given(&f, ended(&f, "met", 1).await, "memory", boat, withheld).await;
    }
    possible(&f, ended(&f, "met", 1).await, "memory", harvested, true).await;

    let of =
        async |source, days| f.store.store.withheld_effect(source, now() - Duration::days(days), None).await.unwrap();
    let counts = |good, bad| Counts { good, bad };
    assert_eq!(of(Source::Chat, 7).await, (counts(1.0, 1.0), counts(1.0, 0.0)));
    assert_eq!(of(Source::Chat, 9).await, (counts(2.0, 1.0), counts(1.0, 0.0)));
    assert_eq!(of(Source::Harvest, 7).await, (counts(0.0, 0.0), counts(1.0, 0.0)));
}

/// A run at a fixed time, so that chance falls the same way in each test run.
async fn run_at(f: &Fixture, thread: i64, at: OffsetDateTime) -> i64 {
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?, 'chat', 'done', ?, ?)";
    let run = sqlx::query(sql).bind(thread).bind(at).bind(at).execute(&f.store.pool).await.unwrap();
    run.last_insert_rowid()
}

/// From 0 up to 1, spread evenly over the numbers of the runs.
fn luck(run: i64) -> f64 {
    #[allow(clippy::cast_precision_loss)]
    (run as f64 * 0.618_033_988_75).fract()
}

/// The harm is one of having anything from the source, so with many items leaving out single ones changes nothing.
#[tokio::test]
async fn a_source_that_harms_is_told_apart_however_many_of_its_items_a_prompt_has() {
    const RUNS: usize = 600;
    let start = datetime!(2027-01-05 12:00 UTC);
    for items in [1, 5, 20, 50] {
        let f = engine_with(|_| {}).await;
        let thread = f.store.store.thread(f.store.user, Some("Measured"), kuang::store::Origin::Web).await.unwrap().id;
        let mut memories = Vec::new();
        for number in 0..items {
            let memory = put(&f, &format!("Number {number}."), false).await;
            uses(&f, "memory", memory, 10).await;
            memories.push(memory);
        }
        for _ in 0..RUNS {
            let run = run_at(&f, thread, start).await;
            f.store.store.look_up(run, &memories, &[], Evolution::default().leave_out).await.unwrap();
            let is_harmed = !f.store.store.given_to(run).await.unwrap().memories.is_empty();
            let verdict = if luck(run) < if is_harmed { 0.5 } else { 0.8 } { "met" } else { "not_met" };
            sqlx::query("UPDATE runs SET verdict = ? WHERE id = ?")
                .bind(verdict)
                .bind(run)
                .execute(&f.store.pool)
                .await
                .unwrap();
        }
        let (with, without) = f.store.store.withheld_effect(Source::Chat, start - Duration::HOUR, None).await.unwrap();
        let count = |of: Counts| of.good + of.bad;
        assert_eq!(count(with) + count(without), 600.0, "{items}: each run is on one side");
        assert!((15.0..=45.0).contains(&count(without)), "{items}: {without:?}");
        assert!(better(with, without) >= SOURCE_CERTAINTY, "{items}: {with:?}, {without:?}");
        assert!(better(without, with) < 0.1, "{items}: {with:?}, {without:?}");
    }
}

#[tokio::test]
async fn one_in_ten_is_left_out_and_one_source_in_twenty() {
    const RUNS: i64 = 2_000;
    let f = engine_with(|_| {}).await;
    let (boat, dog) = (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await);
    let (skill, new) = (put_skill(&f, "washing").await, put(&f, "A new cat.", false).await);
    for memory in [boat, dog] {
        uses(&f, "memory", memory, 10).await;
    }
    uses(&f, "skill", skill, 10).await;
    let thread = f.store.store.thread(f.store.user, Some("Measured"), kuang::store::Origin::Web).await.unwrap().id;
    let mut runs = Vec::new();
    for _ in 0..RUNS {
        let run = run_at(&f, thread, datetime!(2027-01-05 12:00 UTC)).await;
        // The new one comes in the last few only, so that it is never in ten.
        let memories = if runs.len() as i64 >= RUNS - 9 { vec![boat, dog, new] } else { vec![boat, dog] };
        f.store.store.look_up(run, &memories, &[skill], Evolution::default().leave_out).await.unwrap();
        runs.push(run);
    }
    let share = async |what: &str, kind: &str, item: i64| -> f64 {
        let sql = format!("SELECT SUM({what}) FROM shown WHERE run_id >= ? AND kind = ? AND item = ?");
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(runs[0])
            .bind(kind)
            .bind(item)
            .fetch_one(&f.store.pool)
            .await
            .unwrap();
        count as f64 / RUNS as f64
    };
    for (kind, item) in [("memory", boat), ("memory", dog), ("skill", skill)] {
        assert_eq!(share("could_be_withheld", kind, item).await, 1.0);
        let of_source = share("source_withheld", kind, item).await;
        assert!((of_source - 0.05).abs() <= 0.015, "{kind}: {of_source}");
        // By itself, with its source, or both.
        let of_all = share("withheld", kind, item).await;
        assert!((of_all - 0.145).abs() <= 0.02, "{kind}: {of_all}");
        assert_eq!(share("source_withheld AND NOT withheld", kind, item).await, 0.0);
    }
    for what in ["could_be_withheld", "source_withheld", "withheld"] {
        assert_eq!(share(what, "memory", new).await, 0.0, "{what}");
    }
    // The draw is for the source, so it hits all of its items at once.
    let sql = "SELECT COUNT(*) FROM (SELECT run_id FROM shown WHERE could_be_withheld GROUP BY run_id
               HAVING COUNT(DISTINCT source_withheld) > 1)";
    let mixed: i64 = sqlx::query_scalar(sql).fetch_one(&f.store.pool).await.unwrap();
    assert_eq!(mixed, 0);
}

#[tokio::test]
async fn each_source_is_left_out_by_itself() {
    let f = engine_with(|_| {}).await;
    let (boat, dog) = (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await);
    sqlx::query("UPDATE memories SET source = 'harvest' WHERE id = ?").bind(dog).execute(&f.store.pool).await.unwrap();
    for memory in [boat, dog] {
        uses(&f, "memory", memory, 10).await;
    }
    let thread = f.store.store.thread(f.store.user, Some("Measured"), kuang::store::Origin::Web).await.unwrap().id;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..100 {
        let run = run_at(&f, thread, datetime!(2027-01-05 12:00 UTC)).await;
        f.store.store.look_up(run, &[boat, dog], &[], LeaveOut { each: 0.0, source: 0.5 }).await.unwrap();
        let sql = "SELECT withheld FROM shown WHERE run_id = ? ORDER BY place";
        let withheld: Vec<bool> = sqlx::query_scalar(sql).bind(run).fetch_all(&f.store.pool).await.unwrap();
        seen.insert(withheld);
    }
    assert_eq!(seen.len(), 4, "{seen:?}");
}

/// Otherwise the hint would be a second difference between the runs that are compared.
#[tokio::test]
async fn while_things_are_left_out_each_prompt_says_that_there_can_be_more() {
    let f = engine_with(|settings| settings.evolution.leave_out = Evolution::default().leave_out).await;
    asks(&f, "Hello.").await;
    let system =
        |f: &Fixture| f.server.requests().last().unwrap()["messages"][0]["content"].as_str().unwrap().to_owned();
    assert!(!system(&f).contains("There can be more"), "there is nothing at all");

    // Nothing of this can be left out yet.
    put(&f, "The user has a boat.", false).await;
    put_skill(&f, "washing").await;
    let run = asks(&f, "Hello.").await;
    assert!(saved(&f, &run).await.iter().all(|(.., withheld)| !withheld));
    assert_eq!(about_user(&f).unwrap(), format!("- The user has a boat.\n\n{MORE}"));
    assert!(system(&f).contains(&format!("\n- washing: Does the washing.\n\n{MORE_SKILLS}\n\n")), "{}", system(&f));

    let f = engine_with(|_| {}).await;
    put(&f, "The user has a boat.", false).await;
    put_skill(&f, "washing").await;
    asks(&f, "Hello.").await;
    assert!(!system(&f).contains("There can be more"), "nothing is left out by chance");
}

/// Who looks for something has a harder task than who does not, so leaving out those that find it would move the comparison.
#[tokio::test]
async fn a_run_counts_by_its_draw_also_when_it_finds_what_was_left_out() {
    let f = engine_with(|_| {}).await;
    put(&f, "The user has a boat called Moss.", false).await;
    put_skill(&f, "washing").await;
    for (tool, asked) in [
        ("recall", json!({"query": "tea"})),
        ("recall", json!({"query": "boat"})),
        ("skill", json!({"action": "read", "skill_name": "washing"})),
        ("skill", json!({"action": "search", "query": "washing"})),
    ] {
        let run = f.send("What do I need?").await;
        f.server.reply(calls(&[(tool, asked.clone())]));
        f.advance(&run).await;
        sqlx::query("UPDATE shown SET withheld = 1, could_be_withheld = 1, source_withheld = 1 WHERE run_id = ?")
            .bind(run.id)
            .execute(&f.store.pool)
            .await
            .unwrap();
        f.advance(&run).await;
        f.server.reply(Reply::Text("A bucket.".into()));
        assert_eq!(f.drive(&run).await.status, RunStatus::Done);
        let judged = f.store.store.judge_run(run.id, VerdictSource::Owner, Some(Verdict::Met), None, None, now());
        judged.await.unwrap();

        let (with, without) =
            f.store.store.withheld_effect(Source::Chat, now() - Duration::days(1), None).await.unwrap();
        assert_eq!((with, without), (Counts::default(), Counts { good: 1.0, bad: 0.0 }), "{asked}");
        sqlx::query("DELETE FROM shown WHERE run_id = ?").bind(run.id).execute(&f.store.pool).await.unwrap();
    }
}

/// However many runs there are: each query begins at an item, at a thread or at the first of the days.
#[tokio::test]
async fn no_query_reads_all_runs() {
    let queries = [
        ("the uses before", "FROM shown INDEXED BY shown_item", "shown_item (kind=? AND item=? AND withheld=?)"),
        ("a greeting", "FROM runs INDEXED BY runs_ended\n", "runs_ended (thread_id=? AND id>? AND id<?)"),
        (
            "the usefulness",
            "CROSS JOIN effects e ON e.kind",
            "SEARCH e USING PRIMARY KEY (kind=? AND item=? AND run_id>?)",
        ),
        ("the uses on the page of the loops", "CROSS JOIN effects e ON e.run_id", "runs_judged (<expr>>?)"),
        (
            "the runs with skills there",
            "AND EXISTS (SELECT 1 FROM skill_reads WHERE run_id = r.id)",
            "runs_judged (<expr>>?)",
        ),
        ("the runs of tasks there", "INDEXED BY runs_by_end CROSS JOIN workers w", "runs_by_end (<expr>>?)"),
        ("the judges there", "INDEXED BY runs_judged CROSS JOIN observations o", "runs_judged (<expr>>?)"),
        (
            "the runs of a step that is taken back",
            "AND julianday(r.ended_at) <= julianday(?2) AND r.kind <> 'nightly'",
            "runs_judged (<expr>>? AND <expr><?)",
        ),
        ("the runs of the days", "WITH of_source(run", "runs_judged (<expr>>?)"),
    ];
    let fine = [
        "SCAN (subquery-",
        "SCAN of_source",
        "SCAN w VIRTUAL TABLE",
        "SCAN json_each VIRTUAL TABLE",
        "USE TEMP B-TREE FOR",
    ];
    support::assert_plans(&queries, &fine).await;
}
