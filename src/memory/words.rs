//! What the index of words is given of a text, and how a text becomes a query for FTS5.

use std::cmp::Reverse;
use std::collections::HashSet;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::valid::is_without_spaces;

const MOST_WORDS: usize = 32;
/// Shorter words are searched as they are: what is left of one would begin too many others.
const SHORTEST_CUT: usize = 6;
const CUT: usize = 2;

/// Letters and digits in a row that belong together.
enum Run {
    Word(String),
    /// Of a script without spaces between words, so nothing says where one ends.
    Unspaced(Vec<char>),
}

/// What is given to the index. A search only finds what was written by this.
pub fn indexed(text: &str) -> String {
    let words = runs(text).into_iter().flat_map(|run| match run {
        Run::Word(word) => vec![word],
        Run::Unspaced(chars) => chars.into_iter().map(String::from).collect(),
    });
    words.collect::<Vec<_>>().join(" ")
}

/// Finds what has any of the words. Nothing if the text has none.
pub fn query(text: &str) -> Option<String> {
    let mut terms: Vec<(usize, String)> = Vec::new();
    for run in runs(text) {
        match run {
            Run::Word(word) => terms.push((word.chars().count(), term(&word))),
            Run::Unspaced(chars) if chars.len() == 1 => terms.push((1, quoted(&chars[0].to_string()))),
            Run::Unspaced(chars) => {
                terms.extend(chars.windows(2).map(|pair| (2, quoted(&format!("{} {}", pair[0], pair[1])))));
            }
        }
    }
    let mut seen = HashSet::new();
    terms.retain(|(_, term)| seen.insert(term.to_lowercase()));
    // The longest are the rarest, as far as a text alone can tell.
    terms.sort_by_key(|(length, _)| Reverse(*length));
    terms.truncate(MOST_WORDS);
    let terms: Vec<String> = terms.into_iter().map(|(_, term)| term).collect();
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

/// Endings differ between the forms of a word. A number has none.
fn term(word: &str) -> String {
    let length = word.chars().count();
    if length < SHORTEST_CUT || word.chars().any(char::is_numeric) {
        return quoted(word);
    }
    let start: String = word.chars().take(length - CUT).collect();
    format!("{}*", quoted(&start))
}

/// In quotation marks nothing has a meaning for FTS5, and no run has such a mark in it.
fn quoted(words: &str) -> String {
    format!("\"{words}\"")
}

fn runs(text: &str) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    let mut goes_on = false;
    // Letters can be written in several ways, such as in half or full width.
    for c in text.nfkc() {
        let unspaced = is_without_spaces(c);
        let belongs = unspaced || c.is_alphanumeric() || goes_on && is_combining_mark(c);
        if belongs {
            match runs.last_mut().filter(|_| goes_on) {
                Some(Run::Unspaced(chars)) if unspaced => chars.push(c),
                Some(Run::Word(word)) if !unspaced => word.push(c),
                _ if unspaced => runs.push(Run::Unspaced(vec![c])),
                _ => runs.push(Run::Word(c.to_string())),
            }
        }
        goes_on = belongs;
    }
    runs
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn only_the_end_of_a_long_word_is_cut() {
        assert_eq!(query("Bibliotheken").unwrap(), "\"Bibliothek\"*");
        assert_eq!(query("Garten").unwrap(), "\"Gart\"*");
        assert_eq!(query("Tee").unwrap(), "\"Tee\"");
        assert_eq!(query("20261229").unwrap(), "\"20261229\"");
        assert_eq!(query("don't").unwrap(), "\"don\" OR \"t\"");
    }

    #[test]
    fn characters_without_spaces_are_searched_as_pairs() {
        assert_eq!(indexed("毎朝、緑茶をiPhoneで。"), "毎 朝 緑 茶 を iPhone で");
        assert_eq!(query("緑茶を").unwrap(), "\"緑 茶\" OR \"茶 を\"");
        assert_eq!(query("茶").unwrap(), "\"茶\"");
        assert_eq!(indexed("ｶﾞｽ ＡＢＣ"), "ガ ス ABC");
    }

    #[test]
    fn a_query_has_the_32_longest_words_once_each() {
        let mut text = "short Short SHORT ".to_owned();
        for number in 10..50 {
            text.push_str(&format!("w{number} "));
        }
        text.push_str("considerable");
        let query = query(&text).unwrap();
        let terms: Vec<&str> = query.split(" OR ").collect();
        assert_eq!(terms.len(), 32);
        assert_eq!(terms[..3], ["\"considerab\"*", "\"short\"", "\"w10\""]);
    }

    #[test]
    fn a_text_without_words_has_no_query() {
        for text in ["", " \n", "?!", "\"*(", "\u{301}", "🙂"] {
            assert_eq!(query(text), None, "{text:?}");
            assert_eq!(indexed(text), "", "{text:?}");
        }
    }
}
