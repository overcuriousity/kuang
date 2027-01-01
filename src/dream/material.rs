//! The memories that a dream is made from, and what the texts of dreams have to be.

use std::collections::HashSet;
use std::sync::Arc;

use jiff::civil::Date;
use oc_kit::OcError;
use serde_json::{Value, json};

use super::Material;
use super::recipes::Recipe;
use crate::error::Error;
use crate::evolution::odds::Random;
use crate::memory::alike::Aim;
use crate::memory::embed::Embedder;
use crate::memory::search::similarity;
use crate::memory::words::Words;
use crate::store::index::Indexed;
use crate::store::{Dreamable, Store};
use crate::tools::path::{readable, without_marks};

/// With fewer there is nothing to find that the owner would not see themselves.
pub const FEWEST_MEMORIES: usize = 10;
/// How many are compared with each other for one dream. Of more, chance takes so many.
pub const MOST_BY_MEANING: usize = 5_000;
/// The same by words, which takes longer.
pub const MOST_BY_WORDS: usize = 1_000;
/// A shorter text says too little.
const FEWEST_CHARS: usize = 20;
/// A text with a larger part of its words from another one only repeats that.
const MOST_SHARED: f64 = 0.7;

/// What dreams are made from.
#[derive(Clone)]
pub struct Remembered {
    pub store: Store,
    /// Nothing if none is configured. Then words say what is near.
    pub embedder: Option<Arc<Embedder>>,
    /// By what chance draws, with the night and the recipe. Any will do.
    pub seed: String,
}

/// How near two memories are to each other.
enum By {
    Meaning(Vec<Vec<f32>>),
    Words(Vec<Aim>),
}

/// The memories that chance has put in an order.
pub(super) struct Drawn {
    memories: Vec<Dreamable>,
    by: By,
}

impl Drawn {
    /// Whether two of them, by their places, lie so far from each other. By words, those do that have none in common.
    fn are_between(&self, one: usize, other: usize, low: f64, high: f64) -> bool {
        match &self.by {
            By::Meaning(vectors) => {
                alike(&vectors[one], &vectors[other]).is_some_and(|near| near >= low && near <= high)
            }
            By::Words(words) => !words[one].has_word_of(&words[other]),
        }
    }

    fn are_near(&self, one: usize, other: usize, from: f64) -> bool {
        match &self.by {
            By::Meaning(vectors) => alike(&vectors[one], &vectors[other]).is_some_and(|near| near >= from),
            By::Words(words) => words[one].shared_with(&words[other]).is_some_and(|shared| f64::from(shared) >= from),
        }
    }

    /// At most so many pairs, no memory twice.
    pub(super) fn pairs(&self, most: usize, low: f64, high: f64) -> Vec<usize> {
        let mut drawn = Vec::new();
        let mut is_drawn = vec![false; self.memories.len()];
        for one in 0..self.memories.len() {
            if drawn.len() >= most * 2 {
                break;
            }
            if is_drawn[one] {
                continue;
            }
            let fits = |other: &usize| !is_drawn[*other] && self.are_between(one, *other, low, high);
            if let Some(other) = (one + 1..self.memories.len()).find(fits) {
                (is_drawn[one], is_drawn[other]) = (true, true);
                drawn.extend([one, other]);
            }
        }
        drawn
    }

    /// The first group of at least `fewest` and at most `most`, each near to each other.
    pub(super) fn group(&self, fewest: usize, most: usize, from: f64) -> Option<Vec<usize>> {
        (0..self.memories.len()).find_map(|one| {
            let mut group = vec![one];
            for other in one + 1..self.memories.len() {
                if group.len() == most {
                    break;
                }
                if group.iter().all(|member| self.are_near(*member, other, from)) {
                    group.push(other);
                }
            }
            (group.len() >= fewest).then_some(group)
        })
    }

    /// What a model is given of these.
    pub(super) fn material(self, places: &[usize], end: &str, schema: Value, most: u32) -> Material {
        let chosen: Vec<&Dreamable> = places.iter().map(|place| &self.memories[*place]).collect();
        let lines = chosen.iter().zip(1..).map(|(memory, number)| {
            // As JSON, so that no text can end its quotation.
            let text = json!(without_marks(&readable(&memory.content)));
            let guess = if memory.is_dream { " (only a guess)" } else { "" };
            format!("{number}. {text}{guess}\n")
        });
        Material {
            text: format!("{}\n{end}", lines.collect::<String>()),
            schema,
            memories: chosen.iter().map(|memory| memory.id).collect(),
            texts: chosen.iter().map(|memory| memory.content.clone()).collect(),
            outside: chosen.iter().any(|memory| memory.is_marked),
            most,
        }
    }
}

