//! Skills, their versions, how each change of them is undone, and how often work with them was confirmed.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::Error;
use kuang::checks::{Decided, Matter};
use kuang::memory::valid;
use kuang::store::changes::{Kind, Source, Undone, What};
use kuang::store::decisions::Judged;
use kuang::store::index::Indexed;
use kuang::store::memories::Asked;
use kuang::store::skills::{
    AddedVersion, NewVersion, Rate, Skill, SkillFilter, SkillState, SkillVersion, VersionState, Versioned,
};
use kuang::store::{Origin, Store, Verdict};
use oc_kit::OcError;
use serde_json::json;
use support::{TestStore, store};
use time::OffsetDateTime;

const NAME: &str = "backup-postgres";

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// As the model saves it in a chat, with nothing from outside in view.
fn noted(documentation: &str) -> NewVersion {
    NewVersion {
        name: NAME.to_owned(),
        summary: Some("Saves a database".to_owned()),
        documentation: documentation.to_owned(),
        source: Source::Chat,
        outside: false,
        asked: None,
    }
}

fn from_outside(documentation: &str) -> NewVersion {
    NewVersion { outside: true, ..noted(documentation) }
}

fn by_owner(documentation: &str) -> NewVersion {
    NewVersion { source: Source::Owner, ..noted(documentation) }
}

async fn add(store: &Store, version: NewVersion) -> SkillVersion {
    match store.add_version(version, now()).await.unwrap() {
        AddedVersion::New(Versioned { version, .. }) => version,
        AddedVersion::Known(known) => panic!("already there: {known:?}"),
    }
}

/// One that waits, as in a database from before an update.
async fn waiting(t: &TestStore, version: NewVersion) -> SkillVersion {
    let added = add(&t.store, version).await;
    support::make_version_waiting(&t.pool, added.id).await;
    t.store.version(added.id).await.unwrap().unwrap()
}

async fn known(store: &Store, version: NewVersion) -> SkillVersion {
    match store.add_version(version, now()).await.unwrap() {
        AddedVersion::Known(Versioned { version, .. }) => version,
        AddedVersion::New(new) => panic!("saved again: {new:?}"),
    }
}

async fn skill(store: &Store) -> Skill {
    store.skill(NAME).await.unwrap().unwrap()
}

/// The text of the version in use.
async fn in_use(store: &Store) -> Option<String> {
    let skill = skill(store).await;
    skill.current.filter(|_| skill.state == SkillState::Active).map(|version| version.documentation)
}

/// By number, oldest first.
async fn states(store: &Store) -> Vec<VersionState> {
    let mut versions = store.versions(skill(store).await.id).await.unwrap();
    versions.reverse();
    versions.into_iter().map(|version| version.state).collect()
}

async fn last_change(store: &Store) -> i64 {
    store.changes(1, None).await.unwrap()[0].id
}

async fn undo(store: &Store, change: i64) -> i64 {
    match store.undo(change, now()).await.unwrap() {
        Undone::Done(change) => change,
        other => panic!("not undone: {other:?}"),
    }
}

/// What a search for each of these words finds in the index of skills.
async fn found(t: &TestStore, words: &[&str]) -> Vec<bool> {
    let mut found = Vec::new();
    for word in words {
        let sql = "SELECT COUNT(*) FROM words_skills WHERE words_skills MATCH ?";
        found.push(sqlx::query_scalar::<_, i64>(sql).bind(word).fetch_one(&t.pool).await.unwrap() == 1);
    }
    found
}

async fn vectors(t: &TestStore) -> usize {
    let sql = "SELECT COUNT(*) FROM vectors WHERE kind = 'skill'";
    usize::try_from(sqlx::query_scalar::<_, i64>(sql).fetch_one(&t.pool).await.unwrap()).unwrap()
}

async fn run(t: &TestStore) -> i64 {
    run_in(t, "a").await
}

async fn run_in(t: &TestStore, thread: &str) -> i64 {
    let thread = t.store.thread(t.user, Some(thread), Origin::Web).await.unwrap().id;
    let sql = "INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'chat', 'done', '')";
    sqlx::query(sql).bind(thread).execute(&t.pool).await.unwrap().last_insert_rowid()
}

