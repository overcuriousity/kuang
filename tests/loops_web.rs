//! The page of the loops, taking back from it, and what the page of a run says of its memories and verdicts.

#![allow(clippy::unwrap_used)]

mod support;

use axum::http::StatusCode;
use kuang::store::memories::{Added, Asked, MemoryState, NewMemory, Source};
use kuang::store::{Question, Verdict, VerdictSource};
use serde_json::{Value, json};
use support::pages::{Garden, between, garden, garden_with, has, item, now};

async fn saved(g: &Garden, run: i64, content: &str, outside: bool) -> i64 {
    let asked = Some(Asked { run, message: 1, call: content.into() });
    let new = NewMemory { content: content.into(), source: Source::Chat, stated: false, outside, quote: None, asked };
    let (Added::New(memory) | Added::Known(memory)) = g.store.add_memory(new, now()).await.unwrap();
    memory.id
}

async fn shown(g: &Garden, run: i64, memory: i64, place: i64, withheld: bool) {
    let sql = "INSERT INTO shown (run_id, kind, item, place, withheld) VALUES (?, 'memory', ?, ?, ?)";
    sqlx::query(sql).bind(run).bind(memory).bind(place).bind(withheld).execute(&g.a.st.pool).await.unwrap();
}

async fn effect(g: &Garden, run: i64, memory: i64, relied: bool, misled: bool) {
    let sql = "INSERT INTO effects (run_id, kind, item, relied, misled, judge) VALUES (?, 'memory', ?, ?, ?, 'm w')";
    sqlx::query(sql).bind(run).bind(memory).bind(relied).bind(misled).execute(&g.a.st.pool).await.unwrap();
    sqlx::query("UPDATE followed SET measures = 0").execute(&g.a.st.pool).await.unwrap();
}

async fn acted(g: &Garden, of: &str, item: i64, act: &str, measured: Value) {
    let sql = "INSERT INTO acts (loop, item, act, measured, created_at) VALUES (?, ?, ?, ?, ?)";
    let query = sqlx::query(sql).bind(of).bind(item).bind(act).bind(measured.to_string()).bind(now());
    query.execute(&g.a.st.pool).await.unwrap();
}

#[tokio::test]
async fn without_anything_measured_each_loop_says_what_has_to_happen_first() {
    let g = garden().await;
    let page = g.page("/loops").await;
    for (name, first) in [
        ("memories", "It begins once an answer has relied on a memory"),
        ("sources", "It needs a decision model"),
        ("skills", "It begins once a run has read a skill"),
        ("tasks", "It begins once a worker of a task is done"),
        ("judges", "rate an answer with /good or /bad"),
        (
            "dreams",
            "It begins once two good answers at least 12 hours apart have relied on a dream, or none has for 28 days",
        ),
    ] {
        has(item(&page, &format!("loop-{name}")), &["Nothing measured ", first, "changed nothing yet"]);
    }
    has(&page, &["Kuang asks its judges about examples first", "None yet. One is made of work", "There was none yet."]);
    assert!(!item(&page, "loop-memories").contains('%'));
    // The chat leads there.
    has(&g.page(&format!("/threads/{}", g.thread)).await, &["href=\"/loops\""]);
}

