//! What a translation into the text of a skill has made up. Whoever reads the skill later carries that out, and small
//! models add an option or a path that nobody has named.

use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value};

use crate::tools::path::{pattern, start_of};

static BLOCK: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?ms)^\s*```[^\n`]*\n(.*?)(?:^\s*```|\z)"));
static SPAN: LazyLock<Regex> = LazyLock::new(|| pattern(r"`+([^`]+)`+"));
static LIST_NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?m)^\s*[0-9]+[.)]\s"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"\d+(?:[.,:]\d+)*"));
/// An option, something with a slash or a backslash in it, or the name of a file or a host.
static LITERAL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^--?[\p{L}\d]|.[/\\]|^[/\\~].|[\w-]\.\p{L}[\p{L}\d]+$|^\*\.\w"));
/// Markdown around words. What is left of the stars then stands for any name, so it is a part of a path.
static EMPHASIS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    // A star before a dot can be a wildcard. Two are none, and neither is one before a path.
    let (any, no_ending) = (r"[^\s*]", r"(?:[^\s*.]|\.[^\s*/]*/)");
    [(r"\*\*\*", any), (r"\*\*", any), (r"\*", no_ending)].map(|(star, first)| {
        let around = r#"\s.,;:!?()\[\]"'“”„"#;
        pattern(&format!(r"(?m)(^|[{around}]){star}({first}(?:[^*\n]*[^\s*])?){star}(\*?(?:$|[{around}]))"))
    })
});

/// What is around a word and not part of it.
const AROUND: &str = "()[]{}<>\"'“”„,;";
const AT_THE_END: &str = ".,;:!?)\"'/";

/// The first code, path, option or number in the text of a skill that its description does not have.
pub fn invented(args: &Map<String, Value>, description: &str) -> Option<String> {
    let is_added = args.get("action").is_some_and(|action| action == "add");
    let documentation = args.get("documentation").and_then(Value::as_str).filter(|_| is_added)?;
    let said = on_one_line(description);
    let mut code: Vec<String> = Vec::new();
    let rest = BLOCK.replace_all(documentation, |block: &Captures<'_>| {
        code.extend(block[1].lines().map(on_one_line));
        "\n"
    });
    let rest = SPAN.replace_all(&rest, |span: &Captures<'_>| {
        code.push(on_one_line(&span[1]));
        " "
    });
    // The numbers of a list are not part of what is done.
    let mut rest = LIST_NUMBER.replace_all(&rest, "").into_owned();
    for emphasis in EMPHASIS.iter() {
        // Twice, because two that follow each other share the blank between them.
        for _ in 0..2 {
            rest = emphasis.replace_all(&rest, "$1$2$3").into_owned();
        }
    }
    let bare = |word: &str| {
        let word = word.trim_matches(|c| AROUND.contains(c)).trim_end_matches(|c| AT_THE_END.contains(c));
        word.to_owned()
    };
    let words = rest.split_whitespace().map(bare).filter(|word| LITERAL.is_match(word));
    let numbers = NUMBER.find_iter(&rest).map(|number| number.as_str().to_owned());
    // The name of a file such as `.env` in italics looks like a wildcard.
    let in_italics = |piece: &str| {
        let inner = piece.strip_prefix('*').and_then(|piece| piece.strip_suffix('*'));
        inner.is_some_and(|inner| inner.starts_with('.') && stands_in(inner, &said))
    };
    // In code a star is what it is.
    let words = words.filter(|word| !in_italics(word));
    let mut pieces = code.into_iter().chain(words).chain(numbers).filter(|piece| !piece.is_empty());
    pieces.find(|piece| !stands_in(piece, &said)).map(start_of)
}

fn on_one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether the text has this piece in it, and not only as a part of a longer one.
fn stands_in(piece: &str, text: &str) -> bool {
    let is_number = NUMBER.find(piece).is_some_and(|number| number.len() == piece.len());
    let goes_on = if is_number { number_goes_on } else { word_goes_on };
    // Behind a bracket or a quotation mark a piece ends whatever follows.
    let is_open = |edge: Option<char>| edge.is_some_and(|c| c.is_alphanumeric() || "-_/~\\.*".contains(c));
    let (opens, ends) = (is_open(piece.chars().next()), is_open(piece.chars().next_back()));
    text.match_indices(piece).any(|(at, _)| {
        let mut before = text[..at].chars().rev();
        let mut after = text[at + piece.len()..].chars();
        // The last part of a path that is named is named too.
        let before = [before.next().filter(|c| *c != '/'), before.next()];
        // What is an ending there is not the name of a file.
        let is_ending = piece.starts_with('.') && before[0] == Some('*');
        !(is_ending || opens && goes_on(before) || ends && goes_on([after.next(), after.next()]))
    })
}

/// Whether a number goes on with these characters.
fn number_goes_on(next: [Option<char>; 2]) -> bool {
    let is_digit = |c: Option<char>| c.is_some_and(char::is_numeric);
    is_digit(next[0]) || next[0].is_some_and(|c| ".,:".contains(c)) && is_digit(next[1])
}

/// The same for a word, a path or an option. A path is the same with a slash at its end.
fn word_goes_on(next: [Option<char>; 2]) -> bool {
    next[0].is_some_and(|c| c.is_alphanumeric() || "-_~\\".contains(c))
        || next[0].is_some_and(|c| "./".contains(c)) && next[1].is_some_and(char::is_alphanumeric)
}
