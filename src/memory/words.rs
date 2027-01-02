//! What the index of words is given of a text, how a text becomes a query for FTS5, and where in a text its words are.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

use super::valid::is_without_spaces;

const MOST_TERMS: usize = 32;
/// Shorter words are searched as they are: what is left of one would begin too many others.
const SHORTEST_CUT: usize = 6;
const CUT: usize = 2;
/// How far an end of a passage is moved to begin or end with a whole word. Some scripts have no blanks.
const LONGEST_MOVE: usize = 40;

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

/// The different words of a text. Of a script without spaces, each two characters that stand together count as one.
pub(crate) struct Words(HashSet<String>);

impl Words {
    pub(crate) fn of(text: &str) -> Self {
        let words = runs(text).into_iter().flat_map(|run| match run {
            Run::Word(word) => vec![folded(&word)],
            Run::Unspaced(chars) if chars.len() == 1 => vec![folded(&chars[0])],
            Run::Unspaced(chars) => chars.windows(2).map(|pair| folded(&pair.concat())).collect(),
        });
        Self(words.collect())
    }

    /// Which part of them the other text has too. None of a text without words.
    #[expect(clippy::cast_precision_loss, reason = "no text has so many words")]
    pub(crate) fn share_in(&self, other: &Self) -> f64 {
        self.0.intersection(&other.0).count() as f64 / self.0.len().max(1) as f64
    }

    /// Whether the two texts say nearly the same.
    pub(crate) fn are_nearly(&self, other: &Self) -> bool {
        self.share_in(other) > MOST_SHARED && other.share_in(self) > MOST_SHARED
    }
}

/// A text with a larger part of its words from another one only repeats that.
pub(crate) const MOST_SHARED: f64 = 0.7;

fn term(word: &str) -> String {
    start_of(word).map_or_else(|| quoted(word), |start| format!("{}*", quoted(&start)))
}

/// Endings differ between the forms of a word. Nothing if it is only found as it is: a number has no ending.
pub(super) fn start_of(word: &str) -> Option<String> {
    let length = word.chars().count();
    let is_cut = length >= SHORTEST_CUT && !word.chars().any(char::is_numeric);
    is_cut.then(|| word.chars().take(length - CUT).collect())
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

/// A piece of a text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Passage {
    pub(crate) text: String,
    /// How many of the terms are in it.
    pub(crate) hits: usize,
}

/// The piece with the most of the [`terms`] in it, or the start of a text that has none. It has at most `most`
/// characters, with `…` where something is left out. `line` is one line that has been through `without_marks`: what is
/// left of a mark there is in the piece whole or not at all.
pub(crate) fn passage(line: &str, terms: &[String], most: usize) -> Passage {
    let chars: Vec<char> = line.chars().collect();
    let marks = marks(line);
    let mut places = places(&chars, terms);
    places.retain(|(place, _)| !marks.iter().any(|mark| mark.start < place.end && place.start < mark.end));
    let is_short = chars.len() <= most;
    // Without the `…` at both ends.
    let room = if is_short { chars.len() } else { most.saturating_sub(2) };
    let (found, hits) = densest(&places, room);
    if is_short {
        return Passage { text: line.to_owned(), hits };
    }
    let end = (found.start.saturating_sub((room - found.len()) / 2) + room).min(chars.len());
    let start = end - room;
    let can_part = |at: &usize| {
        !marks.iter().any(|mark| mark.start < *at && *at < mark.end)
            && !(0 < *at && *at < chars.len() && belong_together(chars[at - 1], chars[*at]))
    };
    let is_blank = |at: usize| chars.get(at) == Some(&' ');
    let start = if start == 0 {
        0
    } else {
        let mut near = (start..=found.start).take(LONGEST_MOVE).filter(can_part);
        let whole = near.find(|at| is_blank(at - 1));
        whole.or_else(|| (start..=found.start).find(can_part)).unwrap_or(found.start)
    };
    let end = if end == chars.len() {
        end
    } else {
        let mut near = (found.end..=end).rev().take(LONGEST_MOVE).filter(can_part);
        let whole = near.find(|at| is_blank(*at));
        whole.or_else(|| (found.end..=end).rev().find(can_part)).unwrap_or(found.end)
    };
    let piece: String = chars[start..end].iter().collect();
    let (before, after) = (if start > 0 { "…" } else { "" }, if end < chars.len() { "…" } else { "" });
    Passage { text: format!("{before}{}{after}", piece.trim()), hits }
}

