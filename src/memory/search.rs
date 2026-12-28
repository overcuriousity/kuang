//! Finds by words and by meaning, and puts the two lists together.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::embed::Embedder;
use super::words;
use crate::error::Error;
use crate::llm::LlmError;
use crate::store::Store;
use crate::store::index::Indexed;

/// What stands further down in one list says little.
const LIST: u32 = 50;
/// So much that being in both lists counts for more than being the first of one.
const RANK_OFFSET: f64 = 60.0;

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
    failing: AtomicBool,
}

impl Search {
    /// Without an embedder it finds by words alone. `owner` is the username in `app.owner`.
    pub fn new(store: Store, owner: &str, embedder: Option<Arc<Embedder>>) -> Self {
        Self { store, owner: owner.trim().to_owned(), embedder, failing: AtomicBool::new(false) }
    }

    /// Active ones, the best first.
    pub async fn memories(&self, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        self.both(Indexed::Memory, text, most).await
    }

    /// Active ones with a version in use, the best first.
    pub async fn skills(&self, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        self.both(Indexed::Skill, text, most).await
    }

    /// Messages in the owner's conversations, by words alone. With `before`, only those older than that message.
    pub async fn messages(&self, text: &str, most: usize, before: Option<i64>) -> Result<Vec<Found>, Error> {
        let Some(query) = words::query(text) else { return Ok(Vec::new()) };
        let found = self.store.messages_with_words(&self.owner, &query, before, LIST).await?;
        Ok(fused([found], most))
    }

    pub async fn runs(&self, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        self.both(Indexed::Run, text, most).await
    }

    async fn both(&self, kind: Indexed, text: &str, most: usize) -> Result<Vec<Found>, Error> {
        let by_words = match words::query(text) {
            Some(query) => self.store.with_words(kind, &query, LIST).await?,
            None => Vec::new(),
        };
        Ok(fused([by_words, self.by_meaning(kind, text).await?], most))
    }

    /// Empty when the endpoint fails: what words have found is still good.
    async fn by_meaning(&self, kind: Indexed, text: &str) -> Result<Vec<i64>, Error> {
        let Some(embedder) = self.embedder.as_ref().filter(|_| !text.trim().is_empty()) else { return Ok(Vec::new()) };
        let vectors = self.store.vectors(kind, embedder.model()).await?;
        if vectors.is_empty() {
            return Ok(Vec::new());
        }
        let asked = embedder.query(text).await;
        self.log_change(asked.as_ref().err());
        let Ok(wanted) = asked else { return Ok(Vec::new()) };
        // The same name does not always mean the same model.
        let comparable = vectors.iter().filter(|(_, vector)| vector.len() == wanted.len());
        let mut near: Vec<(i64, f32)> = comparable
            .map(|(item, vector)| (*item, similarity(vector, &wanted)))
            .filter(|(_, similarity)| *similarity >= embedder.min_similarity())
            .collect();
        near.sort_by(|(a, near_a), (b, near_b)| near_b.total_cmp(near_a).then(b.cmp(a)));
        near.truncate(LIST as usize);
        Ok(near.into_iter().map(|(item, _)| item).collect())
    }

    /// Not each search, or an endpoint that is down would fill the log.
    fn log_change(&self, error: Option<&LlmError>) {
        let failed_before = self.failing.swap(error.is_some(), Ordering::Relaxed);
        match error {
            Some(error) if !failed_before => {
                tracing::warn!(%error, "the embeddings endpoint does not work; searches go by words alone");
            }
            None if failed_before => tracing::info!("the embeddings endpoint works again"),
            _ => {}
        }
    }
}

/// Of two vectors of length 1.
fn similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// Reciprocal rank fusion: the scores of the two searches have nothing in common, but their ranks do.
fn fused<const N: usize>(lists: [Vec<i64>; N], most: usize) -> Vec<Found> {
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
