//! Makes one of two memories that say nearly the same: each new one is compared once with the one that is nearest to it by
//! its meaning, and a model says whether both are needed.
//!
//! Both memories are active, so what is from outside there is what a judge has let through or could not say anything about.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::error::Error;
use crate::llm::Pool;
use crate::memory::asking::{Answer, Asker, NO_ANSWER, Question, is_an_example};
use crate::memory::details::Details;
use crate::memory::embed::Embedder;
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::search::similarity;
use crate::memory::valid;
use crate::store::Store;
use crate::store::index::Indexed;
use crate::store::memories::{Beside, Memory, MemoryState, Relation};
use crate::tools::path::readable;
use crate::tools::redact::Redactor;

/// Of a merged text, unless one of the two was longer.
const MOST_CHARS: usize = 300;
/// For the longest memory that there can be.
const MAX_TOKENS: u32 = 2048;
const END: &str = "How do they relate? Answer with JSON only.";
const TOO_LONG: &str = "Two memories do not fit the model. Check context_size of its backend.";

const FIRST_SAYS_ALL: &str = "first_says_all";
const SECOND_SAYS_ALL: &str = "second_says_all";
const BOTH_NEEDED: &str = "both_needed";
const DIFFERENT: &str = "different";

pub struct MergeParts {
    pub store: Store,
    pub embedder: Arc<Embedder>,
    pub backends: Pool,
    /// The whole system prompt.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Merges {
    parts: MergeParts,
    planned: Planned<Step>,
}

/// What is to be done about the next memory.
enum Step {
    /// Nothing is near enough to it.
    Alone(i64),
    /// The owner has stated both, so no answer would change anything, or has undone it when they were merged before.
    Settled(Beside),
    Ask(Box<Pair>),
}

struct Pair {
    /// The one that the owner has stated, or the older one. It stays when both say the same.
    first: Memory,
    second: Memory,
    beside: Beside,
    tried: bool,
}

impl Merges {
    pub fn new(parts: MergeParts) -> Self {
        Self { parts, planned: Planned::default() }
    }

    async fn step(&self, now: OffsetDateTime) -> Result<Option<Step>, Error> {
        let MergeParts { store, embedder, .. } = &self.parts;
        let Some((memory, tried)) = store.next_to_compare(embedder.model(), now).await? else { return Ok(None) };
        let vectors = store.vectors(Indexed::Memory, embedder.model()).await?;
        let nearest = |of| nearest(of, &vectors, embedder.merge_similarity());
        // It has changed since, and what has changed it wakes the librarian.
        if vectors.iter().all(|(item, _)| *item != memory) {
            return Ok(None);
        }
        let Some(near) = nearest(memory) else { return Ok(Some(Step::Alone(memory))) };
        let beside = Beside { memory, nearest: near, is_mutual: nearest(near) == Some(memory) };
        let active = |found: Option<Memory>| found.filter(|memory| memory.state == MemoryState::Active);
        let (Some(older), Some(newer)) =
            (active(store.memory(memory.min(near)).await?), active(store.memory(memory.max(near)).await?))
        else {
            return Ok(None);
        };
        if store.were_merged(older.id, newer.id).await? {
            return Ok(Some(Step::Settled(beside)));
        }
        Ok(Some(match (older.stated, newer.stated) {
            (true, true) => Step::Settled(beside),
            (false, true) => Step::Ask(Box::new(Pair { first: newer, second: older, beside, tried })),
            _ => Step::Ask(Box::new(Pair { first: older, second: newer, beside, tried })),
        }))
    }

    async fn ask(&self, pair: Box<Pair>, now: OffsetDateTime) -> Result<(), Error> {
        let started = Instant::now();
        let MergeParts { store, backends, prompt, redactor, .. } = &self.parts;
        let Pair { first, second, beside, tried } = *pair;
        // As JSON, so that no text can end its quotation.
        let shown = [&first, &second].map(|memory| readable(&redactor.clean_hidden(&memory.content)));
        let text = format!("First: {}\nSecond: {}\n\n{END}", json!(shown[0]), json!(shown[1]));
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let asker = Asker { backends, redactor, too_long: TOO_LONG };
        let asked = Question { system: prompt, text, schema: &schema, max_tokens, tried };
        let Answer { object, backend, usage } = match asker.ask(asked).await? {
            Ok(answer) => answer,
            Err(failure) => {
                if !tried {
                    store.fail_comparison(beside, false, now + started.elapsed()).await?;
                }
                let counts = tried || asker.is_about_the_text(&failure).await;
                self.give_up(beside, counts, &failure.sentence, now + started.elapsed()).await?;
                return if counts { Ok(()) } else { Err(Error::Endpoint(failure.sentence)) };
            }
        };
        let most_chars = [&first, &second].map(|memory| memory.content.chars().count()).into_iter().max();
        let most_chars = most_chars.unwrap_or_default().max(MOST_CHARS);
        let Some(relation) = object.and_then(|object| self.relation(&object, &shown, most_chars)) else {
            return self.give_up(beside, true, NO_ANSWER, now + started.elapsed()).await;
        };
        let is_merged = store.merge(first.id, second.id, &relation, &beside.compared(), now).await?;
        if !is_merged {
            store.set_compared(beside).await?;
        }
        let (first, second, input, output) = (first.id, second.id, usage.input, usage.output);
        tracing::info!(first, second, is_merged, backend, input, output, "two memories were compared");
        Ok(())
    }