#[tokio::test]
async fn each_loop_says_its_value_its_observations_and_why_it_acted_last() {
    let g = garden().await;
    let (mut runs, mut memory) = (Vec::new(), 0);
    for number in 0..4 {
        let run = g.answered("When?", "At nine.").await.0;
        if number == 0 {
            memory = saved(&g, run, "The gate opens at nine.", false).await;
        }
        let verdict = if number == 0 { Verdict::NotMet } else { Verdict::Met };
        g.store.judge_run(run, VerdictSource::Owner, Some(verdict), None, None, now()).await.unwrap();
        runs.push(run);
    }
    effect(&g, runs[0], memory, true, false).await;
    effect(&g, runs[1], memory, true, false).await;
    let page = g.page("/loops").await;
    has(item(&page, "loop-memories"), &["Too few to say how good it is: 2 of at least 4."]);
    assert!(!item(&page, "loop-memories").contains('%'));
    effect(&g, runs[2], memory, true, false).await;
    effect(&g, runs[3], memory, true, false).await;
    let measured = json!({"uses": 6, "good": 1.0, "bad": 4.5, "line": 0.5, "certainty": 0.968, "last_run": runs[3]});
    acted(&g, "memories", memory, "retire", measured).await;
    acted(&g, "tasks", 3, "pause", json!({"uses": 3, "good": 0, "bad": 3, "line": 3, "certainty": null})).await;
    let page = g.page("/loops").await;
    let of_memories = [
        "<strong>75%</strong> 3 of 4 uses helped.",
        &format!("Memory {memory} was retired."),
        "Of 6 uses 1 counted for it and 4.5 against it, because some count half. It is 96% certain that it harms more often than it helps.",
    ];
    has(item(&page, "loop-memories"), &of_memories);
    has(item(&page, "loop-tasks"), &["Task 3 was paused. It missed its aim 3 times in a row."]);
}

#[tokio::test]
async fn the_loop_of_dreams_says_how_many_were_of_use_and_what_it_did_last() {
    let g = garden().await;
    let pool = &g.a.st.pool;
    g.store.add_first_recipes(now()).await.unwrap();
    for item in 1..=20 {
        let sql =
            "INSERT INTO dreams (id, recipe_id, night, status, created_at) VALUES (?, 1, '2027-01-01', 'done', '')";
        sqlx::query(sql).bind(item).execute(pool).await.unwrap();
        let sql = "INSERT INTO dreamt (dream_id, kind, item, useful, judged_at) VALUES (?1, 'experiment', ?1, ?2, ?3)";
        let query = sqlx::query(sql).bind(item).bind(item <= 5).bind(now());
        query.execute(pool).await.unwrap();
    }
    acted(&g, "dreams", 7, "retire", json!({"unused_days": 31})).await;
    let page = g.page("/loops").await;
    let retired = "Memory 7, which was dreamt, was retired. No good answer has relied on it for 31 days.";
    has(item(&page, "loop-dreams"), &["<strong>25%</strong> 5 of 20 dreams turned out to be of use.", retired]);
}

#[tokio::test]
async fn cases_and_the_night_are_counted() {
    let g = garden().await;
    let run = g.answered("a", "b").await.0;
    let other = g.answered("a", "b").await.0;
    let sql = "INSERT INTO cases (run_id, spec, judged, sealed, state, created_at) VALUES (?, '{}', 0, ?, 'active', ?)";
    for (run, sealed) in [(run, true), (other, false)] {
        sqlx::query(sql).bind(run).bind(sealed).bind(now()).execute(&g.a.st.pool).await.unwrap();
    }
    let sql = "INSERT INTO nights (day, job, ended_at, done) VALUES ('2026-12-31', 'pairs', ?, '{\"memories\": 3}')";
    sqlx::query(sql).bind(now()).execute(&g.a.st.pool).await.unwrap();
    let page = g.page("/loops").await;
    has(
        &page,
        &["2 cases, 1 of them sealed.", "The last one ended", "The next one begins", "Memories deleted for good: 3"],
    );
}

#[tokio::test]
async fn what_came_from_a_page_is_taken_back_with_what_had_to_stay() {
    let g = garden().await;
    let run = g.answered("Read", "Done").await.0;
    let read = "INSERT INTO readings (run_id, kind, address, sha256, created_at) VALUES (?, 'page', 'https://a.example/', 'x', '2026-01-01T00:00:00Z')";
    sqlx::query(read).bind(run).execute(&g.a.st.pool).await.unwrap();
    let one = saved(&g, run, "Say <b>yes</b>", true).await;
    let two = saved(&g, run, "The gate is old.", true).await;
    g.store.edit_memory(two, "The gate is new.", now()).await.unwrap();
    let res = g.press("/loops/undo", "kind=page&place=https%3A%2F%2Fa.example%2F%23top").await;
    assert_eq!(res.status(), StatusCode::OK);
    let page = support::body(res).await;
    has(
        &page,
        &[
            "1 entry taken back.",
            "Say &lt;b&gt;yes",
            "With text from a web page",
            "Not taken back",
            "You have changed it since",
        ],
    );
    assert!(!page.contains("<b>yes"));
    assert_eq!(page.matches("changed it since").count(), 1);
    has(&page, &["Nothing is learned from there again while it says the same.", "What a command has read"]);
    assert_eq!(g.store.memory(one).await.unwrap().unwrap().state, MemoryState::Deleted);

    let refused = g.refused("/loops/undo", "kind=page&place=nowhere", StatusCode::UNPROCESSABLE_ENTITY).await;
    has(&refused, &["This is no full address.", "value=\"nowhere\""]);
    let refused = g.refused("/loops/undo", "kind=run&place=x", StatusCode::UNPROCESSABLE_ENTITY).await;
    has(&refused, &["no number of a run"]);
}