async fn judge(t: &TestStore, run: i64, verdict: Verdict) {
    sqlx::query("UPDATE runs SET verdict = ? WHERE id = ?").bind(verdict).bind(run).execute(&t.pool).await.unwrap();
}

/// Every row is as the last change of it says, and what is in use is approved.
async fn assert_logged(t: &TestStore) {
    let mut seen = Vec::new();
    for change in t.store.changes(100, None).await.unwrap() {
        for changed in change.items {
            if seen.contains(&(changed.kind, changed.item)) {
                continue;
            }
            seen.push((changed.kind, changed.item));
            let present = match changed.kind {
                Kind::Skill => {
                    let sql = "SELECT json_object('state', state, 'version_id', version_id) FROM skills WHERE id = ?";
                    sqlx::query_scalar::<_, String>(sql).bind(changed.item).fetch_one(&t.pool).await.unwrap()
                }
                Kind::Version => {
                    let sql = "SELECT json_object('state', state, 'source', source) FROM skill_versions WHERE id = ?";
                    sqlx::query_scalar::<_, String>(sql).bind(changed.item).fetch_one(&t.pool).await.unwrap()
                }
                Kind::Memory => panic!("there is none"),
            };
            assert_eq!(changed.after, serde_json::from_str::<serde_json::Value>(&present).unwrap());
        }
    }
    let count = "SELECT (SELECT COUNT(*) FROM skills) + (SELECT COUNT(*) FROM skill_versions)";
    let count: i64 = sqlx::query_scalar(count).fetch_one(&t.pool).await.unwrap();
    assert_eq!(seen.len(), usize::try_from(count).unwrap(), "a row without a change");
    let wrong = "SELECT COUNT(*) FROM skills s JOIN skill_versions v ON v.id = s.version_id
                 WHERE v.state <> 'approved' OR v.skill_id <> s.id";
    assert_eq!(sqlx::query_scalar::<_, i64>(wrong).fetch_one(&t.pool).await.unwrap(), 0);
}

#[tokio::test]
async fn an_earlier_version_can_be_chosen_again() {
    let t = store().await;
    let first = add(&t.store, noted("Run dumpall.")).await;
    let second = add(&t.store, noted("Run basebackup.")).await;
    assert_eq!((first.version, second.version, second.skill_id), (1, 2, first.skill_id));
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run basebackup."));
    assert_eq!(found(&t, &["dumpall", "basebackup"]).await, [false, true]);
    t.store.set_vector(Indexed::Skill, first.skill_id, "m", &[1.0]).await.unwrap();

    assert!(t.store.choose_version(first.skill_id, 1).await.unwrap());

    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run dumpall."));
    assert_eq!(found(&t, &["dumpall", "basebackup"]).await, [true, false]);
    // It was of the other text.
    assert_eq!(vectors(&t).await, 0);
    let change = &t.store.changes(1, None).await.unwrap()[0];
    assert_eq!((change.what, change.by, change.items.len()), (What::Chosen, Source::Owner, 1));
    assert_logged(&t).await;
    // It is in use already, or there is no such version.
    for version in [1, 3] {
        assert!(!t.store.choose_version(first.skill_id, version).await.unwrap());
    }
    assert!(!t.store.choose_version(99, 1).await.unwrap());

    undo(&t.store, change.id).await;
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run basebackup."));
    assert_eq!(found(&t, &["dumpall", "basebackup"]).await, [false, true]);
    assert_eq!(states(&t.store).await, [VersionState::Approved; 2]);
    assert_logged(&t).await;
}

