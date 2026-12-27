//! Web pages as plain text, read in one pass and without a document tree: parsers that build one take
//! minutes for a few megabytes of nested elements or of attributes.

use html_escape::decode_html_entities;
use url::Url;

/// Links are left out of the text once it is this long, and so are addresses above the second limit, so that a
/// page cannot repeat a long address for every short link.
const LINKS_UNTIL: usize = 1024 * 1024;
const MAX_LINK: usize = 1000;

/// What is between these tags is code, not text, or repeats the page for browsers without scripts.
const HIDDEN: [&str; 5] = ["script", "style", "noscript", "template", "svg"];

/// How much space goes before the next text.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Gap {
    None,
    Space,
    Line,
    Blank,
}

pub(super) fn to_text(html: &str, base: &Url) -> String {
    let mut text = Text { out: String::new(), gap: Gap::None, bullet: false, preformatted: false };
    let mut link: Option<(String, usize)> = None;
    // How long the text was when the last link or button ended.
    let mut control_end = 0;
    let mut unclosed: Vec<&str> = Vec::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        text.add(&rest[..at]);
        rest = &rest[at..];
        if rest.starts_with("<!--") {
            // The dashes that open a comment can also close it.
            rest = rest[2..].split_once("-->").map_or("", |(_, after)| after);
            continue;
        }
        let Some((tag, after)) = Tag::read(rest) else {
            text.add("<");
            rest = &rest[1..];
            continue;
        };
        rest = after;
        let name = tag.name.as_str();
        if let Some(hidden) = HIDDEN.iter().find(|h| **h == name)
            && !tag.closing
            && !tag.closes_itself
            && !unclosed.contains(hidden)
        {
            match closing_tag(rest, hidden) {
                Some(at) => rest = &rest[at..],
                None if matches!(*hidden, "script" | "style") => rest = "",
                // Remembered, so that the rest of the page is searched only once for each name.
                None => unclosed.push(hidden),
            }
            continue;
        }
        if matches!(name, "a" | "button")
            && !tag.closing
            && !text.preformatted
            && (link.is_some() || text.out.len() == control_end)
        {
            text.space(Gap::Space);
        }
        match name {
            "img" => {
                if let Some(alt) = tag.alt.filter(|alt| !alt.trim().is_empty()) {
                    // Inside preformatted text, spaces would change what it says.
                    let around = if text.preformatted { Gap::None } else { Gap::Space };
                    text.space(around);
                    text.add(alt);
                    text.space(around);
                }
            }
            "a" => {
                if let Some((address, start)) = link.take()
                    && text.out.len() > start
                    && !text.out[start..].ends_with(&address)
                {
                    text.out.push_str(&format!(" ({address})"));
                }
                if text.out.len() < LINKS_UNTIL {
                    link = tag.href.and_then(|href| address(href, base)).map(|address| (address, text.out.len()));
                }
            }
            "pre" => {
                text.space(Gap::Blank);
                text.preformatted = !tag.closing;
            }
            "li" => {
                text.space(Gap::Line);
                text.bullet = !tag.closing;
            }
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "table" | "blockquote" | "section" | "article"
            | "title" | "hr" => text.space(Gap::Blank),
            "br" | "div" | "ul" | "ol" | "tr" | "dl" | "dt" | "dd" | "header" | "footer" | "nav" | "main" | "aside"
            | "form" | "option" | "figure" | "figcaption" | "caption" | "summary" | "body" => text.space(Gap::Line),
            "td" | "th" => text.space(Gap::Space),
            _ => {}
        }
        if matches!(name, "a" | "button") && tag.closing {
            control_end = text.out.len();
        }
    }
    text.add(rest);
    text.out
}

struct Text {
    out: String,
    gap: Gap,
    /// The next text starts a list item.
    bullet: bool,
    preformatted: bool,
}

impl Text {
    fn space(&mut self, gap: Gap) {
        self.gap = self.gap.max(gap);
    }

