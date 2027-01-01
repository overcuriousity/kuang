//! Memories, their states, and how each change of them is undone.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod support;

use kuang::Error;
use kuang::checks::{Decided, Matter};
use kuang::store::changes::{Change, Kind, Undone, What};
use kuang::store::decisions::{About, Judged};
use kuang::store::memories::{Added, Asked, Memory, MemoryFilter, MemoryState, NewMemory, Relation, Source};
use kuang::store::{Origin, Store};
use oc_kit::OcError;
use serde_json::{Value, json};
use support::{TestStore, store};
use time::OffsetDateTime;

const TEA: &str = "The user drinks green tea.";

fn now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// As the model saves it in a chat, with nothing from outside in view.
fn noted(content: &str) -> NewMemory {
    NewMemory {
        content: content.to_owned(),
        source: Source::Chat,
        stated: false,
        outside: false,
        quote: None,
        asked: None,
    }
}

fn stated(content: &str) -> NewMemory {
    NewMemory { stated: true, quote: Some(content.to_owned()), ..noted(content) }
}

fn from_outside(content: &str) -> NewMemory {
    NewMemory { outside: true, ..noted(content) }
}

fn harvested(content: &str) -> NewMemory {
    NewMemory { source: Source::Harvest, ..noted(content) }
}

async fn add(store: &Store, memory: NewMemory) -> Memory {
    match store.add_memory(memory, now()).await.unwrap() {
        Added::New(memory) => memory,
        Added::Known(known) => panic!("already there: {known:?}"),
    }
}

/// As in a database from before an update.
async fn waiting(t: &TestStore, memory: NewMemory) -> Memory {
    let memory = add(&t.store, memory).await;
    support::make_waiting(&t.pool, memory.id).await;
    t.store.memory(memory.id).await.unwrap().unwrap()
}

async fn known(store: &Store, memory: NewMemory) -> Memory {
    match store.add_memory(memory, now()).await.unwrap() {
        Added::Known(known) => known,
        Added::New(memory) => panic!("saved again: {memory:?}"),
    }
}

async fn edited(store: &Store, id: i64, content: &str) -> Memory {
    match store.edit_memory(id, content, now()).await.unwrap().unwrap() {
        Added::New(memory) => memory,
        Added::Known(known) => panic!("already there: {known:?}"),
    }
}

async fn state(store: &Store, id: i64) -> MemoryState {
    store.memory(id).await.unwrap().unwrap().state
}

async fn all(store: &Store) -> Vec<Memory> {
    let filter = MemoryFilter { state: None, source: None, before: None, limit: 100 };
    store.memories(&filter).await.unwrap()
}

async fn active(store: &Store) -> Vec<String> {
    let filter = MemoryFilter { state: Some(MemoryState::Active), source: None, before: None, limit: 100 };
    store.memories(&filter).await.unwrap().into_iter().map(|memory| memory.content).collect()
}

async fn changes(store: &Store) -> Vec<Change> {
    store.changes(100, None).await.unwrap()
}

async fn last_change(store: &Store) -> i64 {
    changes(store).await[0].id
}

/// Undoes it and gives the change that this is.
async fn undo(store: &Store, change: i64) -> i64 {
    match store.undo(change, now()).await.unwrap() {
        Undone::Done(change) => change,
        other => panic!("not undone: {other:?}"),
    }
}

fn sentence(refused: Error) -> String {
    match refused {
        Error::Kit(OcError::Unprocessable(sentence)) => sentence,
        other => panic!("{other:?}"),
    }
}

/// Every row is as the last change of it says.
async fn assert_logged(t: &TestStore) {
    let mut seen = Vec::new();
    for change in changes(&t.store).await {
        for changed in change.items {
            if seen.contains(&changed.item) {
                continue;
            }
            seen.push(changed.item);
            let memory = t.store.memory(changed.item).await.unwrap().unwrap();
            let state = serde_json::to_value(memory.state).unwrap();
            let present = json!({"state": state, "stated": memory.stated, "replaced_by": memory.replaced_by});
            assert_eq!(changed.after, present);
        }
    }
    assert_eq!(seen.len(), all(&t.store).await.len(), "a memory without a change");
}