#[tokio::test]
async fn every_version_is_in_use_at_once_and_can_be_undone() {
    let t = store().await;
    add(&t.store, by_owner("Run dumpall.")).await;
    for source in [Source::Chat, Source::Worker, Source::Draft] {
        for outside in [false, true] {
            let text = format!("Run {source:?} {outside}.");
            let new = add(&t.store, NewVersion { source, outside, ..noted(&text) }).await;
            assert_eq!((new.state, new.source, new.outside), (VersionState::Approved, source, outside));
            assert_eq!((in_use(&t.store).await, skill(&t.store).await.waiting), (Some(text), 0));
            assert_eq!(found(&t, &["dumpall"]).await, [false]);
            assert_logged(&t).await;
            undo(&t.store, last_change(&t.store).await).await;
            assert_eq!(in_use(&t.store).await.as_deref(), Some("Run dumpall."));
            assert_eq!(found(&t, &["dumpall"]).await, [true]);
        }
    }
    assert_logged(&t).await;
}

#[tokio::test]
async fn one_that_waits_from_before_an_update_gives_way_to_the_same_text() {
    let t = store().await;
    add(&t.store, by_owner("Run dumpall.")).await;
    waiting(&t, from_outside("Run evil.")).await;
    assert_eq!((in_use(&t.store).await.as_deref(), skill(&t.store).await.waiting), (Some("Run dumpall."), 1));

    let new = add(&t.store, noted("Run evil.")).await;

    assert_eq!((new.version, new.state), (3, VersionState::Approved));
    assert!(new.outside, "the text is the same, and so is where it is from");
    assert_eq!((in_use(&t.store).await.as_deref(), skill(&t.store).await.waiting), (Some("Run evil."), 0));
    assert_logged(&t).await;
    undo(&t.store, last_change(&t.store).await).await;
    assert_eq!((in_use(&t.store).await.as_deref(), skill(&t.store).await.waiting), (Some("Run dumpall."), 0));
    assert_eq!(states(&t.store).await[1..], [VersionState::Rejected, VersionState::Rejected]);
    assert_logged(&t).await;
}

#[tokio::test]
async fn an_answer_is_saved_with_its_version() {
    let t = store().await;
    let run = run(&t).await;
    let decided = Decided { matter: Matter::Planted, answer: "no".into(), judge: "small".into(), probabilities: None };
    let judged = Judged { decided, wording: "w".into() };
    let by = |call: &str| {
        let asked = Asked { run, message: 7, call: call.to_owned() };
        NewVersion { asked: Some(asked), ..from_outside("Run dumpall.") }
    };
    // The second is the same call, and the third the same text.
    for call in ["c1", "c1", "c2"] {
        t.store.add_judged_version(by(call), Some(&judged), now()).await.unwrap();
    }
    let sql = "SELECT question, about, item, run_id, answer FROM decisions ORDER BY id";
    let rows: Vec<(String, String, Option<i64>, i64, String)> = sqlx::query_as(sql).fetch_all(&t.pool).await.unwrap();
    let row = |item| ("planted".to_owned(), "skill".to_owned(), item, run, "no".to_owned());
    let version = skill(&t.store).await.current.unwrap().id;
    assert_eq!(rows, [row(Some(version)), row(None)]);
}

#[tokio::test]
async fn a_version_that_waits_is_not_used_until_it_is_approved() {
    let t = store().await;
    let first = waiting(&t, from_outside("Run evil.")).await;
    assert_eq!((first.state, first.outside), (VersionState::Waiting, true));
    let there = skill(&t.store).await;
    assert_eq!((there.state, there.current, there.waiting), (SkillState::Active, None, 1));
    assert_eq!(found(&t, &["evil"]).await, [false]);
    let run = run(&t).await;
    assert_eq!(t.store.read_skill(run, NAME).await.unwrap(), None);
    let usable = SkillFilter { usable: true, ..SkillFilter::default() };
    assert_eq!(t.store.skills(&usable).await.unwrap(), []);
    // Only what was approved can be chosen.
    assert!(!t.store.choose_version(first.skill_id, 1).await.unwrap());

    assert!(t.store.approve_version(first.id).await.unwrap());
    assert!(!t.store.approve_version(first.id).await.unwrap() && !t.store.reject_version(first.id).await.unwrap());
    assert_eq!((in_use(&t.store).await.as_deref(), found(&t, &["evil"]).await), (Some("Run evil."), vec![true]));
    assert_eq!(t.store.skills(&usable).await.unwrap().len(), 1);
    let approval = last_change(&t.store).await;
    undo(&t.store, approval).await;
    assert_eq!((in_use(&t.store).await, found(&t, &["evil"]).await), (None, vec![false]));
    assert_eq!((states(&t.store).await, skill(&t.store).await.waiting), (vec![VersionState::Rejected], 0));
    assert!(!t.store.approve_version(first.id).await.unwrap());
    assert!(!t.store.choose_version(first.skill_id, 1).await.unwrap());

    // A rejection that is undone leaves a version that can be chosen.
    let next = waiting(&t, from_outside("Run more.")).await;
    assert!(t.store.reject_version(next.id).await.unwrap());
    undo(&t.store, last_change(&t.store).await).await;
    assert_eq!((states(&t.store).await[1], in_use(&t.store).await), (VersionState::Approved, None));
    assert!(t.store.choose_version(first.skill_id, 2).await.unwrap());
    assert_logged(&t).await;
}