    fn add(&mut self, html: &str) {
        if html.is_empty() {
            return;
        }
        let text = decode_html_entities(html);
        if self.preformatted {
            self.start();
            self.out.push_str(&text);
            return;
        }
        for (i, word) in text.split(char::is_whitespace).enumerate() {
            if i > 0 {
                self.space(Gap::Space);
            }
            if !word.is_empty() {
                self.start();
                self.out.push_str(word);
            }
        }
    }

    fn start(&mut self) {
        if !self.out.is_empty() {
            let breaks = self.out.bytes().rev().take(2).take_while(|b| *b == b'\n').count();
            match self.gap {
                Gap::Space if breaks == 0 => self.out.push(' '),
                Gap::Line if breaks == 0 => self.out.push('\n'),
                Gap::Blank => self.out.push_str(&"\n\n"[breaks..]),
                _ => {}
            }
        }
        self.gap = Gap::None;
        if std::mem::take(&mut self.bullet) {
            self.out.push_str("- ");
        }
    }
}

struct Tag<'a> {
    /// In lower case.
    name: String,
    closing: bool,
    closes_itself: bool,
    href: Option<&'a str>,
    alt: Option<&'a str>,
}

impl<'a> Tag<'a> {
    /// The tag at the start of `html` and what follows it; None if the `<` there is only a character.
    fn read(html: &'a str) -> Option<(Self, &'a str)> {
        let inner = html.strip_prefix('<')?;
        if inner.starts_with(['!', '?']) {
            let after = inner.split_once('>').map_or("", |(_, after)| after);
            return Some((
                Self { name: String::new(), closing: false, closes_itself: true, href: None, alt: None },
                after,
            ));
        }
        let closing = inner.starts_with('/');
        let inner = inner.strip_prefix('/').unwrap_or(inner);
        if !inner.starts_with(|c: char| c.is_ascii_alphabetic()) {
            return None;
        }
        let is_space = |c: char| c.is_ascii_whitespace();
        let (name, mut rest) = split_at(inner, |c| is_space(c) || matches!(c, '/' | '>'));
        let mut tag = Self { name: name.to_ascii_lowercase(), closing, closes_itself: false, href: None, alt: None };
        loop {
            let before = rest;
            rest = rest.trim_start_matches(|c| is_space(c) || c == '/');
            if rest.is_empty() {
                return Some((tag, ""));
            }
            if let Some(after) = rest.strip_prefix('>') {
                tag.closes_itself = before[..before.len() - rest.len()].ends_with('/');
                return Some((tag, after));
            }
            // An equals sign in front is part of the name, which also makes sure that something is taken.
            let first = rest.chars().next().map_or(0, char::len_utf8);
            let (more, after) = split_at(&rest[first..], |c| is_space(c) || matches!(c, '/' | '>' | '='));
            let attribute = &rest[..first + more.len()];
            rest = after;
            let Some(value) = rest.trim_start_matches(is_space).strip_prefix('=') else { continue };
            let value = value.trim_start_matches(is_space);
            let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
            let (value, after) = match quote {
                Some(quote) => value[1..].split_once(quote).unwrap_or((&value[1..], "")),
                None => split_at(value, |c| is_space(c) || c == '>'),
            };
            rest = after;
            if attribute.eq_ignore_ascii_case("href") {
                tag.href.get_or_insert(value);
            } else if attribute.eq_ignore_ascii_case("alt") {
                tag.alt.get_or_insert(value);
            }
        }
    }
}

fn split_at(text: &str, end: impl Fn(char) -> bool) -> (&str, &str) {
    text.split_at(text.find(end).unwrap_or(text.len()))
}

fn closing_tag(html: &str, name: &str) -> Option<usize> {
    html.match_indices("</").map(|(at, _)| at).find(|at| {
        html.as_bytes()
            .get(at + 2..at + 2 + name.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(name.as_bytes()))
    })
}