#[tokio::test]
async fn an_added_memory_is_active_at_once_and_keeps_its_mark() {
    let t = store().await;
    let plain = add(&t.store, noted(TEA)).await;
    assert_eq!((plain.state, plain.stated, plain.outside), (MemoryState::Active, false, false));
    let marked = add(&t.store, from_outside("The museum opens at ten.")).await;
    assert_eq!((marked.state, marked.stated, marked.outside), (MemoryState::Active, false, true));
    // The text is the model's, and the quotation shows what the owner has said.
    let quoted = NewMemory {
        outside: true,
        quote: Some("I live near the harbour".into()),
        ..stated("The user lives near the harbour.")
    };
    let quoted = add(&t.store, quoted).await;
    assert_eq!((quoted.state, quoted.stated, quoted.outside), (MemoryState::Active, true, true));
    assert_eq!(quoted.quote.as_deref(), Some("I live near the harbour"));

    assert_eq!(active(&t.store).await, ["The user lives near the harbour.", "The museum opens at ten.", TEA]);
    assert_eq!(t.store.memory(99).await.unwrap(), None);
    assert_logged(&t).await;
}

#[tokio::test]
async fn the_same_fact_is_saved_once() {
    let t = store().await;
    let first = add(&t.store, noted("The user lives in Köln.")).await;
    for again in
        ["The user lives in Köln", "the USER lives in KÖLN.", "  The user\n lives  in Köln .", first.content.as_str()]
    {
        assert_eq!(known(&t.store, noted(again)).await, first, "{again}");
    }
    add(&t.store, noted("The user lives in Köln!")).await;
    add(&t.store, noted("The user lives in Bonn.")).await;
    assert_eq!(all(&t.store).await.len(), 3);
    assert_eq!(changes(&t.store).await.len(), 3);
}

#[tokio::test]
async fn a_stated_duplicate_makes_the_known_one_stated() {
    let t = store().await;
    let first = add(&t.store, noted(TEA)).await;
    let again = known(&t.store, stated("the user drinks green tea")).await;
    let quote = Some("the user drinks green tea".to_owned());
    assert_eq!(again, Memory { stated: true, quote: quote.clone(), ..first.clone() });
    assert_eq!(t.store.memory(first.id).await.unwrap().unwrap(), again);
    assert_eq!(changes(&t.store).await.len(), 2);
    known(&t.store, stated(TEA)).await;
    known(&t.store, noted(TEA)).await;
    assert_eq!(changes(&t.store).await.len(), 2);
    assert_logged(&t).await;

    // The owner has said so all the same.
    undo(&t.store, last_change(&t.store).await).await;
    assert_eq!(t.store.memory(first.id).await.unwrap().unwrap(), Memory { quote, ..first });

    let quoted = NewMemory { quote: Some("I have a cat".into()), ..noted("The user has a cat.") };
    let quoted = add(&t.store, quoted).await;
    let again = known(&t.store, stated("The user has a cat")).await;
    assert_eq!(again, Memory { stated: true, ..quoted });
}

