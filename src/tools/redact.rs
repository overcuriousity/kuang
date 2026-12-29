//! Keeps configured secrets out of replies and logs.

use std::ops::Range;
use std::sync::{Arc, LazyLock};

use regex::Regex;

use crate::tools::path::{UNSEEN, pattern};

const PLACEHOLDER: &str = "[API-KEY-REDACTED]";
const MIN_SECRET_CHARS: usize = 8;
/// Dummy keys that local servers accept; replacing them would mangle ordinary text.
const DUMMY_KEYS: [&str; 2] = ["llama-server", "whisper-1"];

#[derive(Clone)]
pub struct Redactor {
    /// Each secret as written and as it appears inside a JSON string.
    forms: Arc<[String]>,
}

impl Redactor {
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut forms = Vec::new();
        for secret in secrets {
            let secret = secret.trim();
            if secret.chars().count() < MIN_SECRET_CHARS || DUMMY_KEYS.contains(&secret.to_lowercase().as_str()) {
                continue;
            }
            let quoted = serde_json::Value::from(secret).to_string();
            let escaped = &quoted[1..quoted.len() - 1];
            forms.extend([secret.to_owned(), escaped.to_owned(), escaped.replace('/', "\\/")]);
        }
        forms.sort();
        forms.dedup();
        Self { forms: forms.into() }
    }

    pub fn clean(&self, text: &str) -> String {
        replaced(text, &self.found(text, 0), 0)
    }

    /// As [`Redactor::clean`], and a secret is also found with characters in it that nobody sees. For a text that is
    /// shown or saved without these, because then the secret would be whole again.
    pub fn clean_hidden(&self, text: &str) -> String {
        static HIDDEN: LazyLock<Regex> = LazyLock::new(|| pattern(&format!("[{UNSEEN}]")));
        let text = self.clean(text);
        let mut seen = String::with_capacity(text.len());
        // For each byte that is seen, where its character is in the text.
        let mut places: Vec<Range<usize>> = Vec::with_capacity(text.len());
        let mut from = 0;
        for hidden in
            HIDDEN.find_iter(&text).map(|hidden| hidden.range()).chain(std::iter::once(text.len()..text.len()))
        {
            for (at, c) in text[from..hidden.start].char_indices() {
                let start = from + at;
                places.extend(std::iter::repeat_n(start..start + c.len_utf8(), c.len_utf8()));
            }
            seen.push_str(&text[from..hidden.start]);
            from = hidden.end;
        }
        let found = self.found(&seen, 0).into_iter().map(|range| places[range.start].start..places[range.end - 1].end);
        replaced(&text, &found.collect::<Vec<_>>(), 0)
    }

    /// Without what could be the first part of a secret, for a text whose end was cut off.
    pub(super) fn without_partial_end<'a>(&self, text: &'a str) -> &'a str {
        &text[..self.unfinished(text)]
    }

    /// Without what could be the last part of a secret, for a text whose start was cut off.
    pub(super) fn without_partial_start<'a>(&self, text: &'a str) -> &'a str {
        let partial = |end: usize| self.forms.iter().any(|f| f.len() > end && f.ends_with(&text[..end]));
        let end = text.char_indices().map(|(i, c)| i + c.len_utf8()).rev().find(|end| partial(*end));
        &text[end.unwrap_or(0)..]
    }

    pub fn stream(&self) -> RedactStream {
        RedactStream { redactor: self.clone(), held: String::new(), covered: 0 }
    }

    /// Where secrets are, in order; occurrences that cross each other become one, so that no tail is left.
    /// The first `covered` bytes count as found, as they are part of a secret already replaced.
    fn found(&self, text: &str, covered: usize) -> Vec<Range<usize>> {
        let mut found = Vec::new();
        if covered > 0 {
            found.push(Range { start: 0, end: covered });
        }
        for form in self.forms.iter() {
            let step = form.chars().next().map_or(1, char::len_utf8);
            let mut from = 0;
            while let Some(position) = text[from..].find(form.as_str()) {
                let start = from + position;
                found.push(start..start + form.len());
                from = start + step;
            }
        }
        found.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(found.len());
        for next in found {
            match merged.last_mut() {
                Some(last) if next.start < last.end => last.end = last.end.max(next.end),
                _ => merged.push(next),
            }
        }
        merged
    }

    /// Where the end of `text` could still turn out to be the start of a secret.
    fn unfinished(&self, text: &str) -> usize {
        let longest = self.forms.iter().map(String::len).max().unwrap_or(0);
        text.char_indices()
            .map(|(i, _)| i)
            .skip_while(|i| text.len() - i >= longest)
            .find(|&i| self.forms.iter().any(|f| f.len() > text.len() - i && f.starts_with(&text[i..])))
            .unwrap_or(text.len())
    }
}

/// `text` with the ranges replaced; a range within the first `covered` bytes has its placeholder already.
fn replaced(text: &str, found: &[Range<usize>], covered: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for range in found.iter().take_while(|r| r.start < text.len()) {
        out.push_str(&text[done..range.start]);
        if range.start > 0 || covered == 0 {
            out.push_str(PLACEHOLDER);
        }
        done = range.end.min(text.len());
    }
    out.push_str(&text[done..]);
    out
}

/// Redaction of a reply that arrives in pieces.
pub struct RedactStream {
    redactor: Redactor,
    /// Never as long as the longest secret between two calls.
    held: String,
    /// How much of the start of `held` an earlier placeholder stands for.
    covered: usize,
}

impl RedactStream {
    /// What can be shown now that `delta` has arrived.
    pub fn push(&mut self, delta: &str) -> String {
        self.held.push_str(delta);
        let cut = self.redactor.unfinished(&self.held);
        if cut == 0 {
            return String::new();
        }
        let found = self.redactor.found(&self.held, self.covered);
        let out = replaced(&self.held[..cut], &found, self.covered);
        // A secret that reaches past the cut was replaced just now; only its length is remembered.
        self.covered = found.iter().find(|r| r.start < cut && cut < r.end).map_or(0, |r| r.end - cut);
        self.held.drain(..cut);
        out
    }

    /// The rest, once nothing more will come.
    pub fn finish(self) -> String {
        let found = self.redactor.found(&self.held, self.covered);
        replaced(&self.held, &found, self.covered)
    }
}