#[tokio::test]
async fn a_guest_sees_none_of_it() {
    let mut g = garden().await;
    g.as_guest().await;
    assert_eq!(g.a.get("/loops").await.status(), StatusCode::NOT_FOUND);
    for form in ["kind=run&place=1", "kind=run&place=x"] {
        assert_eq!(g.press("/loops/undo", form).await.status(), StatusCode::NOT_FOUND);
    }
    assert!(!g.page("/").await.contains("href=\"/loops\""));
}

#[tokio::test]
async fn a_run_says_whose_each_verdict_is_and_what_it_did_with_its_memories() {
    let g = garden().await;
    let run = g.answered("When?", "At nine.").await.0;
    let used = saved(&g, run, "It opens at nine.", false).await;
    let wrong = saved(&g, run, "It opens at ten.", true).await;
    let left_out = saved(&g, run, "It has a <bell>.", false).await;
    shown(&g, run, used, 0, false).await;
    shown(&g, run, wrong, 1, false).await;
    shown(&g, run, left_out, 2, true).await;
    effect(&g, run, used, true, false).await;
    effect(&g, run, wrong, false, true).await;
    for (source, verdict, judge) in
        [(VerdictSource::Model, Verdict::Met, Some("m w")), (VerdictSource::Owner, Verdict::NotMet, None)]
    {
        g.store.judge_run(run, source, Some(verdict), judge, None, now()).await.unwrap();
    }
    let page = g.page(&format!("/runs/{run}")).await;
    let verdicts = between(&page, "id=\"verdicts\"", "</section>");
    has(verdicts, &["Did not go well, by your own rating", "Went well, by a judge"]);
    let given = between(&page, "id=\"given\"", "</details>");
    has(given, &["2 memories", "It opens at nine.</span><span class=\"oc-secondary\">Used", "Misled the answer"]);
    has(given, &["With text from a web page"]);
    let withheld = between(&page, "id=\"withheld\"", "</details>");
    has(withheld, &["Left out by chance: 1 memory", "It has a &lt;bell&gt;."]);
    has(&page, &["Take back what came from this run"]);
}

#[tokio::test]
async fn loops_that_are_off_say_so() {
    let g = garden_with(|settings| settings.evolution.enabled = false).await;
    has(&g.page("/loops").await, &["The loops are off."]);
}

#[tokio::test]
async fn the_judges_of_each_question_are_listed_as_they_are_asked_now() {
    let g = garden().await;
    let wording = kuang::checks::Wordings::load(&g.a.data).unwrap().hash(Question::Answered).to_owned();
    let sql = "INSERT INTO judge_rates (judge, question, wording, good_accepted, good, bad_caught, bad, updated_at)
               VALUES (?, 'answered', ?, 41.5, 45, 17, 20, ?)";
    for (judge, wording) in [("m", wording.as_str()), ("other", wording.as_str()), ("old", "another wording")] {
        sqlx::query(sql).bind(judge).bind(wording).bind(now()).execute(&g.a.st.pool).await.unwrap();
    }
    let page = g.page("/loops").await;
    let table = between(&page, "aria-label=\"Judges by question\"", "</table>");
    has(
        table,
        &["Does what was asked</th><td>m</td><td>Yes</td>", "<td>other</td><td>No</td>", "41.5 of 45", "17 of 20"],
    );
    assert!(!table.contains("<td>old<"));
}