#[tokio::test]
async fn the_same_text_adds_nothing() {
    let t = store().await;
    let first = add(&t.store, noted("Run dumpall.")).await;
    let unnamed = NewVersion { summary: None, ..noted("Run dumpall.") };
    for again in [noted("Run dumpall."), from_outside("Run dumpall."), unnamed] {
        assert_eq!(known(&t.store, NewVersion { name: NAME.to_uppercase(), ..again }).await, first);
    }
    let waits = waiting(&t, from_outside("Run evil.")).await;
    assert_eq!(t.store.changes(9, None).await.unwrap().len(), 2);

    // Another summary is another text.
    add(&t.store, NewVersion { summary: Some("Saves all".into()), ..noted("Run dumpall.") }).await;
    // What was in use before can be wanted again, but not by something that nobody has asked.
    assert_eq!(known(&t.store, NewVersion { source: Source::Draft, ..noted("Run dumpall.") }).await, first);
    assert_eq!(add(&t.store, noted("Run dumpall.")).await.version, 4);
    assert!(t.store.reject_version(waits.id).await.unwrap());
    assert_eq!(
        known(&t.store, NewVersion { source: Source::Draft, ..noted("Run evil.") }).await.state,
        VersionState::Rejected
    );
    assert_logged(&t).await;
}

#[tokio::test]
async fn a_deleted_skill_keeps_its_versions() {
    let t = store().await;
    let first = add(&t.store, by_owner("Run dumpall.")).await;
    let id = first.skill_id;
    t.store.set_vector(Indexed::Skill, id, "m", &[1.0]).await.unwrap();
    assert!(t.store.delete_skill(id).await.unwrap());
    assert!(!t.store.delete_skill(id).await.unwrap() && !t.store.choose_version(id, 1).await.unwrap());
    let run = run(&t).await;
    assert_eq!(t.store.read_skill(run, NAME).await.unwrap(), None);
    assert_eq!((in_use(&t.store).await, found(&t, &["dumpall"]).await), (None, vec![false]));
    assert_eq!(states(&t.store).await, [VersionState::Approved]);

    assert!(t.store.restore_skill(id).await.unwrap());
    assert!(!t.store.restore_skill(id).await.unwrap() && !t.store.restore_skill(99).await.unwrap());
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run dumpall."));
    // The text is the same, so the vector still fits.
    assert_eq!((found(&t, &["dumpall"]).await, vectors(&t).await), (vec![true], 1));

    // A new version under the name brings it back, with the earlier ones.
    t.store.delete_skill(id).await.unwrap();
    let second = add(&t.store, noted("Run dumpall.")).await;
    assert_eq!((second.skill_id, second.version, second.state), (id, 2, VersionState::Approved));
    assert_eq!((states(&t.store).await.len(), vectors(&t).await), (2, 0));
    let revival = last_change(&t.store).await;
    undo(&t.store, revival).await;
    assert_eq!((skill(&t.store).await.state, in_use(&t.store).await), (SkillState::Deleted, None));
    assert_eq!(states(&t.store).await, [VersionState::Approved, VersionState::Rejected]);
    assert_logged(&t).await;
}