/// A page could decide otherwise which of two facts of the owner stays, by repeating the older one.
#[tokio::test]
async fn what_a_page_says_again_was_not_said_again_by_the_owner() {
    let (leeds, york) = ("The user lives in Leeds.", "The user lives in York.");
    for (is_outside, answer, is_absorbed, stays) in [
        (false, None, false, 0),
        (true, None, false, 1),
        (true, Some("no"), false, 0),
        (false, None, true, 0),
        (true, None, true, 1),
        (true, Some("no"), true, 0),
    ] {
        let t = store().await;
        let at = |days| now() + time::Duration::days(days);
        let mut ids = Vec::new();
        for (content, days) in [(leeds, 0), (york, 2)] {
            let Added::New(memory) = t.store.add_memory(noted(content), at(days)).await.unwrap() else { panic!() };
            ids.push(memory.id);
        }
        let again = if is_absorbed { "The user lives in the city of Leeds." } else { leeds };
        let again = NewMemory { outside: is_outside, ..noted(again) };
        let judged = answer.map(judged);
        let added = t.store.add_judged_memory(again, judged.as_ref(), at(4)).await.unwrap();
        if let Added::New(memory) = added {
            let same = Relation::FirstSaysAll;
            assert!(is_absorbed && t.store.merge(ids[0], memory.id, &same, None, &[], at(5)).await.unwrap());
        }
        assert!(t.store.merge(ids[0], ids[1], &Relation::Contradict, None, &[], at(5)).await.unwrap());
        let active = [state(&t.store, ids[0]).await, state(&t.store, ids[1]).await].map(|of| of == MemoryState::Active);
        assert_eq!(active, [stays == 0, stays == 1], "{is_outside} {answer:?} {is_absorbed}");
    }
}

#[tokio::test]
async fn a_duplicate_from_outside_is_not_saved() {
    let t = store().await;
    let first = add(&t.store, noted(TEA)).await;
    assert_eq!(known(&t.store, from_outside(TEA)).await, first);
    assert_eq!(all(&t.store).await.len(), 1);
}

#[tokio::test]
async fn what_waits_gives_way_to_the_same_text() {
    for source in [Source::Chat, Source::Worker, Source::Harvest, Source::Dream] {
        for outside in [false, true] {
            let t = store().await;
            let waits = waiting(&t, from_outside(TEA)).await;

            let new = add(&t.store, NewMemory { source, outside, ..noted("the user drinks green tea") }).await;

            assert_eq!((new.state, new.outside), (MemoryState::Active, outside));
            let replaced = t.store.memory(waits.id).await.unwrap().unwrap();
            assert_eq!((replaced.state, replaced.replaced_by), (MemoryState::Replaced, Some(new.id)));
            assert_logged(&t).await;

            undo(&t.store, last_change(&t.store).await).await;
            assert_eq!(state(&t.store, new.id).await, MemoryState::Deleted);
            assert_eq!(state(&t.store, waits.id).await, MemoryState::Rejected, "nothing waits again");
        }
    }
}

#[tokio::test]
async fn with_outside_content_in_view_nothing_is_stated_without_a_quotation() {
    let t = store().await;
    let wrong = NewMemory { outside: true, quote: None, ..stated(TEA) };
    assert!(matches!(t.store.add_memory(wrong, now()).await.unwrap_err(), Error::Impossible));
    assert!(all(&t.store).await.is_empty() && changes(&t.store).await.is_empty());
}

fn judged(answer: &str) -> Judged {
    let (answer, judge) = (answer.to_owned(), "small".to_owned());
    Judged {
        decided: Decided { matter: Matter::Planted, answer, judge, probabilities: None },
        wording: "w".into(),
        left_out: false,
    }
}

#[tokio::test]
async fn an_answer_is_saved_with_the_memory_that_it_is_about() {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap().id;
    let run = sqlx::query("INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'chat', 'done', ?)");
    let run = run.bind(thread).bind(now()).execute(&t.pool).await.unwrap().last_insert_rowid();
    let by = |call: &str, content: &str| {
        let asked = Asked { run, message: 7, call: call.to_owned() };
        NewMemory { asked: Some(asked), ..from_outside(content) }
    };
    let saved = async || {
        let sql = "SELECT question, about, item, run_id, answer FROM decisions ORDER BY id";
        sqlx::query_as::<_, (String, String, Option<i64>, Option<i64>, String)>(sql).fetch_all(&t.pool).await.unwrap()
    };
    let row = |item, answer: &str| ("planted".to_owned(), "memory".to_owned(), item, Some(run), answer.to_owned());

    let no = judged("no");
    t.store.add_judged_memory(by("c1", TEA), Some(&no), now()).await.unwrap();
    // The same call again, which has saved it already.
    t.store.add_judged_memory(by("c1", TEA), Some(&no), now()).await.unwrap();
    assert_eq!(saved().await, [row(Some(1), "no")]);
    // The memory says that already, and nothing was saved with the last one.
    t.store.add_judged_memory(by("c2", TEA), Some(&no), now()).await.unwrap();
    t.store.save_decision(&judged("yes"), About::Memory(None), Some(run), now()).await.unwrap();
    assert_eq!(saved().await[1..], [row(Some(1), "no"), row(None, "yes")]);

    // Neither without the other.
    sqlx::query("CREATE TRIGGER refuse BEFORE INSERT ON decisions BEGIN SELECT RAISE(ABORT, 'no'); END")
        .execute(&t.pool)
        .await
        .unwrap();
    t.store.add_judged_memory(by("c3", "The user has a cat."), Some(&no), now()).await.unwrap_err();
    assert_eq!(all(&t.store).await.len(), 1);
}

