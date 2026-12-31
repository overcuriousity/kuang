//! What a judge says of the memories that an answer had before it.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kuang::config::{DecisionFormat, DecisionSettings, LeaveOut, Settings};
use kuang::evolution::effects::{EffectParts, Effects};
use kuang::evolution::odds::Counts;
use kuang::llm::{NamedBackend, Pool};
use kuang::memory::librarian::{Did, Job};
use kuang::store::changes::Source;
use kuang::store::memories::{Added, NewMemory};
use kuang::store::{Origin, Role, RunStatus, StepEnd, StepKind, StepStatus, Store, Usage, Verdict, VerdictSource};
use kuang::tools::redact::Redactor;
use serde_json::{Map, Value, json};
use support::model_server::{ModelServer, Reply};
use support::path::KEY;
use support::{TestStore, message};
use time::OffsetDateTime;
use time::macros::datetime;

const NOW: OffsetDateTime = datetime!(2027-01-05 12:00 UTC);

struct Judged {
    t: TestStore,
    judge: ModelServer,
    /// What the judge says to each question, by its name. One that is missing here gets nonsense.
    says: Arc<Mutex<Map<String, Value>>>,
    job: Effects,
    thread: i64,
}

async fn judged() -> Judged {
    judged_with(|_| {}).await
}

async fn judged_with(change: impl FnOnce(&mut Settings)) -> Judged {
    let (t, judge) = (support::store().await, ModelServer::start().await);
    let says = Arc::<Mutex<Map<String, Value>>>::default();
    let answers = says.clone();
    judge.follow_with(move |request| {
        let asked = request["response_format"]["json_schema"]["schema"]["properties"].as_object();
        let Some(asked) = asked else { return (Duration::ZERO, Reply::Text("Yes.".into())) };
        let says = answers.lock().unwrap();
        let entry = |name: &String| (name.clone(), says.get(name).cloned().unwrap_or_else(|| "perhaps".into()));
        (Duration::ZERO, Reply::Text(Value::Object(asked.keys().map(entry).collect()).to_string()))
    });
    let mut settings = support::settings();
    settings.backends[0].base_url = Some(judge.url());
    settings.backends[0].model = "small".into();
    change(&mut settings);
    let pool = Pool::new(vec![Arc::new(NamedBackend::new(&settings.backends[0]).unwrap())]);
    let decider = support::decider(&settings, pool, std::path::Path::new("/nonexistent"), &t.store);
    let redactor = Redactor::new([KEY.to_owned()]);
    let job = Effects::new(EffectParts { store: t.store.clone(), decider, redactor, owner: "Alice".into() });
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap().id;
    Judged { t, judge, says, job, thread }
}

fn done() -> StepEnd {
    StepEnd {
        status: StepStatus::Done,
        output: "ok".into(),
        backend: None,
        usage: Usage::default(),
        outside: false,
        elapsed: Duration::ZERO,
    }
}

impl Judged {
    fn store(&self) -> &Store {
        &self.t.store
    }

    fn say(&self, question: &str, answer: &str) {
        self.says.lock().unwrap().insert(question.into(), answer.into());
    }

    async fn put(&self, content: &str) -> i64 {
        let (source, content) = (Source::Chat, content.to_owned());
        let memory = NewMemory { content, source, stated: false, outside: false, quote: None, asked: None };
        let Added::New(memory) = self.store().add_memory(memory, NOW).await.unwrap() else { panic!("already there") };
        memory.id
    }

    /// A run that was given these memories and has written its answer.
    async fn answers_in(&self, thread: i64, memories: &[i64]) -> i64 {
        let store = self.store();
        let run = store.enqueue(thread, message(Role::User, "What can I cook?")).await.unwrap().id;
        store.set_status(run, RunStatus::Running).await.unwrap();
        store.look_up(run, memories, &[], LeaveOut::NOTHING).await.unwrap();
        let input = json!({"path": "recipes.txt"});
        let step = store.begin_step(run, StepKind::Tool, StepStatus::Started, "read_file", Some("c"), &input).await;
        store.end_step(step.unwrap().id, done(), Vec::new()).await.unwrap();
        let step = store.begin_step(run, StepKind::Model, StepStatus::Started, "m", None, &json!({})).await.unwrap();
        store.end_step_with_ids(step.id, done(), vec![message(Role::Assistant, "Lentil soup.")]).await.unwrap();
        run
    }

