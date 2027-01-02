//! What of all memories is near to each other and was never asked about: at night a judge says how the two relate, as
//! `merge.rs` asks about each new memory and the nearest one. Without vectors, words say what is near.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use oc_kit::OcError;
use time::OffsetDateTime;
use tokio::sync::Mutex;

use super::alike::Aim;
use super::embed::Embedder;
use super::merge::{Compared, Comparing, in_order};
use super::search::similarity;
use crate::checks::{Decider, Matter};
use crate::error::Error;
use crate::llm::Pool;
use crate::store::Store;
use crate::store::index::Indexed;
use crate::store::memories::MemoryState;
use crate::tools::redact::Redactor;

/// How many pairs are asked about in one night. A small model takes up to a minute for each.
const MOST_PAIRS: usize = 50;
/// After so many without an answer in a row the judge is away, and the others wait for another night.
const MOST_UNANSWERED: usize = 3;

pub struct PairParts {
    pub store: Store,
    /// Nothing if none is configured.
    pub embedder: Option<Arc<Embedder>>,
    pub backends: Pool,
    pub decider: Arc<Decider>,
    /// As for `Merges`.
    pub prompt: String,
    pub redactor: Redactor,
}

/// By their numbers, the lower one first.
type Pair = (i64, i64);

pub struct Pairs {
    parts: PairParts,
    /// What is still to be asked about in this night, the nearest first.
    found: Mutex<Option<Found>>,
}

struct Found {
    night: String,
    left: VecDeque<Pair>,
    /// How many of the last ones nobody has answered about.
    unanswered: usize,
    /// One of those before is to be asked about again in another night.
    waits: bool,
}

/// What became of the next pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Went {
    Asked,
    /// Nobody has answered about it, so it is asked about in another night. There can be more.
    Unanswered,
    /// There is none.
    Over,
    /// There is one, but not for this night: enough were asked about, or no judge is there who can say it.
    Waits,
}

impl Pairs {
    pub fn new(parts: PairParts) -> Self {
        Self { parts, found: Mutex::default() }
    }

    /// Before a night that is done from its beginning once more.
    pub(crate) async fn begin_again(&self) {
        *self.found.lock().await = None;
    }

    /// Asks about the next pair of this night.
    pub(crate) async fn next(&self, night: &str, now: OffsetDateTime) -> Result<Went, Error> {
        let PairParts { store, backends, decider, prompt, redactor, .. } = &self.parts;
        let mut found = self.found.lock().await;
        if !matches!(&*found, Some(Found { night: of, .. }) if of == night) {
            let left = self.near(night).await?;
            *found = Some(Found { night: night.to_owned(), left, unanswered: 0, waits: false });
        }
        let Some(Found { left, unanswered, waits, .. }) = &mut *found else { return Ok(Went::Over) };
        while let Some(pair) = left.front().copied() {
            let active =
                async |id| Ok::<_, Error>(store.memory(id).await?.filter(|memory| memory.state == MemoryState::Active));
            let (Some(older), Some(newer)) = (active(pair.0).await?, active(pair.1).await?) else {
                left.pop_front();
                continue;
            };
            // By day, or by the owner, who has undone it.
            if store.were_asked_about(pair.0, pair.1).await? || store.were_merged(pair.0, pair.1).await? {
                left.pop_front();
                continue;
            }
            if store.asked_in_night(night).await? >= MOST_PAIRS || !decider.can_say(Matter::Relation).await {
                *found = None;
                return Ok(Went::Waits);
            }
            let comparing = Comparing { backends, decider, prompt, redactor };
            let has_failed = store.ask_about(pair, night).await?;
            if has_failed {
                comparing.is_there().await?;
            }
            let [first, second] = in_order(older, newer);
            match comparing.compare([&first, &second], has_failed).await? {
                Compared::As(relation, judged) => {
                    let is_merged = store.merge(first.id, second.id, &relation, Some(&judged), &[], now).await?;
                    if !is_merged {
                        store.keep_both((first.id, second.id), &judged, now).await?;
                    }
                    let answer = &judged.decided.answer;
                    tracing::info!(
                        first = first.id,
                        second = second.id,
                        answer,
                        is_merged,
                        "two memories were compared"
                    );
                }
                Compared::Failed { why, judged, error } => {
                    store.suspect_pair(pair).await?;
                    // Only the decision model is good enough then, and it may be away. No other can be asked for it.
                    if judged.is_none() && !decider.has_language_for(Matter::Relation).await {
                        store.leave_unanswered(pair, night).await?;
                        left.pop_front();
                        (*unanswered, *waits) = (*unanswered + 1, true);
                        if *unanswered >= MOST_UNANSWERED {
                            *found = None;
                            return Ok(Went::Waits);
                        }
                        return Ok(Went::Unanswered);
                    }
                    if !has_failed {
                        // These two may be what ends the server of the model, so the others come before them.
                        left.rotate_left(1);
                        comparing.blames_the_text(error.as_ref(), &why).await?;
                        left.rotate_right(1);
                    }
                    store.fail_pair(pair, night).await?;
                    tracing::warn!(first = first.id, second = second.id, why, "two memories were not compared");
                }
            }
            left.pop_front();
            *unanswered = 0;
            return Ok(Went::Asked);
        }
        let went = if *waits { Went::Waits } else { Went::Over };
        // Whoever asks for another night gets what is new by then.
        *found = None;
        Ok(went)
    }

    /// Those that are near and were not asked about, the nearest first, and at the end those with which a model has failed.
    async fn near(&self, night: &str) -> Result<VecDeque<Pair>, Error> {
        let PairParts { store, embedder, .. } = &self.parts;
        let mut asked = store.settled_pairs(night).await?;
        asked.extend(store.dreams_with_sources().await?);
        let failed = store.failed_pairs().await?;
        let work: Box<dyn FnOnce() -> VecDeque<Pair> + Send> = match embedder {
            Some(embedder) => {
                let (vectors, least) =
                    (store.vectors(Indexed::Memory, embedder.model()).await?, embedder.merge_similarity());
                Box::new(move || {
                    near(&vectors, &asked, |one, other| {
                        (one.len() == other.len()).then(|| similarity(one, other)).filter(|near| *near >= least)
                    })
                })
            }
            None => {
                let texts = store.active_memories().await?;
                Box::new(move || {
                    let words: Vec<(i64, Aim)> = texts.iter().map(|(id, text)| (*id, Aim::of(text))).collect();
                    near(&words, &asked, Aim::shared_with)
                })
            }
        };
        // A chat must not wait for it.
        let found = tokio::task::spawn_blocking(work).await;
        let found = found.map_err(|error| OcError::internal(format!("comparing memories has failed: {error}")))?;
        let (last, first): (Vec<Pair>, Vec<Pair>) = found.into_iter().partition(|pair| failed.contains(pair));
        Ok(first.into_iter().chain(last).collect())
    }
}

/// `items` are in the order of their numbers.
fn near<T>(items: &[(i64, T)], asked: &HashSet<Pair>, nearness: impl Fn(&T, &T) -> Option<f32>) -> VecDeque<Pair> {
    let mut found = Vec::new();
    for (place, (one, of_one)) in items.iter().enumerate() {
        for (other, of_other) in &items[place + 1..] {
            if let Some(near) = nearness(of_one, of_other)
                && !asked.contains(&(*one, *other))
            {
                found.push((near, (*one, *other)));
            }
        }
    }
    found.sort_by(|(one, a), (other, b)| other.total_cmp(one).then(a.cmp(b)));
    found.into_iter().map(|(_, pair)| pair).collect()
}
