//! Keeps configured secrets out of replies and logs.

use std::ops::Range;
use std::sync::Arc;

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
        replaced(text, &self.found(text))
    }

    pub fn stream(&self) -> RedactStream {
        RedactStream { redactor: self.clone(), held: String::new() }
    }

    /// Where secrets are, in order; occurrences that cross each other become one, so that no tail is left.
    fn found(&self, text: &str) -> Vec<Range<usize>> {
        let mut found = Vec::new();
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

fn replaced(text: &str, found: &[Range<usize>]) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for range in found {
        out.push_str(&text[done..range.start]);
        out.push_str(PLACEHOLDER);
        done = range.end;
    }
    out.push_str(&text[done..]);
    out
}

/// Redaction of a reply that arrives in pieces.
pub struct RedactStream {
    redactor: Redactor,
    held: String,
}

impl RedactStream {
    /// What can be shown now that `delta` has arrived.
    pub fn push(&mut self, delta: &str) -> String {
        self.held.push_str(delta);
        let mut found = self.redactor.found(&self.held);
        let mut cut = self.redactor.unfinished(&self.held);
        if let Some(split) = found.iter().find(|r| r.start < cut && cut < r.end) {
            cut = split.start;
        }
        found.retain(|r| r.end <= cut);
        let out = replaced(&self.held[..cut], &found);
        self.held.drain(..cut);
        out
    }

    /// The rest, once nothing more will come.
    pub fn finish(self) -> String {
        self.redactor.clean(&self.held)
    }
}