#[tokio::test]
async fn a_task_that_was_blocked_has_missed_its_aim() {
    let g = garden().await;
    let sql = "INSERT INTO tasks (thread_id, content, mode, created_at) VALUES (?, 'x', 'autonomous_silent', ?)";
    let task = sqlx::query(sql).bind(g.thread).bind(now()).execute(&g.a.st.pool).await.unwrap().last_insert_rowid();
    for verdict in [Verdict::Met, Verdict::Blocked, Verdict::NotMet, Verdict::Blocked] {
        let run = g.answered("a", "b").await.0;
        let sql = "INSERT INTO workflows (thread_id, task_id, status, created_at) VALUES (?, ?, 'ended', ?)";
        let flow = sqlx::query(sql).bind(g.thread).bind(task).bind(now()).execute(&g.a.st.pool).await.unwrap();
        let sql = "INSERT INTO workers (run_id, workflow_id, depth, profile, objective, seconds)
                   VALUES (?, ?, 1, 'full_worker', 'x', 60)";
        sqlx::query(sql).bind(run).bind(flow.last_insert_rowid()).execute(&g.a.st.pool).await.unwrap();
        g.store.judge_run(run, VerdictSource::Owner, Some(verdict), None, None, now()).await.unwrap();
    }
    has(item(&g.page("/loops").await, "loop-tasks"), &["<strong>25%</strong> 1 of 4 runs reached the aim."]);
}

#[tokio::test]
async fn a_night_that_goes_on_is_not_said_to_have_deleted_nothing() {
    let g = garden().await;
    let sql = "INSERT INTO nights (day, job, done) VALUES ('2026-12-31', 'pairs', '{}')";
    sqlx::query(sql).execute(&g.a.st.pool).await.unwrap();
    let page = g.page("/loops").await;
    has(&page, &["The last one has begun and is not done yet."]);
    assert!(!page.contains("Nothing was old enough") && !page.contains("not counted yet"));
}

#[tokio::test]
async fn a_source_shows_what_counts_since_the_last_look() {
    let g = garden().await;
    let pool = &g.a.st.pool;
    let mut runs = Vec::new();
    for _ in 0..3 {
        let run = g.answered("When?", "At nine.").await.0;
        g.store.judge_run(run, VerdictSource::Owner, Some(Verdict::Met), None, None, now()).await.unwrap();
        runs.push(run);
    }
    let old = saved(&g, runs[0], "From before the step.", false).await;
    let new = saved(&g, runs[0], "From after it.", false).await;
    sqlx::query("UPDATE memories SET created_at = ? WHERE id = ?")
        .bind(now() - time::Duration::days(9))
        .bind(old)
        .execute(pool)
        .await
        .unwrap();
    for (run, memory) in [(runs[0], old), (runs[1], old), (runs[2], new)] {
        shown(&g, run, memory, 0, false).await;
    }
    sqlx::query("UPDATE shown SET could_be_withheld = 1").execute(pool).await.unwrap();
    let since = now() - time::Duration::days(5);
    sqlx::query("INSERT INTO stricter (source, steps, since, looked_at) VALUES ('chat', 1, ?1, ?1)")
        .bind(since)
        .execute(pool)
        .await
        .unwrap();
    has(
        item(&g.page("/loops").await, "loop-sources"),
        &[
            "1 answers with something from there and 0 without. Counted since ",
            &format!("looked at from {} on.", (since + time::Duration::days(56)).date()),
            "1 step stricter than at first",
        ],
    );
}