    async fn give_up(&self, beside: Beside, counts: bool, why: &str, now: OffsetDateTime) -> Result<(), Error> {
        tracing::warn!(memory = beside.memory, nearest = beside.nearest, why, "two memories were not compared");
        self.parts.store.fail_comparison(beside, counts, now).await
    }

    /// Nothing if the answer has not the form that was asked for. One by which something would be invented or lost counts
    /// as different, because two memories are better than a wrong one.
    fn relation(&self, object: &Value, shown: &[String; 2], most_chars: usize) -> Option<Relation> {
        let [first, second] = shown.each_ref().map(|text| Details::of(text));
        let or_different = |is_sound: bool, relation| if is_sound { relation } else { Relation::Different };
        Some(match object["relation"].as_str()? {
            FIRST_SAYS_ALL => or_different(first.says_all_of(&second), Relation::FirstSaysAll),
            SECOND_SAYS_ALL => or_different(second.says_all_of(&first), Relation::SecondSaysAll),
            DIFFERENT => Relation::Different,
            BOTH_NEEDED => {
                let text = self.merged(object["text"].as_str()?, most_chars);
                let text = text.filter(|text| Details::of(text).joins([&first, &second]));
                text.map_or(Relation::Different, Relation::BothNeeded)
            }
            _ => return None,
        })
    }

    /// Nothing if the text is not fit to take the place of two memories.
    fn merged(&self, text: &str, most_chars: usize) -> Option<String> {
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let text = valid::memory(&self.parts.redactor.clean_hidden(text));
        let text = text.inspect_err(|why| tracing::debug!(why, "a merged text is not saved")).ok()?;
        (text.chars().count() <= most_chars && !is_an_example(&self.parts.prompt, &text)).then_some(text)
    }
}

impl Job for Merges {
    fn name(&self) -> &'static str {
        "merges"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let step = self.step(now).await?;
        let asks = matches!(step, Some(Step::Ask(_)));
        self.planned.keep(now, step);
        Ok(asks)
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let step = match self.planned.take(now) {
            Some(step) => step,
            None => self.step(now).await?,
        };
        match step {
            None => return Ok(Did::Nothing),
            Some(Step::Alone(memory)) => self.parts.store.set_alone(memory).await?,
            Some(Step::Settled(beside)) => self.parts.store.set_compared(beside).await?,
            Some(Step::Ask(pair)) => self.ask(pair, now).await?,
        }
        Ok(Did::Something)
    }
}

/// The one of the others that is most similar to it, and the older of two that are equally so. Nothing if none is similar
/// enough.
fn nearest(of: i64, vectors: &[(i64, Vec<f32>)], least: f32) -> Option<i64> {
    let (_, own) = vectors.iter().find(|(item, _)| *item == of)?;
    let others = vectors.iter().filter(|(item, vector)| *item != of && vector.len() == own.len());
    let similar = others.map(|(item, vector)| (*item, similarity(own, vector))).filter(|(_, near)| *near >= least);
    let order =
        |(a, near_a): &(i64, f32), (b, near_b): &(i64, f32)| -> Ordering { near_a.total_cmp(near_b).then(b.cmp(a)) };
    similar.max_by(order).map(|(item, _)| item)
}

fn schema() -> Value {
    json!({
        "type": "object", "required": ["relation", "text"], "additionalProperties": false,
        "properties": {
            "relation": {"type": "string", "enum": [FIRST_SAYS_ALL, SECOND_SAYS_ALL, BOTH_NEEDED, DIFFERENT]},
            "text": {"type": "string"},
        },
    })
}
