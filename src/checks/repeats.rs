//! Finds an answer that was given before, without a model.

use std::collections::HashMap;

/// In characters. Shorter ones such as "Done." may well be right twice.
const SHORTEST: usize = 50;
const ALIKE: f64 = 0.85;

/// Whether the answer is nearly the same as one of the earlier ones.
pub fn is_repeated<'a>(answer: &str, earlier: impl IntoIterator<Item = &'a str>) -> bool {
    let long_enough = |text: &&str| text.chars().count() >= SHORTEST;
    long_enough(&answer) && earlier.into_iter().filter(long_enough).any(|other| likeness(answer, other) > ALIKE)
}

/// Whether two texts of any length say nearly the same.
pub fn is_alike(one: &str, other: &str) -> bool {
    one.trim() == other.trim() || likeness(one, other) > ALIKE
}

/// The share of the groups of three characters that both texts have, from 0 to 1. It takes no longer for long texts than
/// reading them, and it needs no words, which not every language separates.
fn likeness(one: &str, other: &str) -> f64 {
    let (one, other) = (groups(one), groups(other));
    let count = |groups: &HashMap<[char; 3], usize>| groups.values().sum::<usize>();
    let shared: usize = one.iter().map(|(group, count)| other.get(group).map_or(0, |there| *count.min(there))).sum();
    2.0 * shared as f64 / (count(&one) + count(&other)).max(1) as f64
}

fn groups(text: &str) -> HashMap<[char; 3], usize> {
    let chars: Vec<char> = text.split_whitespace().flat_map(|word| word.chars().chain([' '])).collect();
    let mut groups = HashMap::new();
    for group in chars.windows(3) {
        *groups.entry([group[0], group[1], group[2]]).or_insert(0) += 1;
    }
    groups
}