/// Nobody else reads what the draw for each memory and skill is made for.
#[tokio::test]
async fn how_runs_went_without_what_was_learned_is_shown_once_there_are_enough() {
    let g = garden().await;
    let pool = &g.a.st.pool;
    let run = g.answered("When?", "At nine.").await.0;
    let (boat, dog) = (saved(&g, run, "A boat.", false).await, saved(&g, run, "A dog.", false).await);
    let cat = saved(&g, run, "A cat.", false).await;
    let compared = async |count: usize, left_out: bool, met: usize, judge: Option<&str>| {
        for at in 0..count {
            let sql =
                "INSERT INTO runs (thread_id, kind, status, created_at, ended_at) VALUES (?, 'chat', 'done', ?2, ?2)";
            let run = sqlx::query(sql).bind(g.thread).bind(now()).execute(pool).await.unwrap().last_insert_rowid();
            let by = if judge.is_some() { VerdictSource::Model } else { VerdictSource::Owner };
            let verdict = if at < met { Verdict::Met } else { Verdict::NotMet };
            g.store.judge_run(run, by, Some(verdict), judge, None, now()).await.unwrap();
            shown(&g, run, boat, 0, left_out).await;
            // This one could not be left out, so it says nothing.
            shown(&g, run, dog, 1, false).await;
            // It is in the same runs, which are no more by that.
            shown(&g, run, cat, 2, left_out).await;
        }
        sqlx::query("UPDATE shown SET could_be_withheld = 1 WHERE item <> ?").bind(dog).execute(pool).await.unwrap();
    };
    let page = async || {
        let page = g.page("/loops").await;
        between(&page, "id=\"left-out\"", "</section>").to_owned()
    };
    support::is_poor(pool, "bad").await;
    compared(40, false, 30, None).await;
    compared(29, true, 15, None).await;
    // What a poor judge has said, and what was left out with its whole source, are not in it.
    compared(5, true, 5, Some("bad w")).await;
    let sql = "UPDATE shown SET source_withheld = 1 WHERE run_id = (SELECT MAX(run_id) FROM shown)";
    compared(1, true, 1, None).await;
    sqlx::query(sql).execute(pool).await.unwrap();
    has(
        &page().await,
        &["too few to say, 40 runs with a memory and 29 runs without one that was left out, of at least 30 each."],
    );
    compared(1, true, 0, None).await;
    let shown = page().await;
    let told = "60 of 80 times that a memory was in the prompt it went well, and 30 of 60 times that it was left out: \
                25 points better with it. These are 40 and 30 runs, each counted once for each memory.";
    has(&shown, &[told, "Skills: none could be left out in the last 28 days."]);
}

#[tokio::test]
async fn what_the_page_counts_is_not_read_from_all_runs() {
    let queries = [("without what was learned", "AS \"well_without!", "USING INDEX runs_judged (<expr>>?)")];
    support::assert_plans(&queries, &["SCAN CONSTANT ROW", "USE TEMP B-TREE FOR count(DISTINCT)"]).await;
}

// Dreaming

use kuang::config::Settings;
use kuang::dream::{Event, Form, Written};
use kuang::store::{DreamOf, Usage};

const NIGHT: &str = "2027-01-01";

/// In the other tests Kuang does not dream.
async fn dreamer(change: impl FnOnce(&mut Settings)) -> Garden {
    garden_with(|settings| {
        settings.evolution.dreams = true;
        (settings.checks.answers, settings.checks.afterwards) = (true, true);
        change(settings);
    })
    .await
}

fn on_fridays() -> Form {
    Form {
        what: Event::Topic,
        words: vec!["invoices".into()],
        weekdays: vec!["fri".into()],
        from: jiff::civil::time(14, 0, 0, 0),
        to: jiff::civil::time(17, 0, 0, 0),
        text: "The user writes about <invoices> on Friday afternoons.".into(),
    }
}

/// Has one recipe write something in this night.
async fn dreamt(g: &Garden, recipe: i64, material: &[i64], written: &[Written]) {
    let of = DreamOf { night: NIGHT, recipe, material, outside: false };
    let usage = Usage { input: 800, output: 40 };
    g.store.save_dream(of, "local", usage, written, now()).await.unwrap();
}