/// The shortest place, at most `room` long, that has as many different terms as any other, and how many. The first of
/// several. An empty one at the start if there are no terms.
fn densest(places: &[(Range<usize>, usize)], room: usize) -> (Range<usize>, usize) {
    let mut best = (0..0, 0);
    let mut inside: HashMap<usize, usize> = HashMap::new();
    let mut first = 0;
    for (place, term) in places {
        *inside.entry(*term).or_default() += 1;
        while let Some((start, of_first)) = places.get(first).filter(|(start, _)| start.start <= place.start) {
            let is_twice = inside.get(of_first).is_some_and(|count| *count > 1);
            if place.end - start.start <= room && !is_twice {
                break;
            }
            if let Some(count) = inside.get_mut(of_first) {
                *count -= 1;
            }
            inside.retain(|_, count| *count > 0);
            first += 1;
        }
        let start = places.get(first).map_or(place.end, |(start, _)| start.start.min(place.end));
        if inside.len() > best.1 || inside.len() == best.1 && place.end - start < best.0.len() {
            best = (start..place.end, inside.len());
        }
    }
    best
}

/// Where the text has what the terms find, by the number of the term, in characters.
fn places(chars: &[char], terms: &[String]) -> Vec<(Range<usize>, usize)> {
    let words = words_at(chars);
    let read = |(number, term): (usize, &String)| {
        let (quoted, is_start) = term.strip_suffix('*').map_or((term.as_str(), false), |term| (term, true));
        let words: Vec<String> = quoted.trim_matches('"').split(' ').map(folded).collect();
        (number, words, is_start)
    };
    let wanted: Vec<_> = terms.iter().enumerate().map(read).collect();
    let mut places = Vec::new();
    for (at, (place, _)) in words.iter().enumerate() {
        for (number, wanted, is_start) in &wanted {
            let Some(here) = words.get(at..at + wanted.len()) else { continue };
            let fits = |((_, word), wanted): (&(Range<usize>, String), &String)| {
                if *is_start { word.starts_with(wanted.as_str()) } else { word == wanted }
            };
            if here.iter().zip(wanted).all(fits) {
                places.push((place.start..here.last().map_or(place.end, |(last, _)| last.end), *number));
            }
        }
    }
    places
}

/// The words as [`runs`] parts them, each character of a script without spaces for itself, with their places.
pub(super) fn words_at(chars: &[char]) -> Vec<(Range<usize>, String)> {
    let mut words: Vec<(Range<usize>, String)> = Vec::new();
    // Whether the last word goes on, and whether it is one of a script without spaces.
    let mut open: Option<bool> = None;
    for (at, c) in chars.iter().enumerate() {
        let plain: String = std::iter::once(*c).nfkc().collect();
        let Some(first) = plain.chars().next() else { continue };
        let goes_on = open.is_some() && (changes_only_the_look(*c) || is_combining_mark(first));
        let unspaced = is_without_spaces(first);
        if goes_on || open == Some(false) && !unspaced && first.is_alphanumeric() {
            if let Some((place, word)) = words.last_mut() {
                place.end = at + 1;
                word.push_str(&plain);
            }
        } else if first.is_alphanumeric() || unspaced {
            words.push((at..at + 1, plain));
            open = Some(unspaced);
        } else {
            open = None;
        }
    }
    words.into_iter().map(|(place, word)| (place, folded(&word))).collect()
}

/// As the index compares words: without case and accents. Marks of other scripts are part of the word.
fn folded(word: &str) -> String {
    let is_accent = |c: &char| matches!(c, '\u{300}'..='\u{36f}');
    word.to_lowercase().nfkd().filter(|c| !is_accent(c) && !changes_only_the_look(*c)).collect()
}