#[tokio::test]
async fn an_edit_to_what_another_memory_says_leaves_that_one() {
    let t = store().await;
    let old = add(&t.store, noted(TEA)).await;
    let other = add(&t.store, noted("The user drinks coffee.")).await;
    let edit = async |id: i64| match t.store.edit_memory(id, "the user drinks coffee", now()).await.unwrap() {
        Some(Added::Known(known)) => known,
        other => panic!("{other:?}"),
    };
    assert_eq!(edit(old.id).await, Memory { stated: true, ..other.clone() });
    let replaced = t.store.memory(old.id).await.unwrap().unwrap();
    assert_eq!((replaced.state, replaced.replaced_by), (MemoryState::Replaced, Some(other.id)));
    let change = &changes(&t.store).await[0];
    assert_eq!((change.id, change.what, change.by, change.items.len()), (3, What::Edited, Source::Owner, 2));
    assert_logged(&t).await;

    undo(&t.store, change.id).await;
    assert_eq!(t.store.memory(old.id).await.unwrap().unwrap(), old);
    assert_eq!(t.store.memory(other.id).await.unwrap().unwrap(), other);

    // One that waits is replaced too, also by one that is stated already.
    known(&t.store, stated("The user drinks coffee.")).await;
    let waits = waiting(&t, from_outside("The user has a cat.")).await;
    edit(waits.id).await;
    assert_eq!(state(&t.store, waits.id).await, MemoryState::Replaced);
    assert_logged(&t).await;
}

#[tokio::test]
async fn the_same_call_adds_one_memory() {
    let t = store().await;
    let thread = t.store.thread(t.user, Some("a"), Origin::Web).await.unwrap().id;
    let run = sqlx::query("INSERT INTO runs (thread_id, kind, status, created_at) VALUES (?, 'chat', 'done', ?)");
    let run = run.bind(thread).bind(now()).execute(&t.pool).await.unwrap().last_insert_rowid();
    let by = |call: &str, content: &str| {
        let asked = Asked { run, message: 7, call: call.to_owned() };
        NewMemory { asked: Some(asked), ..noted(content) }
    };
    let first = add(&t.store, by("c1", TEA)).await;
    assert_eq!(first.run_id, Some(run));
    assert_eq!(add(&t.store, by("c1", TEA)).await, first);
    assert_eq!(add(&t.store, by("c1", "The user drinks coffee.")).await, first);
    let second = add(&t.store, by("c2", "The user drinks coffee.")).await;
    assert_eq!(known(&t.store, by("c3", TEA)).await, first);

    // Also when the call comes again after the memory was deleted.
    assert!(t.store.delete_memory(second.id).await.unwrap());
    assert_eq!(add(&t.store, by("c2", "The user drinks coffee.")).await.id, second.id);
    assert_eq!(all(&t.store).await.len(), 2);
    let added = changes(&t.store).await.pop().unwrap();
    assert_eq!((added.what, added.by, added.run_id), (What::Added, Source::Chat, Some(run)));
}