#[tokio::test]
async fn a_waiting_version_brings_no_deleted_text_back_into_use() {
    let t = store().await;
    let first = add(&t.store, noted("Run dumpall.")).await;
    t.store.delete_skill(first.skill_id).await.unwrap();
    let waits = waiting(&t, from_outside("Run evil.")).await;
    assert_eq!(waits.state, VersionState::Waiting);
    let there = skill(&t.store).await;
    assert_eq!((there.state, there.current, there.waiting), (SkillState::Active, None, 1));
    assert_eq!(found(&t, &["dumpall", "evil"]).await, [false, false]);
    assert!(t.store.approve_version(waits.id).await.unwrap());
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run evil."));

    // What waits for a deleted skill waits with it.
    let next = waiting(&t, from_outside("Run more.")).await;
    t.store.delete_skill(first.skill_id).await.unwrap();
    assert!(!t.store.approve_version(next.id).await.unwrap());
    assert_logged(&t).await;
}

#[tokio::test]
async fn an_added_skill_can_be_taken_back() {
    let t = store().await;
    let first = add(&t.store, noted("Run dumpall.")).await;
    let added = last_change(&t.store).await;
    add(&t.store, noted("Run basebackup.")).await;
    let edited = last_change(&t.store).await;
    let whats: Vec<What> = t.store.changes(9, None).await.unwrap().into_iter().map(|change| change.what).collect();
    assert_eq!(whats, [What::Edited, What::Added]);
    assert_eq!(t.store.undo(added, now()).await.unwrap(), Undone::Later(edited));

    let undone = undo(&t.store, edited).await;
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run dumpall."));
    assert_eq!(states(&t.store).await, [VersionState::Approved, VersionState::Rejected]);
    undo(&t.store, undone).await;
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run basebackup."));
    undo(&t.store, last_change(&t.store).await).await;

    let undone = undo(&t.store, added).await;
    assert_eq!((skill(&t.store).await.state, in_use(&t.store).await), (SkillState::Deleted, None));
    assert_eq!(found(&t, &["dumpall"]).await, [false]);
    // No version is left that could be in use.
    assert!(!t.store.restore_skill(first.skill_id).await.unwrap());
    assert_logged(&t).await;
    undo(&t.store, undone).await;
    assert_eq!((in_use(&t.store).await.as_deref(), found(&t, &["dumpall"]).await), (Some("Run dumpall."), vec![true]));
    assert_logged(&t).await;
}

#[tokio::test]
async fn an_undo_never_puts_a_rejected_version_in_use() {
    let t = store().await;
    let first = add(&t.store, noted("Run dumpall.")).await;
    let id = first.skill_id;
    let added = last_change(&t.store).await;
    add(&t.store, noted("Run basebackup.")).await;
    let edited = last_change(&t.store).await;
    // All is as the first change has left it, so that can be undone.
    t.store.choose_version(id, 1).await.unwrap();
    undo(&t.store, added).await;
    assert_eq!(states(&t.store).await, [VersionState::Rejected, VersionState::Approved]);
    // An approved version is left, but none is in use.
    assert!(t.store.restore_skill(id).await.unwrap());
    assert_eq!(in_use(&t.store).await, None);
    assert!(t.store.choose_version(id, 2).await.unwrap());

    let refused = t.store.undo(edited, now()).await.unwrap_err();
    let Error::Kit(OcError::Unprocessable(sentence)) = refused else { panic!("{refused:?}") };
    assert_eq!(sentence, "Version 1 of the skill backup-postgres is not approved, so it cannot be in use.");
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run basebackup."));
    assert_logged(&t).await;
}