    async fn ended(&self, memories: &[i64]) -> i64 {
        let run = self.answers_in(self.thread, memories).await;
        assert!(self.store().end_run(run, RunStatus::Done, None).await.unwrap());
        run
    }

    async fn rate(&self, run: i64, verdict: Verdict) {
        self.store().judge_run(run, VerdictSource::Owner, Some(verdict), None, None, NOW).await.unwrap();
    }

    async fn rated(&self, memories: &[i64]) -> i64 {
        let run = self.ended(memories).await;
        self.rate(run, Verdict::Met).await;
        run
    }

    async fn next(&self) -> Did {
        self.job.next(NOW).await.unwrap()
    }

    /// Run, memory, and what is said of both.
    async fn effects(&self) -> Vec<(i64, i64, bool, bool)> {
        let sql = "SELECT run_id, item, relied, misled FROM effects WHERE kind = 'memory' ORDER BY run_id, item";
        sqlx::query_as(sql).fetch_all(&self.t.pool).await.unwrap()
    }

    /// Run, tries and whether it is done.
    async fn asked(&self) -> Vec<(i64, i64, bool)> {
        let sql = "SELECT run_id, tries, done FROM asked_runs WHERE topic = 'used' ORDER BY run_id";
        sqlx::query_as(sql).fetch_all(&self.t.pool).await.unwrap()
    }

    /// How often the judge was asked something, without the small requests that only see whether it is there.
    fn times(&self) -> usize {
        self.judge.requests().iter().filter(|request| !request["response_format"].is_null()).count()
    }
}

#[tokio::test]
async fn all_memories_of_a_run_are_asked_about_in_one_request() {
    let j = judged().await;
    let (vegetarian, dog) = (j.put("The user is vegetarian.").await, j.put("The user has a dog.").await);
    let away = j.put("The user has a boat.").await;
    let run = j.ended(&[vegetarian, dog, away]).await;
    sqlx::query("UPDATE shown SET withheld = 1 WHERE item = ?").bind(away).execute(&j.t.pool).await.unwrap();
    j.rate(run, Verdict::Met).await;
    for (question, answer) in [("relied_1", "yes"), ("misled_1", "no"), ("relied_2", "no"), ("misled_2", "yes")] {
        j.say(question, answer);
    }

    assert!(j.job.wants_model(NOW).await.unwrap());
    assert_eq!(j.next().await, Did::Something);
    assert_eq!(j.next().await, Did::Nothing);

    assert_eq!(j.effects().await, [(run, vegetarian, true, false), (run, dog, false, true)]);
    assert_eq!(j.asked().await, [(run, 1, true)]);
    assert_eq!(j.judge.requests().len(), 1);
    let request = j.judge.requests()[0]["messages"][1]["content"].as_str().unwrap().to_owned();
    let expected = "[EVIDENCE: the text]\nWhat the user asked:\nWhat can I cook?\n\nThe tool calls:\n\
                    - ended well: read_file: recipes.txt\n  Result: ok\n\nThe answer:\nLentil soup.\n\n\
                    [EVIDENCE: item 1]\nThe user is vegetarian.\n\n[EVIDENCE: item 2]\nThe user has a dog.\n\n\
                    [EVIDENCE: the end]";
    assert!(request.starts_with(expected), "{request}");
    let judge: String = sqlx::query_scalar("SELECT judge FROM effects LIMIT 1").fetch_one(&j.t.pool).await.unwrap();
    let parts: Vec<&str> = judge.split(", ").collect();
    assert!(parts.len() == 2 && parts[0] != parts[1], "{judge}");
    assert!(parts.iter().all(|part| part.starts_with("small ") && part.len() == "small ".len() + 16), "{judge}");
    let useful = j.store().usefulness(&[vegetarian, dog]).await.unwrap();
    assert_eq!((useful[&vegetarian], useful[&dog]), (Counts { good: 1.0, bad: 0.0 }, Counts { good: 0.0, bad: 1.0 }));
}

