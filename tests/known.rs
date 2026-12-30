//! What is left out of a prompt by chance, in which order memories come, and what is counted of both.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::evolution::odds::Counts;
use kuang::store::changes::Source;
use kuang::store::memories::{Added, NewMemory};
use kuang::store::skills::{AddedVersion, NewVersion};
use kuang::store::{NewMessage, Run, RunStatus, Verdict, VerdictSource};
use serde_json::{Value, json};
use support::engine::{Fixture, calls, engine_with};
use support::model_server::Reply;
use time::{Duration, OffsetDateTime};

const MORE: &str = "You know more about the user than is listed here. NEVER say that you do not know something about the \
                    user only because it is not listed. Look for it with recall first.";

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Leaves out all that may be left out.
async fn leaving_out() -> Fixture {
    engine_with(|settings| settings.evolution.leave_out = 1.0).await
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
    for (before, after) in [(1.0, 0.0), (0.0, 1.0)] {
        let mut f = engine_with(|settings| settings.evolution.leave_out = before).await;
        let boat = put(&f, "The user has a boat.", false).await;
        put(&f, "The user has a dog.", false).await;
        uses(&f, "memory", boat, 10).await;
        let run = f.send("What do I have?").await;
        called(&f, &run, "search_web", json!({"wrong": 1})).await;
        let (prompt, first) = (about_user(&f), saved(&f, &run).await);
        assert_eq!(first[0].2, before == 1.0);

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
        settings.evolution.leave_out = 1.0;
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
async fn runs_with_something_of_a_source_are_compared_with_those_without() {
    let f = engine_with(|_| {}).await;
    let (boat, dog) = (put(&f, "A boat.", false).await, put(&f, "A dog.", false).await);
    let skill = put_skill(&f, "washing").await;
    let harvested = put(&f, "A cat.", false).await;
    sqlx::query("UPDATE memories SET source = 'harvest' WHERE id = ?")
        .bind(harvested)
        .execute(&f.store.pool)
        .await
        .unwrap();

    // Two of them in one run count once, and one on each side counts on both.
    let run = ended(&f, "met", 1).await;
    given(&f, run, "memory", boat, false).await;
    given(&f, run, "memory", dog, false).await;
    let run = ended(&f, "not_met", 1).await;
    given(&f, run, "memory", boat, false).await;
    given(&f, run, "memory", dog, true).await;
    let run = ended(&f, "met", 6).await;
    given(&f, run, "skill", skill, true).await;
    for (verdict, days) in [("met", 8), ("blocked", 1), ("unknown", 1)] {
        given(&f, ended(&f, verdict, days).await, "memory", boat, false).await;
    }
    let run = ended(&f, "met", 1).await;
    given(&f, run, "memory", boat, false).await;
    sqlx::query("UPDATE runs SET kind = 'nightly' WHERE id = ?").bind(run).execute(&f.store.pool).await.unwrap();
    given(&f, ended(&f, "met", 1).await, "memory", harvested, true).await;

    let of = async |source, days| f.store.store.withheld_effect(source, now() - Duration::days(days)).await.unwrap();
    let counts = |good, bad| Counts { good, bad };
    assert_eq!(of(Source::Chat, 7).await, (counts(1.0, 1.0), counts(1.0, 1.0)));
    assert_eq!(of(Source::Chat, 9).await, (counts(2.0, 1.0), counts(1.0, 1.0)));
    assert_eq!(of(Source::Harvest, 7).await, (counts(0.0, 0.0), counts(1.0, 0.0)));
}

/// Otherwise what was left out would seem to be of no use, although the run had it.
#[tokio::test]
async fn a_run_that_finds_what_was_left_out_counts_on_neither_side() {
    let f = engine_with(|_| {}).await;
    put(&f, "The user has a boat called Moss.", false).await;
    put_skill(&f, "washing").await;
    for (tool, asked) in [
        ("recall", json!({"query": "tea"})),
        ("recall", json!({"query": "boat"})),
        ("skill", json!({"action": "read", "skill_name": "washing"})),
        ("skill", json!({"action": "search", "query": "washing"})),
    ] {
        let finds = asked["query"] != "tea";
        let run = f.send("What do I need?").await;
        f.server.reply(calls(&[(tool, asked.clone())]));
        f.advance(&run).await;
        sqlx::query("UPDATE shown SET withheld = 1 WHERE run_id = ?")
            .bind(run.id)
            .execute(&f.store.pool)
            .await
            .unwrap();
        f.advance(&run).await;
        f.server.reply(Reply::Text("A bucket.".into()));
        assert_eq!(f.drive(&run).await.status, RunStatus::Done);
        let judged = f.store.store.judge_run(run.id, VerdictSource::Owner, Some(Verdict::Met), None, None, now());
        judged.await.unwrap();

        let (with, without) = f.store.store.withheld_effect(Source::Chat, now() - Duration::days(1)).await.unwrap();
        let expected = Counts { good: if finds { 0.0 } else { 1.0 }, bad: 0.0 };
        assert_eq!((with, without), (Counts::default(), expected), "{asked}");
        sqlx::query("DELETE FROM shown WHERE run_id = ?").bind(run.id).execute(&f.store.pool).await.unwrap();
    }
}

/// However many runs there are: each query begins at an item, at a thread or at the first of the days.
#[tokio::test]
async fn no_query_reads_all_runs() {
    let queries = [
        ("the uses before", "FROM shown INDEXED BY shown_item", "shown_item (kind=? AND item=? AND withheld=?)"),
        ("a greeting", "FROM runs INDEXED BY runs_ended\n", "runs_ended (thread_id=? AND id>? AND id<?)"),
        ("the usefulness", "CROSS JOIN effects e ON", "SEARCH e USING PRIMARY KEY (kind=? AND item=?)"),
        ("the runs of the days", "FROM runs r INDEXED BY runs_judged", "runs_judged (<expr>>?)"),
    ];
    let fine = ["SCAN (subquery-", "SCAN of_source", "SCAN w VIRTUAL TABLE", "USE TEMP B-TREE FOR"];
    support::assert_plans(&queries, &fine).await;
}