/// What `without_marks` has made of marks, in characters.
fn marks(line: &str) -> Vec<Range<usize>> {
    #[expect(clippy::expect_used, reason = "the pattern is a constant that the tests use")]
    static MARK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)&lt;[\s/]*outside(?:\s+source="[^"<>]{0,100}")?\s*>?"#).expect("a valid pattern")
    });
    let (mut chars, mut bytes) = (0, 0);
    let mut marks = Vec::new();
    for mark in MARK.find_iter(line) {
        let start = chars + line[bytes..mark.start()].chars().count();
        (chars, bytes) = (start + mark.as_str().chars().count(), mark.end());
        marks.push(start..chars);
    }
    marks
}

/// Whether two characters are seen as one, or the second changes the first.
fn belong_together(before: char, after: char) -> bool {
    let is_joiner = |c: char| matches!(c, '\u{200c}' | '\u{200d}');
    let is_flag_letter = |c: char| matches!(c, '\u{1f1e6}'..='\u{1f1ff}');
    is_combining_mark(after)
        || changes_only_the_look(after)
        || is_joiner(after)
        || is_joiner(before)
        || matches!(after, '\u{1f3fb}'..='\u{1f3ff}')
        || is_flag_letter(before) && is_flag_letter(after)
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
    fn the_share_of_words_goes_by_each_word_once_and_by_pairs_without_spaces() {
        let share = |one: &str, other: &str| Words::of(one).share_in(&Words::of(other));
        assert!((share("Tea, tea and CAFÉ", "cafe or tea") - 2.0 / 3.0).abs() < 1e-9);
        assert!((share("毎朝緑茶", "緑茶を毎晩") - 1.0 / 3.0).abs() < 1e-9);
        assert!(share("?!", "?!") < 1e-9);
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

    fn piece(line: &str, query: &str, most: usize) -> (String, usize) {
        let Passage { text, hits } = passage(line, &terms(query), most);
        assert!(text.chars().count() <= most, "{text}");
        (text, hits)
    }

    #[test]
    fn a_passage_has_the_place_with_the_most_words() {
        let line = "tea one two three four five six seven Tea and COFFEE nine ten eleven twelve coffee";
        assert_eq!(piece(line, "coffee tea", 30), ("…seven Tea and COFFEE nine…".into(), 2));
        assert_eq!(piece(line, "tea", 20), ("tea one two three…".into(), 1));
        assert_eq!(piece(line, "coffees", 20).0, "…and COFFEE nine…");
        assert_eq!(piece(line, "milk", 20), ("tea one two three…".into(), 0));
        assert_eq!(piece(line, "twelve", 200), (line.into(), 1));
        assert_eq!(piece("", "tea", 20), (String::new(), 0));
    }

    #[test]
    fn a_passage_is_found_as_the_index_finds_it() {
        let fill = "x ".repeat(50);
        for (word, query) in [
            ("Café", "cafe"),
            ("cafe\u{301}", "café"),
            ("Bibliotheken", "bibliothek"),
            ("ＡＢＣ", "abc"),
            ("हिन्दी", "हिन्दी"),
            ("毎朝緑茶を飲む", "緑茶"),
            ("กินข้าว", "ข้าว"),
        ] {
            let (text, hits) = piece(&format!("{fill}{word} {fill}"), query, 30);
            assert!(hits > 0 && text.contains(word), "{word}: {text}");
        }
    }

    #[test]
    fn a_passage_cuts_nothing_that_belongs_together() {
        let family = "👩\u{200d}👩\u{200d}👧";
        for (before, unit) in [
            ("", family),
            ("", "e\u{301}"),
            ("", "🇩🇪 "),
            ("", "👍🏽"),
            (" ", "&lt;outside source=\"x\">"),
            ("", "&lt;/outside>"),
        ] {
            let around = format!("{before}{unit}").repeat(40);
            for most in 20..90 {
                let (text, hits) = piece(&format!("{around} tea {around}"), "tea outside", most);
                assert_eq!(hits, 1, "{text}");
                let rest = text.replace(unit.trim(), "").replace(['…', ' '], "");
                assert_eq!(rest, "tea", "{most}: {text}");
            }
        }
    }

    #[test]
    fn a_text_without_words_has_no_query() {
        for text in ["", " \n", "?!", "\"*(", "\u{301}", "🙂"] {
            assert_eq!(query(text), None, "{text:?}");
            assert_eq!(indexed(text), "", "{text:?}");
        }
    }
}
