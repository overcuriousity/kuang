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
use crate::checks::Decider;
use crate::error::Error;
use crate::llm::Pool;
use crate::store::Store;
use crate::store::index::Indexed;
use crate::store::memories::MemoryState;
use crate::tools::redact::Redactor;

/// How many pairs are asked about in one night. A small model takes up to a minute for each.
const MOST_PAIRS: usize = 50;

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
    /// The night, and what is still to be asked about in it, the nearest first.
    found: Mutex<Option<(String, VecDeque<Pair>)>>,
}

impl Pairs {
    pub fn new(parts: PairParts) -> Self {
        Self { parts, found: Mutex::default() }
    }

    /// Asks about the next pair of this night. False if there is none, or if enough were asked about.
    pub(crate) async fn next(&self, night: &str, now: OffsetDateTime) -> Result<bool, Error> {
        let PairParts { store, backends, decider, prompt, redactor, .. } = &self.parts;
        let mut found = self.found.lock().await;
        let room = MOST_PAIRS.saturating_sub(store.asked_in_night(night).await?);
        if !matches!(&*found, Some((of, _)) if of == night) {
            let pairs = if room == 0 { VecDeque::new() } else { self.near().await? };
            *found = Some((night.to_owned(), pairs));
        }
        let Some((_, left)) = &mut *found else { return Ok(false) };
        while let Some(pair) = left.front().copied().filter(|_| room > 0) {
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
            store.ask_about(pair, night).await?;
            let [first, second] = in_order(older, newer);
            let comparing = Comparing { backends, decider, prompt, redactor };
            match comparing.compare([&first, &second]).await? {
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
                Compared::Failed { why, error, .. } => {
                    // These two may be what ends the server of the model, so the others come before them.
                    left.rotate_left(1);
                    comparing.blames_the_text(error.as_ref(), &why).await?;
                    left.pop_back();
                    store.fail_pair(pair).await?;
                    tracing::warn!(first = first.id, second = second.id, why, "two memories were not compared");
                    return Ok(true);
                }
            }
            left.pop_front();
            return Ok(true);
        }
        // Whoever asks for another night gets what is new by then.
        *found = None;
        Ok(false)
    }

    /// Those that are near and were not asked about, the nearest first.
    async fn near(&self) -> Result<VecDeque<Pair>, Error> {
        let PairParts { store, embedder, .. } = &self.parts;
        let asked = store.asked_pairs().await?;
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
        Ok(found.map_err(|error| OcError::internal(format!("comparing memories has failed: {error}")))?)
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
