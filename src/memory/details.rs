//! What must be neither invented nor lost when one text takes the place of others: numbers, names, and more or less the
//! other words. A small model does both, and nobody reads what it writes before it counts.

use std::collections::BTreeSet;

use super::words::{is_start_of, words_at};
use crate::memory::valid::is_without_spaces;

/// Shorter ones only hold a sentence together.
const SHORTEST_COUNTED: usize = 5;
/// So many are needed to make one sentence of two.
const MOST_NEW_WORDS: usize = 2;
/// The same is often said with another verb.
const MOST_MISSING_WORDS: usize = 1;
/// Of the characters of a script without capitals, one of so many may be new.
const NEW_CHARS: usize = 10;
/// A short word with a capital before a full stop is more often a title or an initial than the end of a sentence.
const LONGEST_ABBREVIATION: usize = 3;

/// All of them in the form in which the index compares words.
#[derive(Default)]
pub(super) struct Details {
    numbers: BTreeSet<String>,
    /// Words with a capital letter that do not begin a sentence. In German that is each noun.
    names: BTreeSet<String>,
    /// The other ones that are long enough to say something.
    others: BTreeSet<String>,
    /// All words, because a name can begin a sentence.
    words: BTreeSet<String>,
    /// The letters of scripts that have no capitals, in which no word can be told to be a name.
    letters: Vec<String>,
}

impl Details {
    pub(super) fn of(text: &str) -> Self {
        let chars: Vec<char> = text.chars().collect();
        let words = words_at(&chars);
        let mut details = Self::default();
        let mut next = 0;
        while let Some((place, word)) = words.get(next) {
            let before = next.checked_sub(1).and_then(|before| words.get(before));
            next += 1;
            let letters = &chars[place.clone()];
            if letters.first().is_some_and(|c| is_without_spaces(*c)) {
                details.letters.push(word.clone());
            } else if is_number(word) {
                let mut number = if has_sign(&chars[..place.start]) { format!("-{word}") } else { word.clone() };
                let mut end = place.end;
                // 3.5 is another number than 5.3.
                while let Some((place, word)) = words.get(next).filter(|(place, word)| {
                    is_number(word) && place.start == end + 1 && ".,:/-–'’".contains(chars[end])
                }) {
                    number.extend([chars[end]]);
                    number.push_str(word);
                    (end, next) = (place.end, next + 1);
                }
                details.numbers.insert(number);
            } else if !letters.iter().any(|c| c.is_lowercase() || c.is_uppercase()) {
                details.letters.extend(word.chars().map(String::from));
            } else {
                let begins = before
                    .is_none_or(|(before, _)| ends_sentence(&chars[before.clone()], &chars[before.end..place.start]));
                if letters.iter().any(|c| c.is_uppercase()) && !begins {
                    details.names.insert(word.clone());
                } else if word.chars().count() >= SHORTEST_COUNTED {
                    details.others.insert(word.clone());
                }
                details.words.insert(word.clone());
            }
        }
        details
    }

    /// Whether no number and no name of the other text is missing in this one.
    pub(super) fn has_all_of(&self, other: &Self) -> bool {
        other.numbers.is_subset(&self.numbers) && other.names.is_subset(&self.words)
    }

    /// Whether this text can take the place of the other one. No word that says something may be missing, except for one
    /// that nothing stands here for: `called` may be, but not `black` where this text says `green`.
    pub(super) fn says_all_of(&self, other: &Self) -> bool {
        let missing = other.others.iter().filter(|word| !self.has_form_of(word)).count();
        let has_others = || self.others.iter().any(|word| !other.has_form_of(word));
        self.has_all_of(other) && (missing == 0 || missing <= MOST_MISSING_WORDS && !has_others())
    }

    fn has_form_of(&self, word: &str) -> bool {
        self.words.iter().any(|other| is_start_of(word, other) || is_start_of(other, word))
    }

    /// Whether this text can take the place of both of the others.
    pub(super) fn joins(&self, both: [&Self; 2]) -> bool {
        let is_known = |word: &String| both.iter().any(|one| one.words.contains(word));
        let is_form = |word: &String| both.iter().any(|one| one.has_form_of(word));
        let is_new = |letter: &&String| !both.iter().any(|one| one.letters.contains(letter));
        both.iter().all(|one| self.has_all_of(one))
            && self.numbers.iter().all(|number| both.iter().any(|one| one.numbers.contains(number)))
            && self.names.iter().all(is_known)
            && self.others.iter().filter(|word| !is_form(word)).count() <= MOST_NEW_WORDS
            && self.letters.iter().filter(is_new).count() * NEW_CHARS <= self.letters.len()
    }
}

/// Also one with letters in it, such as B12.
fn is_number(word: &str) -> bool {
    word.chars().any(char::is_numeric)
}

/// Whether these characters end with a minus sign that is no hyphen.
fn has_sign(before: &[char]) -> bool {
    match before {
        [.., other, '-' | '−'] => !other.is_alphanumeric(),
        ['-' | '−'] => true,
        _ => false,
    }
}

/// Whether what stands between two words ends a sentence. In doubt it does not, and the next word counts as a name.
fn ends_sentence(word: &[char], between: &[char]) -> bool {
    let is_short = word.len() <= LONGEST_ABBREVIATION && word.first().is_some_and(|c| c.is_uppercase());
    // As in the German 3. Mai.
    let is_unclear = is_short || word.iter().any(|c| c.is_numeric());
    between.iter().enumerate().any(|(at, c)| match c {
        '。' | '！' | '？' => true,
        '!' | '?' | '…' => between[at..].iter().any(|c| c.is_whitespace()),
        '.' => !is_unclear && between[at..].iter().any(|c| c.is_whitespace()),
        _ => false,
    })
}