/// Where a link leads, unless that is a place on the same page or nothing that can be fetched.
fn address(href: &str, base: &Url) -> Option<String> {
    let href = decode_html_entities(href.trim());
    if href.starts_with('#') || href.len() > MAX_LINK || base.as_str().len() > MAX_LINK {
        return None;
    }
    let url = base.join(&href).ok()?;
    matches!(url.scheme(), "http" | "https").then(|| url.into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    fn text(html: &str) -> String {
        to_text(html, &"https://example.org/docs/a.html".parse().unwrap())
    }

    #[test]
    fn a_page_becomes_readable_text() {
        let html = "<!DOCTYPE html><html><head><title>Caf&eacute; &amp; Bar</title><style>p > a {}</style>\
            <script>if (a</b) '<p>'</script></head><body><!-- <p>no</p> --><h1>Menu</h1>\n<p>Tea\n  and <b>cake</b>.\
            <ul><li>one<li>two</ul><table><tr><td>a</td><td>b</td></tr><tr><td>c</td></tr></table>\
            <pre>if x:\n    y &lt; 1</pre>1 < 2<br/>end<!--> now</body>";
        let expected = "Café & Bar\n\nMenu\n\nTea and cake.\n- one\n- two\n\na b\nc\n\n\
            if x:\n    y < 1\n\n1 < 2\nend now";
        assert_eq!(text(html), expected);
    }

    #[test]
    fn links_keep_their_address() {
        let html = "<a href='../b?x=1&amp;y=2'>next</a>, <a class=x HREF=/c>this</a>, <a href='#top'>up</a>, \
            <a href='javascript:x()'>js</a>, <a href=https://example.org/d>https://example.org/d</a><a href=/e></a>";
        let expected = "next (https://example.org/b?x=1&y=2), this (https://example.org/c), up, js, \
            https://example.org/d";
        assert_eq!(text(html), expected);
    }

    #[test]
    fn images_are_replaced_by_their_description() {
        let html = "<p>See<img src=a.png alt='a &lt;b&gt; plot'>here<img src=b.png><img alt=' '>.\
            <p><a href=/home><img alt=\"Logo\"></a><pre>x<img alt=y>z</pre>";
        assert_eq!(text(html), "See a <b> plot here.\n\nLogo (https://example.org/home)\n\nxyz");
    }

    #[test]
    fn neighbouring_buttons_and_links_are_kept_apart() {
        let html = "<button>Save</button><button>Quit</button><a href='#a'>One</a><a href=/b>Two</a><a>Three</a>s <a href=/c>Five<a href=/d>Six</a> \
            (<a>four</a>)<pre><a>f</a><a>()</a></pre>";
        assert_eq!(
            text(html),
            "Save Quit One Two (https://example.org/b) Threes Five (https://example.org/c) Six (https://example.org/d) (four)\n\nf()"
        );
    }

    #[test]
    fn broken_markup_does_not_lose_the_text_before_it() {
        for (html, expected) in [
            ("a<b", "a"),
            ("a<", "a<"),
            ("a<p title='>", "a"),
            ("a<!-- b", "a"),
            ("a<script>b", "a"),
            ("a<svg>b", "ab"),
            ("a<svg/>b<svg><g>c</g></SVG>d", "abd"),
            ("a<p ==ä=ö ü>b", "a\n\nb"),
            ("</>&unknown; &#0;&#xffffffff;", "</>"),
        ] {
            assert!(text(html).starts_with(expected), "{html}: {}", text(html));
        }
    }

    #[test]
    fn hostile_pages_are_read_quickly() {
        let long = format!("https://example.org/{}/", "a".repeat(900)).parse().unwrap();
        for unit in [
            "<div>",
            "<a b>",
            "<svg>",
            "<a ",
            "<!--",
            "</",
            "<",
            "a='",
            "&",
            "&a",
            "&#",
            "<li>",
            "<a href=1>x</a>",
            "<pre>",
            "<a href=#>x",
            "<script></script>",
            "<noscript>",
            "\n",
            "<!>",
        ] {
            let html = unit.repeat((1 << 19) / unit.len());
            let started = Instant::now();
            let text = to_text(&html, &long);
            assert!(started.elapsed() < Duration::from_secs(10), "{unit}: {:?}", started.elapsed());
            assert!(text.len() < 8 << 20, "{unit}: {}", text.len());
            let attributes = to_text(&format!("<p {html}>"), &long);
            assert!(started.elapsed() < Duration::from_secs(20), "{unit}: {:?}", started.elapsed());
            assert!(attributes.len() < 8 << 20, "{unit}: {}", attributes.len());
        }
    }
}