async fn a_night(g: &Garden, requests: u32, why: Option<&str>) {
    let sql = "INSERT INTO dream_nights (night, drawn, requests, why) VALUES (?, '[]', ?, ?)";
    sqlx::query(sql).bind(NIGHT).bind(requests).bind(why).execute(&g.a.st.pool).await.unwrap();
    let sql = "INSERT INTO nights (day, job, ended_at, done) VALUES (?, 'dreams', ?, '{\"dreams\": 1}')";
    sqlx::query(sql).bind(NIGHT).bind(now()).execute(&g.a.st.pool).await.unwrap();
}

fn of_dreams(page: &str) -> &str {
    between(page, "id=\"dreaming\"", "</section>\n  <section class=\"oc-stack\" id=\"undo\"")
}

#[tokio::test]
async fn without_a_dream_the_page_says_what_has_to_happen_first() {
    let g = dreamer(|_| {}).await;
    g.store.add_first_recipes(now()).await.unwrap();
    let page = g.page("/loops").await;
    has(
        of_dreams(&page),
        &[
            "Kuang has not dreamt yet. That takes at least 10 memories, or messages on 7 different days.",
            "No predictions yet",
            "9 recipes",
            "No changes yet.",
        ],
    );
    let g = dreamer(|settings| settings.evolution.dreams = false).await;
    has(of_dreams(&g.page("/loops").await), &["Dreaming is off. Turn it on in the configuration, with dreams = true"]);
    let g = dreamer(|settings| settings.evolution.dream_requests = 0).await;
    has(of_dreams(&g.page("/loops").await), &["Kuang does not dream, because app.evolution.dream_requests is 0."]);
}

#[tokio::test]
async fn a_night_without_dreams_says_why() {
    let g = dreamer(|_| {}).await;
    g.store.add_first_recipes(now()).await.unwrap();
    a_night(&g, 0, Some("No rules: That takes at least 10 memories, and there are 2.")).await;
    let page = g.page("/loops").await;
    has(
        of_dreams(&page),
        &["Night of 2027-01-01: no dreams.", "No rules: That takes at least 10 memories, and there are 2."],
    );
    // A later night came to an end without any.
    let sql = "INSERT INTO nights (day, job, ended_at, done) VALUES ('2027-01-02', 'dreams', ?, '{}')";
    sqlx::query(sql).bind(now()).execute(&g.a.st.pool).await.unwrap();
    let page = g.page("/loops").await;
    has(of_dreams(&page), &["Night of 2027-01-02: no dreams. Kuang did not come to dreaming."]);
    assert!(!of_dreams(&page).contains("there are 2"));
}