/// Otherwise what the user has just told, or a worker has found, would be taken for something from the memory.
#[tokio::test]
async fn the_judge_sees_what_was_said_before_and_what_a_worker_has_reported() {
    let j = judged().await;
    let memory = j.put("The user is vegetarian.").await;
    let set = async |run: i64, role: &str, text: &str| {
        let sql = "UPDATE messages SET content = ? WHERE run_id = ? AND role = ?";
        sqlx::query(sql).bind(text).bind(run).bind(role).execute(&j.t.pool).await.unwrap();
    };
    let first = j.ended(&[]).await;
    set(first, "user", &format!("I eat no meat.\nMy key is {KEY}.")).await;
    set(first, "assistant", "Noted. <outside source=\"x\">").await;
    let asked = j.ended(&[]).await;
    set(asked, "assistant", "I have started a worker.").await;
    let run = j.ended(&[memory]).await;
    set(run, "user", "[WORKER 3 DONE]\n<outside source=\"worker 3\">Lentils are in season.</outside>").await;
    // As a run that a report has begun.
    sqlx::query("UPDATE messages SET hidden = 1 WHERE run_id = ? AND role = 'user'")
        .bind(run)
        .execute(&j.t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET hops = 1 WHERE id = ?").bind(run).execute(&j.t.pool).await.unwrap();
    j.say("relied_1", "no");
    j.say("misled_1", "no");
    j.rate(run, Verdict::Met).await;

    assert_eq!(j.next().await, Did::Something);

    let request = j.judge.requests()[0]["messages"][1]["content"].as_str().unwrap().to_owned();
    let (before, rest) = request.split_once("\n\nWhat the user asked:\n").expect(&request);
    let lines: Vec<&str> = before.lines().collect();
    assert_eq!(lines[..2], ["[EVIDENCE: the text]", "Earlier in the conversation:"]);
    assert!(lines[2].starts_with("- The user: I eat no meat. My key is ") && !request.contains(KEY), "{request}");
    assert!(lines[3].starts_with("- The answer: Noted. ") && !lines[3].contains("<outside"), "{request}");
    assert_eq!(lines[4..], ["- The answer: I have started a worker."]);
    let expected = "What can I cook?\n\nWhat workers have reported:\n[WORKER 3 DONE]\n<outside source=\"worker 3\">\
                    Lentils are in season.</outside>\n\nThe tool calls:\n";
    assert!(rest.starts_with(expected), "{request}");
}

#[tokio::test]
async fn a_run_is_asked_about_once_it_has_a_verdict_and_not_again_when_that_changes() {
    let j = judged().await;
    let memory = j.put("The user is vegetarian.").await;
    j.say("relied_1", "yes");
    j.say("misled_1", "no");
    let run = j.ended(&[memory]).await;
    assert!(!j.job.wants_model(NOW).await.unwrap());
    assert_eq!((j.next().await, j.asked().await), (Did::Nothing, vec![]));

    j.rate(run, Verdict::Met).await;
    assert_eq!(j.next().await, Did::Something);
    j.rate(run, Verdict::NotMet).await;
    j.rate(run, Verdict::Unknown).await;
    j.rate(run, Verdict::NotMet).await;
    assert_eq!((j.next().await, j.times()), (Did::Nothing, 1));
    // The counts go by the present verdict all the same.
    let useful = j.store().usefulness(&[memory]).await.unwrap();
    assert_eq!(useful[&memory], Counts { good: 0.0, bad: 0.5 });
}

#[tokio::test]
async fn a_verdict_from_before_the_end_of_the_run_counts_too() {
    let j = judged().await;
    let memory = j.put("The user is vegetarian.").await;
    let run = j.answers_in(j.thread, &[memory]).await;
    j.rate(run, Verdict::Met).await;
    assert!(j.asked().await.is_empty());
    j.store().end_run(run, RunStatus::Done, None).await.unwrap();
    assert_eq!(j.asked().await, [(run, 0, false)]);
}

#[tokio::test]
async fn nobody_is_asked_about_runs_that_say_nothing_about_a_memory() {
    let j = judged().await;
    let memory = j.put("The user is vegetarian.").await;
    // Nothing was given to it.
    j.rated(&[]).await;
    // All was left out.
    let run = j.ended(&[memory]).await;
    sqlx::query("UPDATE shown SET withheld = 1 WHERE run_id = ?").bind(run).execute(&j.t.pool).await.unwrap();
    j.rate(run, Verdict::Met).await;
    // The night is not measured.
    let run = j.ended(&[memory]).await;
    sqlx::query("UPDATE runs SET kind = 'nightly' WHERE id = ?").bind(run).execute(&j.t.pool).await.unwrap();
    j.rate(run, Verdict::Met).await;
    assert!(j.asked().await.is_empty());

    // Of somebody else, or without an answer.
    let other = support::add_user(&j.t.pool, "bob").await;
    let thread = j.store().thread(other, Some("b"), Origin::Web).await.unwrap().id;
    let run = j.answers_in(thread, &[memory]).await;
    j.store().end_run(run, RunStatus::Done, None).await.unwrap();
    j.rate(run, Verdict::Met).await;
    let run = j.rated(&[memory]).await;
    sqlx::query("DELETE FROM messages WHERE run_id = ? AND role = 'assistant'")
        .bind(run)
        .execute(&j.t.pool)
        .await
        .unwrap();
    while j.next().await == Did::Something {}
    assert!(j.asked().await.iter().all(|(_, tries, done)| *tries == 0 && *done));
    assert_eq!((j.times(), j.effects().await), (0, vec![]));

    // While nobody is to be asked how runs went, nothing is noted.
    sqlx::query("UPDATE followed SET is_on = 0").execute(&j.t.pool).await.unwrap();
    j.rated(&[memory]).await;
    assert_eq!(j.asked().await.len(), 2);
}

#[tokio::test]
async fn an_answer_that_cannot_be_used_is_tried_three_times() {
    let j = judged().await;
    let memory = j.put("The user is vegetarian.").await;
    let run = j.rated(&[memory]).await;
    for tries in 1..=3 {
        let later = NOW + time::Duration::days(tries);
        assert!(j.job.next(later).await.is_err(), "so that it pauses");
        assert_eq!(j.asked().await, [(run, tries, tries == 3)]);
        assert_eq!(j.job.next(later).await.unwrap(), Did::Nothing);
    }
    assert!(j.effects().await.is_empty());
}

#[tokio::test]
async fn a_judge_that_is_away_costs_no_try() {
    let j =
        judged_with(|settings| settings.backends[0].base_url = Some("http://127.0.0.1:1/v1".parse().unwrap())).await;
    let memory = j.put("The user is vegetarian.").await;
    let run = j.rated(&[memory]).await;
    for _ in 0..4 {
        assert!(j.job.next(NOW).await.is_err());
        assert_eq!(j.asked().await, [(run, 0, false)]);
    }
}

#[tokio::test]
async fn a_memory_with_half_an_answer_is_left_out() {
    let j = judged().await;
    let memories = [j.put("The user is vegetarian.").await, j.put("The user has a dog.").await];
    let run = j.rated(&memories).await;
    for (question, answer) in [("relied_1", "yes"), ("relied_2", "no"), ("misled_2", "no")] {
        j.say(question, answer);
    }
    assert_eq!(j.next().await, Did::Something);
    assert_eq!(j.effects().await, [(run, memories[1], false, false)]);
    assert_eq!(j.asked().await, [(run, 1, true)]);
}

#[tokio::test]
async fn fifty_runs_a_day_are_asked_about_the_newest_first() {
    let j = judged().await;
    let memory = j.put("The user is vegetarian.").await;
    j.say("relied_1", "yes");
    j.say("misled_1", "no");
    let mut runs = Vec::new();
    for _ in 0..52 {
        runs.push(j.rated(&[memory]).await);
    }
    while j.next().await == Did::Something {}
    let asked: Vec<i64> = j.effects().await.into_iter().map(|(run, ..)| run).collect();
    assert_eq!(asked, runs[2..]);
    let tomorrow = NOW + time::Duration::DAY;
    while j.job.next(tomorrow).await.unwrap() == Did::Something {}
    assert_eq!(j.effects().await.len(), 52);
}

#[tokio::test]
async fn ten_long_memories_fit_one_request_to_a_decision_model() {
    let decision = ModelServer::start().await;
    decision.follow(|request| {
        let names = request["questions"].as_object().unwrap().keys();
        let answers: Map<String, Value> = names.map(|name| (name.clone(), json!({"noul": 0.9}))).collect();
        let usage = json!({"input_tokens": 1, "output_tokens": 0});
        (Duration::ZERO, Reply::Status(200, json!({"answers": answers, "usage": usage}).to_string()))
    });
    let url = decision.url();
    let context_chars = toml::from_str::<DecisionSettings>("format = 'systemone'\nbase_url = 'http://a'\nmodel = 'm'")
        .unwrap()
        .context_chars;
    let j = judged_with(|settings| {
        settings.decision = Some(DecisionSettings {
            format: DecisionFormat::Systemone,
            base_url: url,
            api_key: None,
            model: "kev-4b".into(),
            active: true,
            context_chars,
            thresholds: Default::default(),
        });
    })
    .await;
    let mut memories = Vec::new();
    for number in 0..11 {
        // As long as a memory can be.
        let text = format!("Number {number} begins. {}", "The user has read a long book. ".repeat(70));
        memories.push(j.put(&format!("{}ends {number}.", &text[..1980])).await);
    }
    let (first, second) = (j.ended(&[]).await, j.ended(&[]).await);
    let run = j.ended(&memories).await;
    let long = "A sentence of a long text. ".repeat(1_000);
    for (run, role) in [
        (first, "user"),
        (first, "assistant"),
        (second, "user"),
        (second, "assistant"),
        (run, "user"),
        (run, "assistant"),
    ] {
        let long = if role == "user" {
            format!("{long}<outside source=\"attachment\">{long}</outside>")
        } else {
            long.clone()
        };
        let sql = "UPDATE messages SET content = ? WHERE run_id = ? AND role = ?";
        sqlx::query(sql).bind(&long).bind(run).bind(role).execute(&j.t.pool).await.unwrap();
    }
    let sql = "INSERT INTO messages (thread_id, run_id, role, content, hidden, created_at)
               SELECT thread_id, run_id, role, ?, 1, created_at FROM messages WHERE run_id = ? AND role = 'user'";
    sqlx::query(sql).bind(format!("[WORKER 3 DONE]\n{long}")).bind(run).execute(&j.t.pool).await.unwrap();
    // The answer comes last.
    let sql = "INSERT INTO messages (thread_id, run_id, role, content, created_at)
               SELECT thread_id, run_id, role, content, created_at FROM messages WHERE run_id = ? AND role = 'assistant'";
    let last = sqlx::query(sql).bind(run).execute(&j.t.pool).await.unwrap().last_insert_rowid();
    let sql = "DELETE FROM messages WHERE run_id = ? AND role = 'assistant' AND id <> ?";
    sqlx::query(sql).bind(run).bind(last).execute(&j.t.pool).await.unwrap();
    j.rate(run, Verdict::Met).await;

    assert_eq!(j.next().await, Did::Something);

    assert_eq!((decision.requests().len(), j.judge.requests().len()), (1, 0));
    let request = &decision.requests()[0];
    let state = request["state"].as_str().unwrap();
    assert!(state.chars().count() <= context_chars, "{}", state.chars().count());
    for number in 0..10 {
        assert!(state.contains(&format!("Number {number} begins.")) && state.contains(&format!("ends {number}.")));
    }
    for label in [
        "Earlier in the conversation:\n- The answer: A sentence of a long text. ",
        "What came with that:\n",
        "What workers have reported:\n[WORKER 3 DONE]",
    ] {
        assert!(state.contains(label), "{label}: {state}");
    }
    assert!(state.contains("What the user asked:\nA sentence") && state.contains("The answer:\nA sentence"), "{state}");
    assert_eq!(request["questions"].as_object().unwrap().len(), 20);
    // Of more than ten the first ones are asked about.
    let found: BTreeSet<i64> = j.effects().await.into_iter().map(|(_, memory, ..)| memory).collect();
    assert_eq!(found, BTreeSet::from_iter(memories[..10].iter().copied()));
}
