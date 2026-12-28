//! What the index of words is given of a text, and how a text becomes a query for FTS5.

use std::cmp::Reverse;
use std::collections::HashSet;

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::valid::is_without_spaces;

const MOST_TERMS: usize = 32;
/// Shorter words are searched as they are: what is left of one would begin too many others.
const SHORTEST_CUT: usize = 6;
const CUT: usize = 2;

/// Letters and digits in a row that belong together.
enum Run {
    Word(String),
    /// Of a script without spaces between words, so nothing says where one ends. Each character has its marks.
    Unspaced(Vec<String>),
}

/// What is given to the index. A search only finds what was written by this.
pub fn indexed(text: &str) -> String {
    let words = runs(text).into_iter().flat_map(|run| match run {
        Run::Word(word) => vec![word],
        Run::Unspaced(chars) => chars,
    });
    words.collect::<Vec<_>>().join(" ")
}

/// What can be searched for of a text, each a query of its own. Not all of a long text, but something of each of its
/// kinds of words.
pub fn terms(text: &str) -> Vec<String> {
    let (mut words, mut pairs) = (Vec::new(), Vec::new());
    for run in runs(text) {
        match run {
            Run::Word(word) => words.push((word.chars().count(), term(&word))),
            Run::Unspaced(chars) if chars.len() == 1 => pairs.push(quoted(&chars[0])),
            Run::Unspaced(chars) => pairs.extend(chars.windows(2).map(|pair| quoted(&pair.join(" ")))),
        }
    }
    let mut seen = HashSet::new();
    words.retain(|(_, term)| seen.insert(term.to_lowercase()));
    pairs.retain(|pair| seen.insert(pair.clone()));
    // The longest are the rarest, as far as a text alone can tell. Of pairs it can tell nothing.
    words.sort_by_key(|(length, _)| Reverse(*length));
    words.truncate((MOST_TERMS / 2).max(MOST_TERMS.saturating_sub(pairs.len())));
    let room = pairs.len().min(MOST_TERMS - words.len());
    let spread = (0..room).map(|place| pairs[place * pairs.len() / room].clone());
    words.into_iter().map(|(_, term)| term).chain(spread).collect()
}

/// Finds what has any of the terms. Nothing without terms.
pub fn any_of(terms: &[String]) -> Option<String> {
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
    for c in text.nfkc().filter(|c| !changes_only_the_look(*c)) {
        let is_mark = is_combining_mark(c);
        let unspaced = is_without_spaces(c);
        match runs.last_mut().filter(|_| goes_on) {
            Some(Run::Unspaced(chars)) if is_mark => chars.last_mut().into_iter().for_each(|last| last.push(c)),
            Some(Run::Word(word)) if is_mark => word.push(c),
            Some(Run::Unspaced(chars)) if unspaced => chars.push(c.to_string()),
            _ if unspaced && !is_mark => runs.push(Run::Unspaced(vec![c.to_string()])),
            _ if is_mark || !c.is_alphanumeric() => {
                goes_on = false;
                continue;
            }
            Some(Run::Word(word)) => word.push(c),
            _ => runs.push(Run::Word(c.to_string())),
        }
        goes_on = true;
    }
    runs
}

/// Asks for another form of the character before it, such as an emoji or a variant in a font. It is the same word.
fn changes_only_the_look(c: char) -> bool {
    matches!(c, '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}' | '\u{20e3}')
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn query(text: &str) -> Option<String> {
        any_of(&terms(text))
    }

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
    fn a_mark_belongs_to_the_character_before_it() {
        assert_eq!(indexed("กินข้าว"), "กิ น ข้ า ว");
        assert_eq!(query("กิน").unwrap(), "\"กิ น\"");
        assert_eq!(indexed("हिन्दी"), "हिन्दी");
    }

    #[test]
    fn pairs_are_taken_from_the_whole_text() {
        let text: String = (0..321).filter_map(|n| char::from_u32(0x5000 + n)).collect();
        let pairs = terms(&text);
        assert_eq!(pairs.len(), 32);
        let first = |pair: &String| pair.chars().nth(1).unwrap() as u32 - 0x5000;
        assert_eq!(pairs.iter().map(first).collect::<Vec<_>>(), (0..32).map(|n| n * 10).collect::<Vec<_>>());

        let words: String = (10..50).map(|n| format!("w{n} ")).collect();
        let is_word = |term: &&String| term.contains('w');
        let count = |text: &str| {
            let terms = terms(text);
            (terms.iter().filter(is_word).count(), terms.len())
        };
        assert_eq!(count(&format!("{words}{text}")), (16, 32));
        assert_eq!(count(&format!("{words}緑茶")), (31, 32));
        assert_eq!(count(&format!("w1 w2 {text}")), (2, 32));
        assert_eq!(count("w1 緑茶を"), (1, 3));
    }

    #[test]
    fn a_text_without_words_has_no_query() {
        for text in ["", " \n", "?!", "\"*(", "\u{301}", "🙂"] {
            assert_eq!(query(text), None, "{text:?}");
            assert_eq!(indexed(text), "", "{text:?}");
        }
    }
}