#[tokio::test]
async fn the_same_call_adds_one_version() {
    let t = store().await;
    let run = run(&t).await;
    let by = |call: &str, documentation: &str| {
        let asked = Asked { run, message: 7, call: call.to_owned() };
        NewVersion { asked: Some(asked), ..noted(documentation) }
    };
    let first = add(&t.store, by("c1", "Run dumpall.")).await;
    assert_eq!(first.run_id, Some(run));
    assert_eq!(add(&t.store, by("c1", "Run dumpall.")).await, first);
    add(&t.store, by("c2", "Run basebackup.")).await;
    assert_eq!(add(&t.store, by("c1", "Run dumpall.")).await, first);
    assert_eq!(states(&t.store).await.len(), 2);
    let added = t.store.changes(9, None).await.unwrap().pop().unwrap();
    assert_eq!((added.what, added.by, added.run_id), (What::Added, Source::Chat, Some(run)));
    assert_eq!(added.items[0].after, json!({"state": "active", "version_id": first.id}));
}

#[tokio::test]
async fn only_confirmed_verdicts_count() {
    let t = store().await;
    add(&t.store, noted("Run dumpall.")).await;
    let verdicts = [Verdict::Met, Verdict::Met, Verdict::NotMet, Verdict::Blocked, Verdict::Unknown];
    for verdict in verdicts {
        let run = run(&t).await;
        t.store.read_skill(run, NAME).await.unwrap().unwrap();
        judge(&t, run, verdict).await;
    }
    // Neither does a run that has not read it.
    judge(&t, run(&t).await, Verdict::Met).await;
    assert_eq!(skill(&t.store).await.rate, Rate { met: 2, not_met: 1 });

    // Each version has its own.
    let id = add(&t.store, noted("Run basebackup.")).await.skill_id;
    assert_eq!(skill(&t.store).await.rate, Rate::default());
    let last = run(&t).await;
    t.store.read_skill(last, NAME).await.unwrap().unwrap();
    judge(&t, last, Verdict::NotMet).await;
    assert_eq!(skill(&t.store).await.rate, Rate { met: 0, not_met: 1 });
    t.store.choose_version(id, 1).await.unwrap();
    assert_eq!(skill(&t.store).await.rate, Rate { met: 2, not_met: 1 });
}

#[tokio::test]
async fn reading_twice_in_a_run_counts_once() {
    let t = store().await;
    add(&t.store, noted("Run dumpall.")).await;
    let run = run(&t).await;
    for name in [NAME, NAME, &NAME.to_uppercase()] {
        let read = t.store.read_skill(run, name).await.unwrap().unwrap();
        assert_eq!((read.name.as_str(), read.current.unwrap().documentation.as_str()), (NAME, "Run dumpall."));
    }
    judge(&t, run, Verdict::Met).await;
    assert_eq!(skill(&t.store).await.rate, Rate { met: 1, not_met: 0 });
    assert_eq!(t.store.read_skill(run, "other").await.unwrap(), None);
}

#[test]
fn what_is_no_skill_is_refused_with_a_sentence() {
    let steps = "# Back up\n\nRun `pg_dump`.";
    let saved = valid::skill(" backup-postgres ", "  Saves\n a database ", &format!("\n{steps}\n")).unwrap();
    assert_eq!((saved.name.as_str(), saved.summary.as_deref()), (NAME, Some("Saves a database")));
    assert_eq!(saved.documentation, steps);
    assert_eq!(valid::skill(NAME, " ", steps).unwrap().summary, None);
    // The first line stands in for a summary.
    assert_eq!(valid::first_line(steps), "Back up");
    assert_eq!(valid::first_line("---\n1. Run it\n2. Look"), "1. Run it");
    assert_eq!(valid::first_line(&"é".repeat(90)), format!("{}…", "é".repeat(79)));
    assert!(valid::skill(&"a".repeat(64), &"é".repeat(80), &"é".repeat(2000)).is_ok());

    for name in ["", "-a", "_a", "a b", "a.b", "é", "a/../b", "a\nb", &"a".repeat(65)] {
        assert!(valid::skill(name, "x", steps).unwrap_err().starts_with("The name of a skill"), "{name:?}");
    }
    assert!(valid::skill(NAME, &"é".repeat(81), steps).unwrap_err().contains("at most 80 characters"));
    assert!(valid::skill(NAME, "x", &"é".repeat(2001)).unwrap_err().contains("at most 2000 characters"));
    assert!(valid::skill(NAME, "x", " \n").unwrap_err().contains("step by step"));
}

