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
        ("dreams", "It begins once an answer has relied on a dream, or none has for 28 days"),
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