#[tokio::test]
async fn an_edit_keeps_the_old_text_and_can_be_undone() {
    let t = store().await;
    let old = add(&t.store, noted(TEA)).await;
    let new = edited(&t.store, old.id, "The user drinks black tea.").await;
    let kept = t.store.memory(old.id).await.unwrap().unwrap();
    let expected = Memory { state: MemoryState::Replaced, replaced_by: Some(new.id), ..old.clone() };
    assert_eq!(kept, expected);
    assert_eq!(active(&t.store).await, ["The user drinks black tea."]);
    assert_logged(&t).await;

    let change = &changes(&t.store).await[0];
    assert_eq!((change.what, change.by), (What::Edited, Source::Owner));
    let before: Vec<(Kind, i64, Option<Value>)> =
        change.items.iter().map(|changed| (changed.kind, changed.item, changed.before.clone())).collect();
    let was = json!({"state": "active", "stated": false, "replaced_by": null});
    assert_eq!(before, [(Kind::Memory, old.id, Some(was)), (Kind::Memory, new.id, None)]);

    undo(&t.store, change.id).await;
    assert_eq!(t.store.memory(old.id).await.unwrap().unwrap(), old);
    assert_eq!(state(&t.store, new.id).await, MemoryState::Deleted);
    assert_logged(&t).await;
}

#[tokio::test]
async fn an_edit_by_the_owner_is_stated() {
    let t = store().await;
    let waits = waiting(&t, from_outside(TEA)).await;
    let new = edited(&t.store, waits.id, "The user drinks black tea.").await;
    assert_eq!((new.state, new.source, new.stated, new.outside), (MemoryState::Active, Source::Owner, true, false));
    // Only what is there can be edited.
    assert!(t.store.edit_memory(waits.id, "The user drinks coffee.", now()).await.unwrap().is_none());
    assert!(t.store.edit_memory(99, "The user drinks coffee.", now()).await.unwrap().is_none());

    // The same words but for their case are a correction.
    let cased = edited(&t.store, new.id, "The user drinks Black Tea").await;
    assert_eq!(cased.content, "The user drinks Black Tea");

    // Sending the text as it is says that it is right.
    let unsure = add(&t.store, noted("The user has a cat.")).await;
    let Some(Added::Known(sure)) = t.store.edit_memory(unsure.id, "The user has a cat.", now()).await.unwrap() else {
        panic!("saved again")
    };
    assert_eq!(sure, Memory { stated: true, ..unsure });
    let waits = waiting(&t, from_outside("The user has a dog.")).await;
    let sure = edited(&t.store, waits.id, "The user has a dog.").await;
    assert_eq!((sure.state, state(&t.store, waits.id).await), (MemoryState::Active, MemoryState::Replaced));
    assert_logged(&t).await;
}

#[tokio::test]
async fn undoing_twice_brings_the_change_back() {
    let t = store().await;
    let old = add(&t.store, noted(TEA)).await;
    let added = last_change(&t.store).await;
    let new = edited(&t.store, old.id, "The user drinks black tea.").await;
    let edit = last_change(&t.store).await;
    let back = undo(&t.store, edit).await;
    assert_eq!(t.store.undo(edit, now()).await.unwrap(), Undone::NotUndoable);
    let again = undo(&t.store, back).await;
    assert_eq!(state(&t.store, old.id).await, MemoryState::Replaced);
    assert_eq!(t.store.memory(new.id).await.unwrap().unwrap(), new);

    // The edit counts again, and what made it count is what can be undone.
    assert_eq!(t.store.undo(edit, now()).await.unwrap(), Undone::Later(again));
    assert_eq!(t.store.undo(back, now()).await.unwrap(), Undone::NotUndoable);
    undo(&t.store, again).await;
    assert_eq!(t.store.undo(edit, now()).await.unwrap(), Undone::NotUndoable);
    undo(&t.store, added).await;
    assert_eq!(active(&t.store).await, [""; 0]);
    assert_logged(&t).await;

    let log = changes(&t.store).await;
    let find = |id: i64| log.iter().find(|change| change.id == id).unwrap();
    assert_eq!((find(back).what, find(back).undoes, find(back).undone_by), (What::Undone, Some(edit), Some(again)));
    assert_eq!((find(edit).undoes, find(edit).undone_by), (None, Some(back)));
    assert_eq!(t.store.undo(99, now()).await.unwrap(), Undone::NotUndoable);
}