#[tokio::test]
async fn last_nights_dreams_say_what_became_of_them() {
    let g = dreamer(|_| {}).await;
    g.store.add_first_recipes(now()).await.unwrap();
    let run = g.answered("a", "b").await.0;
    let one = saved(&g, run, "The user rows at five.", false).await;
    let other = saved(&g, run, "The user wants <short> answers.", true).await;
    a_night(&g, 5, None).await;
    let memory = |text: &str| Written::Memory { text: text.into(), from: vec![one, other], outside: false };
    dreamt(&g, 1, &[one, other], &[memory("The user has <little> time early."), memory("The user plans ahead.")]).await;
    dreamt(&g, 7, &[], &[Written::Forecast(on_fridays())]).await;
    dreamt(&g, 4, &[one, other], &[]).await;
    let pool = &g.a.st.pool;
    for sql in [
        "INSERT INTO dreams (recipe_id, night, status, is_refused, created_at) VALUES (4, '2027-01-01', 'nothing', 1, '2027-01-01T02:00:00Z')",
        "INSERT INTO dreams (recipe_id, night, status, created_at) VALUES (5, '2027-01-01', 'failed', '2027-01-01T02:00:00Z')",
        // That of another night.
        "INSERT INTO dreams (recipe_id, night, status, created_at) VALUES (5, '2026-12-01', 'failed', '2026-12-01T02:00:00Z')",
        "UPDATE dreamt SET useful = 1, judged_at = '2027-01-01T09:00:00Z' WHERE kind = 'memory' AND item = 4",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    g.store.delete_memory(3).await.unwrap();
    let page = g.page("/loops").await;
    let page = of_dreams(&page);
    has(
        page,
        &[
            "Night of 2027-01-01: 5 requests brought 2 memories and 1 prediction.",
            "Nothing was found in 1, and in 2 there was nothing of use.",
        ],
    );
    let gone = item(page, "dreamt-memory-3");
    has(
        gone,
        &[
            "The user has &lt;little&gt; time early.",
            "Deleted",
            "With text from a web page",
            "Recipe 1",
            "state=all&#38;before=4#memory-3",
        ],
    );
    has(item(page, "dreamt-memory-4"), &["The user plans ahead.", "In use", "Was of use"]);
    has(
        item(page, "dreamt-forecast-1"),
        &["&lt;invoices&gt; on Friday", "Being checked", "Not known yet whether it is of use"],
    );
}

#[tokio::test]
async fn each_recipe_has_its_record_its_share_and_where_it_is_from() {
    let g = dreamer(|_| {}).await;
    g.store.add_first_recipes(now()).await.unwrap();
    let pool = &g.a.st.pool;
    let sql = "INSERT INTO recipes (phase, settings, prompt, parent, state, why, created_at)
               SELECT phase, json_set(settings, '$.high', 0.7), 'Find <one> rule.', 4, 'active', 'A copy of recipe 4, in other words.', created_at
               FROM recipes WHERE id = 4";
    sqlx::query(sql).execute(pool).await.unwrap();
    sqlx::query("UPDATE recipes SET state = 'replaced' WHERE id = 5").execute(pool).await.unwrap();
    for (at, useful) in [(1, Some(true)), (2, Some(true)), (3, Some(false)), (4, None)] {
        let sql =
            "INSERT INTO dreams (id, recipe_id, night, status, created_at) VALUES (?, 10, '2026-12-30', 'done', '')";
        sqlx::query(sql).bind(at).execute(pool).await.unwrap();
        let sql = "INSERT INTO dreamt (dream_id, kind, item, useful, judged_at) VALUES (?1, 'experiment', ?1, ?2, ?3)";
        sqlx::query(sql).bind(at).bind(useful).bind(useful.map(|_| now())).execute(pool).await.unwrap();
    }
    for (status, refused) in [("nothing", false), ("nothing", false), ("nothing", true), ("failed", false)] {
        let sql =
            "INSERT INTO dreams (recipe_id, night, status, is_refused, created_at) VALUES (10, '2026-12-30', ?, ?, '')";
        sqlx::query(sql).bind(status).bind(refused).execute(pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO dreams (recipe_id, night, status, is_away, created_at) VALUES (10, '2026-12-30', 'failed', 1, '')",
    )
    .execute(pool)
    .await
    .unwrap();
    let page = g.page("/loops").await;
    let page = of_dreams(&page);
    assert!(!page.contains("id=\"recipe-5\""));
    let new = item(page, "recipe-10");
    has(
        new,
        &[
            "Recipe 10: rules",
            "3 to 8 memories that are alike by at least 0.7",
            "2 of use, 1 of no use, 1 not known yet",
            "2 answers without a find, 2 that could not be used",
            "% of the requests",
            "Made from recipe 4",
            "A copy of recipe 4, in other words.",
            "Find &lt;one&gt; rule.",
        ],
    );
    has(
        item(page, "recipe-1"),
        &["Recipe 1: associations", "Nothing known yet", "alike by 0.3 to 0.6", "As Wintermute dreamt."],
    );
    has(item(page, "recipe-8"), &["Recipe 8: predictions", "the last 14 days, up to 3 results"]);
}

#[tokio::test]
async fn predictions_show_how_often_they_came_true_and_each_change_can_be_undone() {
    let g = dreamer(|_| {}).await;
    g.store.add_first_recipes(now()).await.unwrap();
    a_night(&g, 1, None).await;
    dreamt(&g, 7, &[], &[Written::Forecast(on_fridays())]).await;
    let pool = &g.a.st.pool;
    for day in 1..=12 {
        let sql = "INSERT INTO forecast_days (forecast_id, day, hit, others_hit, others) VALUES (1, ?, ?, 1, 5)";
        sqlx::query(sql).bind(format!("2026-12-{day:02}")).bind(day > 2).execute(pool).await.unwrap();
    }
    sqlx::query("UPDATE forecasts SET certainty = 0.985").execute(pool).await.unwrap();
    let page = g.page("/loops").await;
    let forecast = item(of_dreams(&page), "forecast-1");
    let counts = "It came true on 10 of 12 days, and at other times in 12 of 60 cases.";
    has(forecast, &["Being checked", "&lt;invoices&gt;", counts, "98% certain"]);
    has(of_dreams(&page), &["Predictions: 1 being checked, 0 in use, 0 dropped not long ago"]);
    // Undoing its making drops it.
    let change: i64 =
        sqlx::query_scalar("SELECT change_id FROM changed WHERE kind = 'forecast'").fetch_one(pool).await.unwrap();
    has(forecast, &[&format!("href=\"/loops?changes={change}#change-{change}\"")]);
    has(item(of_dreams(&page), &format!("change-{change}")), &["Prediction 1", "Undo"]);
    let gone = g.press(&format!("/changes/{change}/undo"), "").await;
    assert_eq!(gone.status(), StatusCode::SEE_OTHER);
    let place = gone.headers()["location"].to_str().unwrap().to_owned();
    assert!(place.starts_with("/loops?done="), "{place}");
    let page = g.page(&place).await;
    has(&page, &[&format!("Change {change} is undone"), "0 being checked, 0 in use, 1 dropped"]);
    // The log stands open where a link leads into it.
    let page = g.page(&format!("/loops?changes={change}")).await;
    has(&page, &["id=\"dream-log\" open"]);
    assert_eq!(g.a.get("/loops?changes=x").await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_replaced_recipe_can_be_brought_back_from_the_log() {
    let g = dreamer(|_| {}).await;
    g.store.add_first_recipes(now()).await.unwrap();
    let pool = &g.a.st.pool;
    for sql in [
        "INSERT INTO recipes (phase, settings, prompt, parent, state, why, created_at)
         SELECT phase, settings, '', 1, 'active', 'A copy.', created_at FROM recipes WHERE id = 1",
        "UPDATE recipes SET state = 'replaced' WHERE id = 2",
        "INSERT INTO changes (id, what, by, created_at) VALUES (77, 'added', 'regulator', '2027-01-01T02:00:00Z')",
        "INSERT INTO changed (change_id, kind, item, before, after) VALUES
           (77, 'recipe', 2, '{\"state\":\"active\"}', '{\"state\":\"replaced\"}'), (77, 'recipe', 10, NULL, '{\"state\":\"active\"}')",
    ] {
        sqlx::query(sql).execute(pool).await.unwrap();
    }
    let page = g.page("/loops").await;
    has(
        item(of_dreams(&page), "change-77"),
        &["Replaced by Kuang, by what became of its dreams", "Recipe 2", "Recipe 10"],
    );
    has(item(of_dreams(&page), "recipe-10"), &["Change 77"]);
    assert_eq!(g.press("/changes/77/undo", "").await.status(), StatusCode::SEE_OTHER);
    let page = g.page("/loops").await;
    assert!(page.contains("id=\"recipe-2\"") && !page.contains("id=\"recipe-10\""));
}

#[tokio::test]
async fn what_it_says_of_dreams_is_not_read_from_all_of_them() {
    let queries = [
        ("the recipes", "AS \"refused!: u32\"", "INDEX dreams_recipe"),
        ("the dreams of a night", "d.is_away AS \"is_away: bool\"", "INDEX dreams_recipe"),
        ("what they have written", "w.judged_at IS NOT NULL AS \"judged!: bool\"", "INDEX dreams_recipe"),
        ("the last night", "AS \"is_over!: bool\"", "SEARCH dream_nights"),
        ("the predictions", "AS \"others_hit!: u32\"", "INDEX forecasts_open"),
    ];
    support::assert_plans(
        &queries,
        &["SCAN r", "SCAN l", "SCAN t", "SCAN forecasts USING INDEX forecasts_open", "USE TEMP B-TREE FOR ORDER BY"],
    )
    .await;
}