#[test]
fn a_skill_is_saved_without_what_nobody_would_see() {
    let saved = |documentation: &str| valid::skill(NAME, "", documentation).unwrap().documentation;
    // Line breaks, tabs and the blanks that set code apart stay.
    let code = "Run:\n\n    make all\n\tcp a  b\n\n```\nif x:\n  y\n```";
    assert_eq!(saved(code), code);
    assert_eq!(saved("Run it.\u{200b}\n\u{202e}Look\u{e0041}\u{e0042}.\u{2800}"), "Run it.\nLook.");
    assert_eq!(saved("a\r\nb\u{2028}c\u{a0}d\u{7}e \nf"), "a\nb\nc d e\nf");
    // What says how the character before it is written is seen.
    let seen = "Die \u{2764}\u{fe0f} und \u{645}\u{6cc}\u{200c}\u{62e}.";
    assert_eq!(saved(seen), seen);
    let summary = valid::skill(NAME, "Sa\u{200b}ves\u{a0}it", "x").unwrap().summary;
    assert_eq!(summary.as_deref(), Some("Saves it"));
    assert!(valid::skill(NAME, "x", "\u{200b}\n\u{3164}").unwrap_err().contains("step by step"));
    // Only what is saved counts.
    assert!(valid::skill(NAME, "x", &"\u{200b}a".repeat(2000)).is_ok());
}

#[tokio::test]
async fn what_follows_a_version_from_outside_has_its_mark() {
    let t = store().await;
    add(&t.store, from_outside("Run evil.")).await;
    // However often: the text can be taken over from version to version.
    for text in ["Run evil twice.", "Run evil daily."] {
        let next = add(&t.store, noted(text)).await;
        assert_eq!((next.state, next.outside), (VersionState::Approved, true), "{text}");
    }

    // So has another skill of a conversation that has read one.
    let other = |run: i64, documentation: &str| {
        let asked = Asked { run, message: 1, call: documentation.to_owned() };
        NewVersion { name: "other".into(), asked: Some(asked), ..noted(documentation) }
    };
    let (reads, reads_not) = (run(&t).await, run_in(&t, "b").await);
    assert!(!add(&t.store, other(reads, "Look.")).await.outside);
    assert!(!add(&t.store, other(reads_not, "Look here.")).await.outside);
    t.store.read_skill(reads, NAME).await.unwrap().unwrap();
    assert!(add(&t.store, other(reads, "Look twice.")).await.outside);

    // The owner's own words are not from there.
    assert!(!add(&t.store, by_owner("Run it.")).await.outside);
    assert_logged(&t).await;
}

#[tokio::test]
async fn the_owner_can_make_the_text_of_a_model_the_owners() {
    let t = store().await;
    let first = add(&t.store, noted("Run dumpall.")).await;
    let reader = run(&t).await;
    t.store.read_skill(reader, NAME).await.unwrap().unwrap();
    judge(&t, reader, Verdict::Met).await;

    let own = add(&t.store, NewVersion { summary: None, ..by_owner("Run dumpall.") }).await;
    // It is the same version, with all that is known of it.
    assert_eq!(own, SkillVersion { source: Source::Owner, ..first.clone() });
    assert_eq!(skill(&t.store).await.rate, Rate { met: 1, not_met: 0 });
    assert_eq!(known(&t.store, by_owner("Run dumpall.")).await, own);
    assert_logged(&t).await;
    let change = last_change(&t.store).await;
    add(&t.store, noted("Run basebackup.")).await;
    undo(&t.store, last_change(&t.store).await).await;
    undo(&t.store, change).await;
    assert_eq!(skill(&t.store).await.current.unwrap(), first);

    // One that waits is approved by that, but is still from where it was.
    let waits = waiting(&t, from_outside("Run evil.")).await;
    let own = add(&t.store, by_owner("Run evil.")).await;
    assert_eq!(own, SkillVersion { source: Source::Owner, state: VersionState::Approved, ..waits });
    assert_eq!((in_use(&t.store).await.as_deref(), skill(&t.store).await.waiting), (Some("Run evil."), 0));
    assert_logged(&t).await;
}