#[tokio::test]
async fn an_undo_after_a_later_change_names_that_change() {
    let t = store().await;
    let first = add(&t.store, noted(TEA)).await;
    let added = last_change(&t.store).await;
    let second = edited(&t.store, first.id, "The user drinks black tea.").await;
    let edit = last_change(&t.store).await;
    assert!(t.store.delete_memory(second.id).await.unwrap());
    let deleted = last_change(&t.store).await;
    let before = all(&t.store).await;

    assert_eq!(t.store.undo(added, now()).await.unwrap(), Undone::Later(edit));
    assert_eq!(t.store.undo(edit, now()).await.unwrap(), Undone::Later(deleted));
    assert_eq!(all(&t.store).await, before);
    assert_eq!(last_change(&t.store).await, deleted, "a refused undo is no change");
    for change in [deleted, edit, added] {
        undo(&t.store, change).await;
    }
    assert_eq!(state(&t.store, first.id).await, MemoryState::Deleted);
    assert_logged(&t).await;
}

#[tokio::test]
async fn a_rejected_memory_can_be_restored() {
    let t = store().await;
    let waits = waiting(&t, from_outside(TEA)).await;
    assert!(!t.store.restore_memory(waits.id).await.unwrap());
    assert!(!t.store.delete_memory(waits.id).await.unwrap());
    support::reject_waiting(&t.pool, "memory", waits.id).await;
    assert_eq!(state(&t.store, waits.id).await, MemoryState::Rejected);

    // The rejection is undone in the same way.
    let rejection = last_change(&t.store).await;
    let in_use = Memory { state: MemoryState::Active, ..waits.clone() };
    let undone = undo(&t.store, rejection).await;
    assert_eq!(t.store.memory(waits.id).await.unwrap().unwrap(), in_use);
    undo(&t.store, undone).await;
    assert_eq!(state(&t.store, waits.id).await, MemoryState::Rejected);
    assert!(t.store.restore_memory(waits.id).await.unwrap());
    assert_eq!(t.store.memory(waits.id).await.unwrap().unwrap(), in_use);
    assert_eq!(changes(&t.store).await[0].what, What::Restored);
    assert_logged(&t).await;

    let used = add(&t.store, noted("The user has a cat.")).await;
    assert!(t.store.delete_memory(used.id).await.unwrap());
    assert!(t.store.restore_memory(used.id).await.unwrap());
    assert_eq!(t.store.memory(used.id).await.unwrap().unwrap(), used);
    assert!(!t.store.restore_memory(99).await.unwrap());

    // Also one that undoing took away before anybody had decided about it.
    let other = waiting(&t, from_outside("The user has a dog.")).await;
    undo(&t.store, last_change(&t.store).await).await;
    assert_eq!(state(&t.store, other.id).await, MemoryState::Deleted);
    assert!(t.store.restore_memory(other.id).await.unwrap());
    assert_eq!(state(&t.store, other.id).await, MemoryState::Active);
    assert_logged(&t).await;
}

#[tokio::test]
async fn nothing_brings_a_fact_back_that_was_saved_again_since() {
    let t = store().await;
    let old = add(&t.store, noted(TEA)).await;
    assert!(t.store.delete_memory(old.id).await.unwrap());
    let deleted = last_change(&t.store).await;
    let new = add(&t.store, noted("The user drinks green tea")).await;
    let before = (all(&t.store).await, last_change(&t.store).await);

    let expected = format!("Memory {} says that already.", new.id);
    assert_eq!(sentence(t.store.restore_memory(old.id).await.unwrap_err()), expected);
    assert_eq!(sentence(t.store.undo(deleted, now()).await.unwrap_err()), expected);
    assert_eq!((all(&t.store).await, last_change(&t.store).await), before);
    assert!(t.store.delete_memory(new.id).await.unwrap());
    undo(&t.store, deleted).await;
    assert_eq!(state(&t.store, old.id).await, MemoryState::Active);
}

