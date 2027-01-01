//! Finds by words and by meaning, and puts the two lists together.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::OnceCell;
use tokio::time::Instant;

use super::embed::{Embedder, sentence};
use super::words;
use crate::error::Error;
use crate::llm::LlmError;
use crate::store::Store;
use crate::store::index::{Indexed, MessageFilter};

/// What stands further down in one list says little.
const LIST: u32 = 50;
/// How long the endpoint is left alone after a failure.
const PAUSE: Duration = Duration::from_secs(30);
/// So much that being in both lists counts for more than being the first of one.
pub(crate) const RANK_OFFSET: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Found {
    pub item: i64,
    /// Only for comparison with others of the same search.
    pub score: f64,
}

/// One for the whole program, because it remembers whether the endpoint works.
pub struct Search {
    store: Store,
    owner: String,
    embedder: Option<Arc<Embedder>>,
    trouble: Mutex<Trouble>,
}

/// What was logged, so that it is not logged again with each search.
#[derive(Default)]
struct Trouble {
    failing: bool,
    /// After a failure, so that not every search waits for an endpoint that hangs.
    not_before: Option<Instant>,
    /// What has only vectors of another length than the endpoint gives now.
    incomparable: HashSet<Indexed>,
}

/// What is searched for, with its vector once a search has asked for that. One for several searches for the same.
pub(crate) struct Wanted {
    text: String,
    /// Nothing after a failure.
    vector: OnceCell<Option<Vec<f32>>>,
}

impl Wanted {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), vector: OnceCell::new() }
    }
}

impl Search {
    /// Without an embedder it finds by words alone. `owner` is the username in `app.owner`.
    pub fn new(store: Store, owner: &str, embedder: Option<Arc<Embedder>>) -> Self {
        Self { store, owner: owner.trim().to_owned(), embedder, trouble: Mutex::default() }
    }

    /// Active ones, the best first.
    pub async fn memories(&self, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        self.memories_for(&Wanted::new(text), most).await
    }

    pub(crate) async fn memories_for(&self, wanted: &Wanted, most: usize) -> Result<Vec<Found>, Error> {
        self.both(Indexed::Memory, wanted, most, MessageFilter::default()).await
    }

    /// Active ones with a version in use, the best first.
    pub async fn skills(&self, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        self.skills_for(&Wanted::new(text), most).await
    }

    pub(crate) async fn skills_for(&self, wanted: &Wanted, most: usize) -> Result<Vec<Found>, Error> {
        self.both(Indexed::Skill, wanted, most, MessageFilter::default()).await
    }

    /// Messages in the owner's conversations, by words alone, the best first. Without answers that a correction has
    /// taken the place of, because they would come back as something that was said and is right.
    /// [`Store::doubted`] says of the others whether a check has found something wrong with them.
    pub async fn messages(&self, text: &str, most: usize, filter: MessageFilter) -> Result<Vec<Found>, Error> {
        let mut found = self.both(Indexed::Message, &Wanted::new(text), LIST as usize, filter).await?;
        let items: Vec<i64> = found.iter().map(|found| found.item).collect();
        let corrected = self.store.taken_back(&items).await?;
        found.retain(|found| !corrected.contains(&found.item));
        found.truncate(most);
        Ok(found)
    }

    /// How many messages [`Search::messages`] would look through, but cannot find yet.
    pub(crate) async fn missing_messages(&self, filter: MessageFilter) -> Result<u32, Error> {
        self.store.unindexed(&self.owner, filter).await
    }

    /// The owner's, the best first. For the nightly work of stage 6; nothing asks for it before.
    pub async fn runs(&self, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        self.both(Indexed::Run, &Wanted::new(text), most, MessageFilter::default()).await
    }

    /// Only messages are filtered.
    async fn both(
        &self,
        kind: Indexed,
        wanted: &Wanted,
        most: usize,
        filter: MessageFilter,
    ) -> Result<Vec<Found>, Error> {
        let by_meaning = self.by_meaning(kind, wanted).await?;
        let all = words::terms(&wanted.text);
        let uncommon = self.store.uncommon(kind, &all).await?;
        let mut by_words = self.by_words(kind, &uncommon, filter).await?;
        // They can be only in what is not looked through, such as a later message.
        if by_words.is_empty() && by_meaning.is_none() && uncommon.len() < all.len() {
            by_words = self.by_words(kind, &all, filter).await?;
        }
        Ok(fused([by_words, by_meaning.unwrap_or_default()], most))
    }

