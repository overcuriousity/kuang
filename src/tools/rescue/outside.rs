//! Whether a call that was read from a reply is only quoted from a text from outside. The call has to stand there as the
//! model wrote it: one that it wrote in other words is its own, whatever it was asked for.

use std::collections::HashMap;
use std::sync::LazyLock;

use html_escape::decode_html_entities;
use regex::{Captures, Regex};
use unicode_normalization::UnicodeNormalization;

use super::{Rescued, VALUE_WRAPPER, pattern, value_length};
use crate::tools::path::UNSEEN;

patterns! {
    ESCAPES = r"\\+[nrt]";
    // Signs that are no letters are left out anyway, so this is about numbers. Not only at the start of a line, because
    // a quote can be wrapped differently.
    LINE_NUMBERS = r"\b[0-9]+(?:[.):|]\s|\t)";
    END_OF_COMMAND = r"\n\[exit code [0-9]+\]\s*$";
    OPENED = r"(?i)^<\s*(function|invoke)\b";
    // More than one in a row, because a character can take two.
    CODES = r"(?i)(?:\\+u[0-9a-f]{4})+";
    // The marks too, because a model may put them on where a page leaves them out. A filler counts as a letter.
    UNSEEN_OR_MARK = &format!(r"[{UNSEEN}\p{{M}}\p{{Cc}}&&[^\t\n\r]]");
    ANY_END = r"<\s*/\s*([\w:]+)\s*>|\[/(\w+)\]";
}

/// How much of the arguments a page has to have, in letters and digits, if it ends within the call.
const OF_ARGUMENTS: usize = 16;

/// Texts from outside, prepared once for all calls of a reply.
pub struct Outside(Vec<String>);

impl Outside {
    pub fn new<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
        // A mark ends the text in it, and nothing in a marked text can look like that end.
        let texts = texts.into_iter().flat_map(|text| text.split("</outside>"));
        Self(texts.map(|text| letters(&END_OF_COMMAND.replace(text, ""))).collect())
    }

    /// The calls that these texts do not have in them, and those that they have.
    pub fn split(&self, calls: Vec<Rescued>) -> (Vec<Rescued>, Vec<Rescued>) {
        // The texts from each place on where the name of a tool stands, so that they are searched once for a tool.
        let mut places: HashMap<String, Vec<(&str, usize)>> = HashMap::new();
        calls.into_iter().partition(|call| {
            let name = letters(&call.call.name);
            let places = places.entry(name.clone()).or_insert_with(|| {
                self.0.iter().flat_map(|text| text.match_indices(&name).map(|(at, _)| (text.as_str(), at))).collect()
            });
            let short = Some(shortest(call)).filter(|short| short.len() < call.source.len());
            !std::iter::once(&*call.source).chain(short).map(letters).any(|part| {
                let Some(before) = part.find(&name) else { return self.0.iter().any(|text| text.contains(&part)) };
                let least = before + name.len() + OF_ARGUMENTS;
                let mut pages = places.iter().filter_map(|(text, at)| text.get(at.checked_sub(before)?..));
                // A call that the page leaves open is ended by the reply, and what is behind the page is in it too.
                pages.any(|page| page.starts_with(&part) || page.len() >= least && part.starts_with(page))
            })
        })
    }
}

/// The JSON of a call without what is around it, and any other call up to the first tag that could be its end.
fn shortest(call: &Rescued) -> &str {
    let source = &*call.source;
    if let Some(wrapper) = VALUE_WRAPPER.find(source).filter(|wrapper| wrapper.start() == 0) {
        let body = source[wrapper.end()..].trim_start();
        if let Some(length) = value_length(body).filter(|_| body.starts_with(['{', '['])) {
            return &body[..length];
        }
    }
    let opened =
        OPENED.captures(source).and_then(|opened| opened.get(1)).map_or(&*call.call.name, |name| name.as_str());
    let ends = |end: &regex::Captures<'_>| {
        end.get(1).or_else(|| end.get(2)).is_some_and(|name| name.as_str().eq_ignore_ascii_case(opened))
    };
    ANY_END.captures_iter(source).find(ends).map_or(source, |end| &source[..end.get_match().end()])
}

/// The letters and digits of a text, without those of escapes and the numbers of lines and lists. A model that repeats
/// a text writes unusual characters in the usual form, so all that stands for the same is made the same.
fn letters(text: &str) -> String {
    // A page can have escaped what was escaped already.
    let text = decode_html_entities(text);
    let text = decode_html_entities(&*text);
    let text = CODES.replace_all(&text, |codes: &Captures<'_>| {
        let units = codes[0].split(['\\', 'u', 'U']).filter_map(|code| u16::from_str_radix(code, 16).ok());
        String::from_utf16_lossy(&units.collect::<Vec<_>>())
    });
    let text: String = text.nfkd().collect();
    // Both can have brought out an entity, and that another character in an unusual form.
    let text: String = decode_html_entities(&text).nfkd().collect();
    let text = UNSEEN_OR_MARK.replace_all(&text, "");
    let text = ESCAPES.replace_all(&text, "\n");
    let text = LINE_NUMBERS.replace_all(&text, "");
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(folded).collect()
}

/// Without the case, whatever it was. Some letters only meet in their capital form, such as the two small sigmas, and the
/// capital sharp s only through its small one.
fn folded(c: char) -> impl Iterator<Item = char> {
    c.to_lowercase().flat_map(char::to_uppercase).flat_map(char::to_lowercase)
}