#[tokio::test]
async fn a_harvest_does_not_bring_back_what_the_owner_deleted() {
    let t = store().await;
    let deleted = add(&t.store, noted(TEA)).await;
    assert!(t.store.delete_memory(deleted.id).await.unwrap());
    let rejected = waiting(&t, from_outside("The user has a cat.")).await;
    support::reject_waiting(&t.pool, "memory", rejected.id).await;
    let edited_away = add(&t.store, noted("The user lives in Bonn.")).await;
    edited(&t.store, edited_away.id, "The user lives in Köln.").await;
    let before = all(&t.store).await;

    for source in [Source::Harvest, Source::Dream] {
        for gone in [&deleted, &rejected, &edited_away] {
            let again = NewMemory { source, stated: true, ..harvested(&gone.content) };
            assert_eq!(known(&t.store, again).await.id, gone.id);
        }
    }
    assert_eq!(all(&t.store).await, before);
    // The owner may have asked for it.
    let again = add(&t.store, noted(TEA)).await;
    assert_eq!(known(&t.store, harvested(TEA)).await, again);
    add(&t.store, harvested("The user has two bicycles.")).await;
}

#[tokio::test]
async fn undoing_an_approval_of_the_owner_leaves_nothing_waiting() {
    let t = store().await;
    let waits = waiting(&t, from_outside(TEA)).await;
    support::approve_waiting(&t.store, &t.pool).await;
    let approved = t.store.memory(waits.id).await.unwrap().unwrap();
    assert_eq!(approved, Memory { state: MemoryState::Active, ..waits });
    let approval = last_change(&t.store).await;

    let undone = undo(&t.store, approval).await;
    assert_eq!(state(&t.store, approved.id).await, MemoryState::Rejected);
    // Nor is anything in the way of undoing that it was saved.
    let added = changes(&t.store).await.last().unwrap().id;
    assert_eq!(t.store.later_changes(&[added]).await.unwrap(), [].into());
    undo(&t.store, undone).await;
    assert_eq!(state(&t.store, approved.id).await, MemoryState::Active);
    undo(&t.store, last_change(&t.store).await).await;
    undo(&t.store, added).await;
    assert_eq!(state(&t.store, approved.id).await, MemoryState::Deleted);
    assert_logged(&t).await;
}

#[tokio::test]
async fn memories_and_changes_are_listed_in_parts_the_newest_first() {
    let t = store().await;
    for number in 0..5 {
        add(&t.store, noted(&format!("The user has {number} bicycles."))).await;
    }
    let harvest = add(&t.store, harvested("The user has a cat.")).await;
    let filter = |source, before, limit| MemoryFilter { state: Some(MemoryState::Active), source, before, limit };
    let ids = |memories: Vec<Memory>| memories.into_iter().map(|memory| memory.id).collect::<Vec<_>>();
    assert_eq!(ids(t.store.memories(&filter(None, None, 2)).await.unwrap()), [6, 5]);
    assert_eq!(ids(t.store.memories(&filter(None, Some(5), 2)).await.unwrap()), [4, 3]);
    assert_eq!(ids(t.store.memories(&filter(Some(Source::Harvest), None, 9)).await.unwrap()), [harvest.id]);
    let numbers = |changes: Vec<Change>| changes.into_iter().map(|change| change.id).collect::<Vec<_>>();
    assert_eq!(numbers(t.store.changes(2, None).await.unwrap()), [6, 5]);
    assert_eq!(numbers(t.store.changes(2, Some(5)).await.unwrap()), [4, 3]);
}