    async fn by_words(&self, kind: Indexed, terms: &[String], filter: MessageFilter) -> Result<Vec<i64>, Error> {
        let Some(query) = words::any_of(terms) else { return Ok(Vec::new()) };
        match kind {
            Indexed::Memory => self.store.memories_with_words(&query, LIST).await,
            Indexed::Skill => self.store.skills_with_words(&query, LIST).await,
            Indexed::Message => self.store.messages_with_words(&self.owner, &query, filter, LIST).await,
            Indexed::Run => self.store.runs_with_words(&self.owner, &query, LIST).await,
        }
    }

    /// Nothing when nothing can be compared: then words alone have to do.
    async fn by_meaning(&self, kind: Indexed, wanted: &Wanted) -> Result<Option<Vec<i64>>, Error> {
        let Some(embedder) = &self.embedder else { return Ok(None) };
        if wanted.text.trim().is_empty() || self.trouble().not_before.is_some_and(|time| Instant::now() < time) {
            return Ok(None);
        }
        let vectors = match kind {
            // Those have none.
            Indexed::Message => return Ok(None),
            Indexed::Run => self.store.vectors_of_runs(&self.owner, embedder.model()).await?,
            Indexed::Memory | Indexed::Skill => self.store.vectors(kind, embedder.model()).await?,
        };
        if vectors.is_empty() {
            return Ok(None);
        }
        let ask = async || {
            let asked = embedder.query(&wanted.text).await;
            self.note_answer(asked.as_ref().err());
            asked.ok()
        };
        let Some(wanted) = wanted.vector.get_or_init(ask).await else { return Ok(None) };
        let comparable: Vec<_> = vectors.iter().filter(|(_, vector)| vector.len() == wanted.len()).collect();
        self.note_lengths(kind, !comparable.is_empty());
        if comparable.is_empty() {
            return Ok(None);
        }
        let mut near: Vec<(i64, f32)> = comparable
            .into_iter()
            .map(|(item, vector)| (*item, similarity(vector, wanted)))
            .filter(|(_, similarity)| *similarity >= embedder.min_similarity())
            .collect();
        near.sort_by(|(a, near_a), (b, near_b)| near_b.total_cmp(near_a).then(b.cmp(a)));
        near.truncate(LIST as usize);
        Ok(Some(near.into_iter().map(|(item, _)| item).collect()))
    }

    fn trouble(&self) -> MutexGuard<'_, Trouble> {
        self.trouble.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note_answer(&self, error: Option<&LlmError>) {
        let mut trouble = self.trouble();
        trouble.not_before = error.map(|_| Instant::now() + PAUSE);
        match error {
            Some(error) if !trouble.failing => {
                let error = sentence(error);
                tracing::warn!(error, "searching by meaning does not work; searches go by words alone");
            }
            None if trouble.failing => tracing::info!("searching by meaning works again"),
            _ => {}
        }
        trouble.failing = error.is_some();
    }

    /// The same name does not always mean the same model.
    fn note_lengths(&self, kind: Indexed, comparable: bool) {
        let mut trouble = self.trouble();
        if comparable {
            if trouble.incomparable.remove(&kind) {
                tracing::info!(?kind, "the vectors can be compared again");
            }
        } else if trouble.incomparable.insert(kind) {
            tracing::warn!(
                ?kind,
                "the embeddings endpoint gives vectors of another length than the saved ones; searches go by words \
                 alone until the index is rebuilt"
            );
        }
    }
}

/// Of two vectors of length 1.
pub(crate) fn similarity(a: &[f32], b: &[f32]) -> f32 {
    // Eight sums, which the processor makes at once. A dream compares millions of these.
    let ((a, a_rest), (b, b_rest)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let rest: f32 = a_rest.iter().zip(b_rest).map(|(a, b)| a * b).sum();
    let mut sums = [0.0; 8];
    for (a, b) in a.iter().zip(b) {
        for (sum, (a, b)) in sums.iter_mut().zip(a.iter().zip(b)) {
            *sum += a * b;
        }
    }
    sums.iter().sum::<f32>() + rest
}

/// Reciprocal rank fusion: the scores of the two searches have nothing in common, but their ranks do.
pub(super) fn fused<const N: usize>(lists: [Vec<i64>; N], most: usize) -> Vec<Found> {
    let mut scores: HashMap<i64, f64> = HashMap::new();
    for list in lists {
        for (item, rank) in list.into_iter().zip(1_u32..) {
            *scores.entry(item).or_default() += 1.0 / (RANK_OFFSET + f64::from(rank));
        }
    }
    let mut found: Vec<Found> = scores.into_iter().map(|(item, score)| Found { item, score }).collect();
    // The newer of two that are equally good.
    found.sort_by(|a, b| b.score.total_cmp(&a.score).then(b.item.cmp(&a.item)));
    found.truncate(most);
    found
}