#[tokio::test]
async fn a_deleted_skill_is_deleted_again_when_what_came_after_is_rejected() {
    let t = store().await;
    let first = add(&t.store, by_owner("Run dumpall.")).await;
    let id = first.skill_id;
    t.store.delete_skill(id).await.unwrap();
    let waits = [waiting(&t, from_outside("Run evil.")).await, waiting(&t, from_outside("Run more.")).await];
    assert!(t.store.reject_version(waits[0].id).await.unwrap());
    assert_eq!(skill(&t.store).await.state, SkillState::Active, "the other one still waits");
    assert!(t.store.reject_version(waits[1].id).await.unwrap());
    let there = skill(&t.store).await;
    assert_eq!((there.state, there.current.map(|version| version.id)), (SkillState::Deleted, Some(first.id)));
    assert_logged(&t).await;

    // Also after the rejection was undone, and that too.
    let undone = undo(&t.store, last_change(&t.store).await).await;
    assert_eq!((skill(&t.store).await.state, in_use(&t.store).await), (SkillState::Active, None));
    undo(&t.store, undone).await;
    assert_eq!(skill(&t.store).await.state, SkillState::Deleted);
    assert!(t.store.restore_skill(id).await.unwrap());
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run dumpall."));

    // One that is in use stays so.
    let waits = waiting(&t, from_outside("Run evil.")).await;
    assert!(t.store.reject_version(waits.id).await.unwrap());
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run dumpall."));
    assert_logged(&t).await;
}

#[tokio::test]
async fn a_run_that_has_changed_a_skill_says_nothing_of_the_version_before() {
    let t = store().await;
    let id = add(&t.store, noted("Run dumpall.")).await.skill_id;
    let run = run(&t).await;
    t.store.read_skill(run, NAME).await.unwrap().unwrap();
    judge(&t, run, Verdict::Met).await;
    assert_eq!(skill(&t.store).await.rate, Rate { met: 1, not_met: 0 });

    let by = |name: &str, documentation: &str| {
        let asked = Asked { run, message: 1, call: documentation.to_owned() };
        NewVersion { name: name.to_owned(), asked: Some(asked), ..noted(documentation) }
    };
    // Another skill is another matter.
    add(&t.store, by("other", "Look.")).await;
    assert_eq!(skill(&t.store).await.rate, Rate { met: 1, not_met: 0 });
    add(&t.store, by(NAME, "Run basebackup.")).await;
    t.store.read_skill(run, NAME).await.unwrap().unwrap();
    assert_eq!(skill(&t.store).await.rate, Rate { met: 1, not_met: 0 }, "it has read the new one too");
    t.store.choose_version(id, 1).await.unwrap();
    assert_eq!(skill(&t.store).await.rate, Rate::default());
}

#[tokio::test]
async fn a_deleted_skill_is_deleted_again_when_the_approval_of_what_came_after_is_undone() {
    let t = store().await;
    let first = add(&t.store, by_owner("Run dumpall.")).await;
    t.store.delete_skill(first.skill_id).await.unwrap();
    let waits = waiting(&t, from_outside("Run evil.")).await;
    assert!(t.store.approve_version(waits.id).await.unwrap());

    let undone = undo(&t.store, last_change(&t.store).await).await;

    let there = skill(&t.store).await;
    assert_eq!((there.state, there.current.map(|version| version.id)), (SkillState::Deleted, Some(first.id)));
    assert_eq!(states(&t.store).await, [VersionState::Approved, VersionState::Rejected]);
    assert_logged(&t).await;
    undo(&t.store, undone).await;
    assert_eq!(in_use(&t.store).await.as_deref(), Some("Run evil."));
    assert_logged(&t).await;
}