/// Nothing for vectors of two models.
fn alike(one: &[f32], other: &[f32]) -> Option<f64> {
    (one.len() == other.len()).then(|| f64::from(similarity(one, other)))
}

impl Remembered {
    /// Has chance put the memories in an order, without those that are `left_out`, and looks among them for some. Nothing
    /// with the reason if there are too few.
    pub(super) async fn draw<T: Send + 'static>(
        &self,
        recipe: &Recipe,
        night: Date,
        left_out: HashSet<i64>,
        find: impl FnOnce(Drawn) -> T + Send + 'static,
    ) -> Result<Result<T, String>, Error> {
        let memories = self.store.dreamable().await?;
        if memories.len() < FEWEST_MEMORIES {
            let there = match memories.len() {
                0 => "there are none".to_owned(),
                1 => "there is 1".to_owned(),
                count => format!("there are {count}"),
            };
            return Ok(Err(format!("That takes at least {FEWEST_MEMORIES} memories, and {there}.")));
        }
        let vectors = match &self.embedder {
            Some(embedder) => self.store.vectors(Indexed::Memory, embedder.model()).await?,
            None => Vec::new(),
        };
        // The same recipe can have several turns in a night.
        let turn = self.store.dreams_by(recipe.id, &night.to_string()).await?;
        let mut random = Random::seeded(&format!("{} {night} {} {turn}", self.seed, recipe.id));
        let work = move || find(drawn(memories, vectors, &left_out, &mut random));
        // A chat must not wait for it.
        let found = tokio::task::spawn_blocking(work).await;
        found.map(Ok).map_err(|error| OcError::internal(format!("looking for memories has failed: {error}")).into())
    }
}

fn drawn(
    mut memories: Vec<Dreamable>,
    vectors: Vec<(i64, Vec<f32>)>,
    left_out: &HashSet<i64>,
    random: &mut Random,
) -> Drawn {
    let mut vectors: std::collections::HashMap<i64, Vec<f32>> = vectors.into_iter().collect();
    // Some are still to be made, also all of them while their server is away.
    let has_enough = memories.iter().filter(|memory| vectors.contains_key(&memory.id)).count() >= FEWEST_MEMORIES;
    memories.retain(|memory| !left_out.contains(&memory.id) && (!has_enough || vectors.contains_key(&memory.id)));
    random.shuffle(&mut memories);
    if has_enough {
        memories.truncate(MOST_BY_MEANING);
        let of = memories.iter().map(|memory| vectors.remove(&memory.id).unwrap_or_default());
        let by = By::Meaning(of.collect());
        return Drawn { memories, by };
    }
    memories.truncate(MOST_BY_WORDS);
    let (memories, words): (Vec<Dreamable>, Vec<Aim>) = memories
        .into_iter()
        .map(|memory| {
            let words = Aim::of(&memory.content);
            (memory, words)
        })
        // Without any it would be far from everything.
        .filter(|(_, words)| !words.is_empty())
        .unzip();
    Drawn { memories, by: By::Words(words) }
}

/// Whether the text says something, and nothing that one of these says already.
pub(super) fn is_new_beside(text: &str, known: &[String]) -> bool {
    let words = Words::of(text);
    text.trim().chars().count() >= FEWEST_CHARS
        && known.iter().all(|known| words.share_in(&Words::of(known)) <= MOST_SHARED)
}

/// Those of these places whose text says nearly the same as one of the known or as an earlier one of them.
pub(super) fn repeated(texts: &[String], known: &[String]) -> Vec<bool> {
    let mut known: Vec<Words> = known.iter().map(|known| Words::of(known)).collect();
    let is_repeated = |text: &String| {
        let words = Words::of(text);
        let is_same = |known: &Words| words.share_in(known) > MOST_SHARED && known.share_in(&words) > MOST_SHARED;
        let is_repeated = known.iter().any(is_same);
        known.push(words);
        is_repeated
    };
    texts.iter().map(is_repeated).collect()
}
