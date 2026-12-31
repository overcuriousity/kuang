//! Makes one of two memories that say nearly the same: each new one is compared once with the one that is nearest to it by
//! its meaning, and a judge says how the two relate. Without an answer both stay.
//!
//! Nothing is looked for in the texts to refuse a merge: both originals are kept, and each merge can be undone.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::checks::{Asked, Decider, Matter};
use crate::error::Error;
use crate::llm::Pool;
use crate::memory::asking::{Answer, Asker, Failure, LONGEST, NO_ANSWER, Question, is_an_example};
use crate::memory::embed::Embedder;
use crate::memory::librarian::{Did, Job, Planned};
use crate::memory::search::similarity;
use crate::memory::valid;
use crate::store::Store;
use crate::store::index::Indexed;
use crate::store::memories::{Beside, JudgedPair, Memory, MemoryState, Relation};
use crate::tools::path::{readable, without_marks};
use crate::tools::redact::Redactor;

/// Of a merged text, unless one of the two was longer.
const MOST_CHARS: usize = 300;
/// For the longest memory that there can be.
const MAX_TOKENS: u32 = 2048;
const END: &str = "Write one sentence for both. Answer with JSON only.";
const TOO_LONG: &str = "Two memories do not fit the model. Check context_size of its backend.";

const FIRST_SAYS_ALL: &str = "first_says_all";
const SECOND_SAYS_ALL: &str = "second_says_all";
const BOTH_NEEDED: &str = "both_needed";

pub struct MergeParts {
    pub store: Store,
    pub embedder: Arc<Embedder>,
    pub backends: Pool,
    /// Asks the decision model first, if there is one, and then the same backends.
    pub decider: Arc<Decider>,
    /// The whole system prompt for the one sentence that takes the place of two.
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
    /// The owner has undone it when they were merged before.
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
        let (first, second) = if newer.stated && !older.stated { (newer, older) } else { (older, newer) };
        Ok(Some(Step::Ask(Box::new(Pair { first, second, beside, tried }))))
    }

    async fn ask(&self, pair: Box<Pair>, now: OffsetDateTime) -> Result<(), Error> {
        let started = Instant::now();
        let MergeParts { store, backends, decider, redactor, .. } = &self.parts;
        let Pair { first, second, beside, tried } = *pair;
        // As JSON, so that no text can end its quotation.
        let [one, other] = [&first, &second].map(|memory| json!(readable(&redactor.clean_hidden(&memory.content))));
        // The mark of what is from outside is with the memory, so what looks like one in its text is none.
        let facts = without_marks(&format!("First: {one}\nSecond: {other}"));
        let asker = Asker { backends: Cow::Borrowed(backends), redactor, too_long: TOO_LONG };
        // Before the texts, because these may end the server, and then nobody could say whose fault it was.
        if tried {
            asker.is_there().await?;
        }
        let asked = [Asked { matter: Matter::Relation, about: "" }];
        let Some(decided) = decider.ask(&facts, &asked, LONGEST).await.pop().flatten() else {
            if !tried {
                // Before the next request, which this can end in: then it is known that these texts have failed.
                store.fail_comparison(beside, false, None, now + started.elapsed()).await?;
                asker.is_there().await?;
            }
            return self.give_up(beside, NO_ANSWER, None, now + started.elapsed()).await;
        };
        let judged = decider.judged(decided);
        let pair = (first.id, second.id);
        let relation = match judged.decided.answer.as_str() {
            FIRST_SAYS_ALL => Relation::FirstSaysAll,
            SECOND_SAYS_ALL => Relation::SecondSaysAll,
            BOTH_NEEDED => match self.sentence(&asker, facts, [&first, &second]).await? {
                Ok(text) => text.map_or(Relation::Different, Relation::BothNeeded),
                Err(failure) => {
                    let judged = Some((&judged, pair));
                    if !tried {
                        store.fail_comparison(beside, false, judged, now + started.elapsed()).await?;
                        if !asker.is_about_the_text(&failure.error).await {
                            return Err(Error::Endpoint(failure.sentence));
                        }
                    }
                    return self.give_up(beside, &failure.sentence, judged, now + started.elapsed()).await;
                }
            },
            _ => Relation::Different,
        };
        let is_merged = store.merge(first.id, second.id, &relation, Some(&judged), &beside.compared(), now).await?;
        if !is_merged {
            store.set_compared(beside, Some((&judged, pair)), now).await?;
        }
        let (first, second) = pair;
        tracing::info!(first, second, answer = judged.decided.answer, is_merged, "two memories were compared");
        Ok(())
    }

    /// One for both, which only a language model can write. Nothing if it wrote none that is fit to take their place.
    async fn sentence(
        &self,
        asker: &Asker<'_>,
        facts: String,
        both: [&Memory; 2],
    ) -> Result<Result<Option<String>, Failure>, Error> {
        let MergeParts { backends, prompt, redactor, .. } = &self.parts;
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        // The caller has made sure that the model is there.
        let asked =
            Question { system: prompt, text: format!("{facts}\n\n{END}"), schema: &schema, max_tokens, tried: false };
        let Answer { object, backend, usage } = match asker.ask(asked).await? {
            Ok(answer) => answer,
            Err(failure) => return Ok(Err(failure)),
        };
        let (input, output) = (usage.input, usage.output);
        tracing::debug!(backend, input, output, "a sentence for two memories was asked for");
        let longest = both.map(|memory| memory.content.chars().count()).into_iter().max().unwrap_or_default();
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let text = object.map(|object| redactor.clean_hidden(object["text"].as_str().unwrap_or_default()));
        let text = text.and_then(|text| {
            valid::memory(&text).inspect_err(|why| tracing::debug!(why, "a merged text is not saved")).ok()
        });
        let is_fit = |text: &String| text.chars().count() <= longest.max(MOST_CHARS) && !is_an_example(prompt, text);
        Ok(Ok(text.filter(is_fit)))
    }

    /// That counts, because the model answers to something else.
    async fn give_up(
        &self,
        beside: Beside,
        why: &str,
        judged: Option<JudgedPair<'_>>,
        now: OffsetDateTime,
    ) -> Result<(), Error> {
        tracing::warn!(memory = beside.memory, nearest = beside.nearest, why, "two memories were not compared");
        self.parts.store.fail_comparison(beside, true, judged, now).await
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
            Some(Step::Settled(beside)) => self.parts.store.set_compared(beside, None, now).await?,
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
        "type": "object", "required": ["text"], "additionalProperties": false,
        "properties": {"text": {"type": "string"}},
    })
}
