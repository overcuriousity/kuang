//! An answer in Markdown as a messenger shows it, cut into parts where it is too long for one message.

use std::fmt;
use std::sync::LazyLock;

use html_escape::{encode_double_quoted_attribute, encode_text};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use regex::Regex;

use crate::tools::path::pattern;

/// The most that one message may have in Signal, in UTF-16 units.
const SIGNAL_UNITS: usize = 6_000;
/// More Markdown than this is not looked at for one message in Signal.
const SIGNAL_REACH: usize = 4 * SIGNAL_UNITS;
/// The most Markdown that one message may have in Matrix.
const MATRIX_BYTES: usize = 30_000;
/// The most that the Markdown and the HTML may have together, written as JSON. An event can have 65,536 bytes, and
/// encrypting it makes four of every three.
const MATRIX_JSON: usize = 45_000;
/// Beyond it, the HTML is the text as it is.
const DEEPEST: usize = 64;
/// A longer head of a table or first line of a code block is not repeated.
const LONGEST_HEAD: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Bold,
    Italic,
    Strikethrough,
    Monospace,
}

/// A part of a text with a style. As text it has the form of `textStyle` in signal-cli.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    /// In UTF-16 units, as the length.
    pub start: usize,
    pub length: usize,
    pub style: Style,
}

impl fmt::Display for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let style = match self.style {
            Style::Bold => "BOLD",
            Style::Italic => "ITALIC",
            Style::Strikethrough => "STRIKETHROUGH",
            Style::Monospace => "MONOSPACE",
        };
        write!(f, "{}:{}:{style}", self.start, self.length)
    }
}

/// A message for Signal, which knows no Markdown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Styled {
    pub text: String,
    pub styles: Vec<Span>,
}

pub fn signal_parts(markdown: &str) -> Vec<Styled> {
    cut_for_signal(markdown).iter().map(|part| styled(part)).collect()
}

/// Each as Markdown and as HTML.
pub fn matrix_parts(markdown: &str) -> Vec<(String, String)> {
    let with_html = |part: String| {
        let html = to_html(&part);
        (part, html)
    };
    cut_for_matrix(markdown).into_iter().map(with_html).collect()
}

/// Pieces of Markdown, each of which [`styled`] makes one message of.
pub fn cut_for_signal(markdown: &str) -> Vec<String> {
    cut(markdown, SIGNAL_REACH, |part| units(&styled(part).text) <= SIGNAL_UNITS)
}

/// Pieces of Markdown, each short enough for one message together with its [`to_html`].
pub fn cut_for_matrix(markdown: &str) -> Vec<String> {
    cut(markdown, MATRIX_BYTES, |part| json_bytes(part) + json_bytes(&to_html(part)) <= MATRIX_JSON)
}

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// At least as many as the text has in JSON.
fn json_bytes(text: &str) -> usize {
    let bytes = |byte: u8| match byte {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' => 2,
        0..0x20 => 6,
        _ => 1,
    };
    2 + text.bytes().map(bytes).sum::<usize>()
}

fn parser(markdown: &str) -> Parser<'_> {
    Parser::new_ext(markdown, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH)
}

/// The largest index up to `at` at which the text can be cut.
fn floor(text: &str, at: usize) -> usize {
    (0..=at.min(text.len())).rev().find(|at| text.is_char_boundary(*at)).unwrap_or_default()
}

/// Cuts between blocks where it can, otherwise between lines, words or characters. No part has more than `reach` bytes.
fn cut(markdown: &str, reach: usize, fits: impl Fn(&str) -> bool) -> Vec<String> {
    let fits = |part: &str| part.len() <= reach && fits(part);
    let mut rest = markdown.trim_end().trim_start_matches('\n').to_owned();
    let mut parts = Vec::new();
    while !rest.trim().is_empty() {
        if fits(&rest) {
            parts.push(rest);
            break;
        }
        // Where the blocks after that begin does not matter yet, and reading them each time would take long.
        let near = &rest[..floor(&rest, 2 * reach)];
        let blocks = blocks(near);
        let (part, left) =
            between_blocks(&rest, &blocks, &fits).unwrap_or_else(|| within(&rest, &blocks, reach, &fits));
        parts.extend(part);
        rest = left;
    }
    parts
}

/// The part before the last of these places where that fits, and where it is.
fn last_fitting(
    ends: &[usize],
    part: impl Fn(usize) -> String,
    fits: &impl Fn(&str) -> bool,
) -> Option<(usize, String)> {
    let (mut low, mut high, mut best) = (0, ends.len(), None);
    while low < high {
        let middle = (low + high) / 2;
        let candidate = part(ends[middle]);
        if fits(&candidate) {
            best = Some((ends[middle], candidate));
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    best
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    /// Its lines begin with blanks that belong to it.
    Indented,
    Table,
    Other,
}

/// The blocks that are in no other one, each with its start. What is between two of them counts for the first.
fn blocks(text: &str) -> Vec<(usize, Block)> {
    let mut blocks = Vec::new();
    let mut depth = 0_usize;
    for (event, range) in parser(text).into_offset_iter() {
        let block = match &event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => Block::Indented,
            Event::Start(Tag::Table(_)) => Block::Table,
            _ => Block::Other,
        };
        if depth == 0 && !matches!(event, Event::End(_)) {
            let line = text[..range.start].rfind('\n').map_or(0, |at| at + 1);
            blocks.push((line, block));
        }
        match event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    blocks.dedup_by_key(|(start, _)| *start);
    // What is before the first one makes no block, such as the address that a link refers to.
    if blocks.first().is_none_or(|(start, _)| *start > 0) {
        blocks.insert(0, (0, Block::Other));
    }
    blocks
}

fn between_blocks(
    rest: &str,
    blocks: &[(usize, Block)],
    fits: &impl Fn(&str) -> bool,
) -> Option<(Option<String>, String)> {
    let ends: Vec<usize> = blocks[1..].iter().map(|(start, _)| *start).collect();
    let (end, part) = last_fitting(&ends, |end| rest[..end].trim_end().to_owned(), fits)?;
    // Nothing but blank lines, or a part without anything in it.
    (!part.is_empty()).then(|| (Some(part), rest[end..].to_owned()))
}

/// Cuts the first block, which is too long for one part. No part if there was nothing but blanks up to the cut.
fn within(
    rest: &str,
    blocks: &[(usize, Block)],
    reach: usize,
    fits: &impl Fn(&str) -> bool,
) -> (Option<String>, String) {
    let block = blocks[0].1;
    let end = floor(rest, blocks.get(1).map_or(rest.len(), |(start, _)| *start).min(reach));
    let text = &rest[..end];
    let blanks = |from: usize| text[from..].len() - text[from..].trim_start().len();
    // Nothing is gained by a part that has only the first line of a code block.
    let head = match text.find('\n') {
        Some(line) if block == Block::Other && Fence::open_at_end(&text[..line]).is_some() => line + 1,
        _ => 0,
    };
    let after = head + blanks(head);
    if after == text.len() && after > head {
        return (None, left(rest, after, block));
    }
    let ends_after = |after: usize, ends: &mut dyn Iterator<Item = usize>| ends.filter(|at| *at > after).collect();
    let mut characters = text.char_indices().map(|(at, c)| at + c.len_utf8());
    let lines: Vec<usize> = ends_after(after, &mut text.match_indices('\n').map(|(at, _)| at + 1));
    let words: Vec<usize> = ends_after(after, &mut text.match_indices(' ').map(|(at, _)| at + 1));
    let single: Vec<usize> = ends_after(after, &mut characters);
    let part = |end: usize| Fence::closed(&rest[..end], block);
    let found = [&lines, &words, &single].into_iter().find_map(|ends| last_fitting(ends, part, fits));
    if let Some((end, part)) = found {
        return (Some(part), left(rest, end, block));
    }
    // Without regard to what it is, because a part that is too long could never be sent.
    let ends: Vec<usize> = ends_after(blanks(0), &mut text.char_indices().map(|(at, c)| at + c.len_utf8()));
    let plain = |end: usize| rest[..end].trim().to_owned();
    let least = ends.first().copied().unwrap_or(rest.len());
    let (end, part) = last_fitting(&ends, plain, fits).unwrap_or_else(|| (least, plain(least)));
    (Some(part), rest[end..].trim_start_matches('\n').to_owned())
}

/// What is left once everything before `end` has gone, so that it is still what it was.
fn left(rest: &str, end: usize, block: Block) -> String {
    let after = &rest[end..];
    match block {
        Block::Indented => after.to_owned(),
        Block::Table => {
            let head = rest.match_indices('\n').nth(1).map_or(0, |(at, _)| at + 1);
            if (1..=LONGEST_HEAD).contains(&head) && end > head && rest[..end].ends_with('\n') {
                format!("{}{after}", &rest[..head])
            } else {
                after.trim_start().to_owned()
            }
        }
        Block::Other => match Fence::open_at_end(&rest[..end]) {
            Some(fence) => fence.reopened(after),
            // Blanks before the first line could make code of it.
            None => after.trim_start().to_owned(),
        },
    }
}

/// The first line of a code block that goes on.
struct Fence {
    /// What is before the marks: blanks, and the signs of a quotation.
    before: String,
    marks: String,
    language: String,
}

static FENCE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^([ \t>]*(?:(?:[-*+]|[0-9]{1,9}[.)])[ \t]+[ \t>]*)*)(`{3,}|~{3,})(.*)$"));

impl Fence {
    /// That of the code block which the text ends in.
    fn open_at_end(text: &str) -> Option<Self> {
        let mut open: Option<Self> = None;
        for line in text.split('\n') {
            if let Some(fence) = &open {
                if fence.is_closed_by(line) {
                    open = None;
                }
                continue;
            }
            let Some(found) = FENCE.captures(line) else { continue };
            let (before, marks, language) = (&found[1], &found[2], found[3].trim());
            // It is repeated in each part, which has to have room for more.
            if before.len() + marks.len() > LONGEST_HEAD || marks.starts_with('`') && language.contains('`') {
                continue;
            }
            // The sign of a list is only before the first line.
            let before = before.chars().map(|c| if matches!(c, '>' | '\t') { c } else { ' ' }).collect();
            let language = if language.len() > LONGEST_HEAD { "" } else { language };
            open = Some(Self { before, marks: marks.to_owned(), language: language.to_owned() });
        }
        open
    }

    fn is_closed_by(&self, line: &str) -> bool {
        let line = line.trim_start_matches([' ', '\t', '>']).trim_end();
        line.len() >= self.marks.len()
            && line.starts_with(&self.marks)
            && line.trim_start_matches(&self.marks[..1]).is_empty()
    }

    /// The text as a part of its own.
    fn closed(text: &str, block: Block) -> String {
        if block == Block::Other
            && let Some(Self { before, marks, .. }) = Self::open_at_end(text)
        {
            return format!("{}\n{before}{marks}", text.trim_end_matches('\n'));
        }
        text.trim_end().to_owned()
    }

    /// What comes after a cut in the code block, as a code block again. One in a list is taken out of it, because its
    /// blanks mean nothing without the lines before them.
    fn reopened(&self, after: &str) -> String {
        let Self { before, marks, language } = self;
        let width = if before.contains('>') { 0 } else { before.len() };
        let mut text = if width == 0 { format!("{before}{marks}{language}\n") } else { format!("{marks}{language}\n") };
        let without_blanks = |line: &str| {
            let blanks = line.bytes().take(width).take_while(|byte| matches!(byte, b' ' | b'\t')).count();
            line[blanks..].to_owned()
        };
        let mut lines = after.split('\n').peekable();
        let mut is_empty = true;
        for line in lines.by_ref() {
            let is_last = self.is_closed_by(line);
            if is_last && is_empty {
                text.clear();
                break;
            }
            is_empty = false;
            text.push_str(&without_blanks(line));
            text.push('\n');
            if is_last {
                break;
            }
        }
        // What comes after it in the same item would be code with its blanks.
        let is_of_item = |line: &&str| line.trim().is_empty() || without_blanks(line).len() + width == line.len();
        let mut rest: Vec<String> = std::iter::from_fn(|| lines.next_if(is_of_item)).map(without_blanks).collect();
        rest.extend(lines.map(str::to_owned));
        let rest = rest.join("\n");
        text.push_str(if text.is_empty() { rest.trim_start() } else { &rest });
        text.trim_end().to_owned()
    }
}

/// The Markdown as plain text with styles. Lists, tables and the addresses of links are written out.
pub fn styled(markdown: &str) -> Styled {
    let mut writer = Plain::default();
    for event in parser(markdown) {
        writer.take(event);
    }
    let Styled { text, mut styles } = writer.done;
    if text.trim().is_empty() {
        return Styled { text: markdown.trim().to_owned(), styles: Vec::new() };
    }
    styles.retain(|span| span.length > 0);
    Styled { text, styles }
}

/// What is before each line of a quotation or an item.
struct Before {
    /// Before the first line, until that is written.
    first: Option<String>,
    others: String,
}

#[derive(Default)]
struct Plain {
    done: Styled,
    /// Of the text so far, in UTF-16 units.
    units: usize,
    before: Vec<Before>,
    /// How many line breaks have to come before what is written next.
    breaks: usize,
    /// Styles that have begun, each with its start once something is written in it.
    open: Vec<(Style, Option<usize>)>,
    /// The addresses of links, each with the place where its text begins.
    links: Vec<(String, Option<usize>)>,
    /// The number of the next item of each list, or nothing for one without numbers.
    lists: Vec<Option<u64>>,
    code: Option<String>,
    heads: Vec<String>,
    in_head: bool,
    column: usize,
    has_rows: bool,
    /// What a table cell begins with, until something is written in it.
    label: Option<String>,
    row_has_cells: bool,
}

impl Plain {
    fn put(&mut self, text: &str) {
        self.done.text.push_str(text);
        self.units += units(text);
    }

    /// At least so many line breaks before the next text.
    fn apart(&mut self, breaks: usize) {
        self.breaks = self.breaks.max(breaks);
    }

    fn begin_line(&mut self) {
        let mut line = String::new();
        for before in &mut self.before {
            line.push_str(&before.first.take().unwrap_or_else(|| before.others.clone()));
        }
        self.put(&line);
    }

    /// Puts what has to be before the next text.
    fn ready(&mut self) {
        let is_first = self.done.text.is_empty();
        if self.breaks == 0 && !is_first {
            return;
        }
        if !is_first {
            // Between two paragraphs of a quotation, but not before or after it.
            let within = self.before.iter().take_while(|before| before.first.is_none());
            let blank: String = within.map(|before| before.others.as_str()).collect();
            for _ in 1..self.breaks {
                self.put("\n");
                self.put(blank.trim_end());
            }
            self.put("\n");
        }
        self.breaks = 0;
        self.begin_line();
    }

    fn write(&mut self, text: &str) {
        if self.in_head {
            if let Some(head) = self.heads.last_mut() {
                head.push_str(text);
            }
            return;
        }
        if text.is_empty() {
            return;
        }
        self.ready();
        if let Some(label) = self.label.take() {
            self.put(&label);
            self.row_has_cells = true;
        }
        let start = self.units;
        for (_, from) in &mut self.open {
            from.get_or_insert(start);
        }
        let at = self.done.text.len();
        if let Some((_, from)) = self.links.last_mut() {
            from.get_or_insert(at);
        }
        for (number, line) in text.split('\n').enumerate() {
            if number > 0 {
                self.put("\n");
                self.begin_line();
            }
            self.put(line);
        }
    }

    fn open(&mut self, style: Style) {
        self.open.push((style, None));
    }

    fn close(&mut self) {
        if let Some((style, Some(start))) = self.open.pop() {
            self.done.styles.push(Span { start, length: self.units - start, style });
        }
    }

    fn take(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => match &mut self.code {
                Some(code) => code.push_str(&text),
                None => self.write(&text),
            },
            Event::Code(code) => {
                self.open(Style::Monospace);
                self.write(&code);
                self.close();
            }
            Event::SoftBreak | Event::HardBreak => self.write("\n"),
            Event::Rule => {
                self.apart(2);
                self.write("———");
                self.apart(2);
            }
            // Of extensions that are not switched on.
            Event::InlineMath(_) | Event::DisplayMath(_) | Event::FootnoteReference(_) | Event::TaskListMarker(_) => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.apart(2),
            Tag::Heading { .. } => {
                self.apart(2);
                self.open(Style::Bold);
            }
            Tag::BlockQuote(_) => {
                self.apart(2);
                self.before.push(Before { first: Some("> ".into()), others: "> ".into() });
            }
            // Its lines end with a break of their own.
            Tag::HtmlBlock | Tag::CodeBlock(_) => {
                self.apart(2);
                self.code = Some(String::new());
            }
            Tag::List(first) => {
                self.apart(if self.lists.is_empty() { 2 } else { 1 });
                self.lists.push(first);
            }
            Tag::Item => {
                self.apart(1);
                let sign = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}. ", *number - 1)
                    }
                    _ => "• ".to_owned(),
                };
                self.before.push(Before { others: " ".repeat(sign.chars().count()), first: Some(sign) });
            }
            Tag::Table(_) => {
                self.apart(2);
                (self.heads, self.has_rows) = (Vec::new(), false);
            }
            Tag::TableHead => self.in_head = true,
            Tag::TableRow => {
                self.apart(1);
                (self.column, self.has_rows, self.row_has_cells) = (0, true, false);
                self.before.push(Before { first: Some("• ".into()), others: "  ".into() });
            }
            Tag::TableCell if self.in_head => self.heads.push(String::new()),
            Tag::TableCell => {
                let between = if self.row_has_cells { "; " } else { "" };
                let head = self.heads.get(self.column).filter(|head| !head.is_empty());
                self.label = Some(head.map_or_else(|| between.to_owned(), |head| format!("{between}{head}: ")));
                self.column += 1;
            }
            Tag::Emphasis => self.open(Style::Italic),
            Tag::Strong => self.open(Style::Bold),
            Tag::Strikethrough => self.open(Style::Strikethrough),
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => self.links.push((dest_url.into_string(), None)),
            Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript
            | Tag::MetadataBlock(_) => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.apart(2),
            TagEnd::Heading(_) => {
                self.close();
                self.apart(2);
            }
            TagEnd::BlockQuote(_) => {
                self.before.pop();
                self.apart(2);
            }
            TagEnd::HtmlBlock => {
                let text = self.code.take().unwrap_or_default();
                self.write(text.trim_end_matches('\n'));
                self.apart(2);
            }
            TagEnd::CodeBlock => {
                let code = self.code.take().unwrap_or_default();
                self.open(Style::Monospace);
                self.write(code.trim_end_matches('\n'));
                self.close();
                self.apart(2);
            }
            TagEnd::List(_) => {
                self.lists.pop();
                self.apart(if self.lists.is_empty() { 2 } else { 1 });
            }
            TagEnd::Item | TagEnd::TableRow => {
                if self.before.last().is_some_and(|before| before.first.is_some()) {
                    self.ready();
                    let trimmed = self.done.text.trim_end().len();
                    self.units -= units(&self.done.text[trimmed..]);
                    self.done.text.truncate(trimmed);
                }
                self.before.pop();
                self.apart(1);
            }
            TagEnd::TableHead => self.in_head = false,
            TagEnd::TableCell => self.label = None,
            TagEnd::Table => {
                if !self.has_rows {
                    let heads = self.heads.join("; ");
                    self.write(&heads);
                }
                self.apart(2);
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.close(),
            TagEnd::Link | TagEnd::Image => {
                let Some((url, from)) = self.links.pop() else { return };
                match from.map(|from| self.done.text[from..].trim()) {
                    // The name of a column has no room for an address.
                    None if self.in_head => {}
                    None => self.write(&url),
                    Some(text) if text == url || url.strip_prefix("mailto:") == Some(text) => {}
                    Some(_) => self.write(&format!(" ({url})")),
                }
            }
            _ => {}
        }
    }
}

/// The Markdown as HTML that a Matrix client shows. Every tag is written here, and everything else is escaped, because
/// the model may repeat what a page told it to say.
pub fn to_html(markdown: &str) -> String {
    tagged(markdown).unwrap_or_else(|| format!("<p>{}</p>\n", encode_text(markdown)))
}

/// Nothing when it is too deep.
fn tagged(markdown: &str) -> Option<String> {
    let mut out = String::new();
    let mut open: Vec<&'static str> = Vec::new();
    let mut in_head = false;
    for event in parser(markdown) {
        match event {
            Event::Start(tag) => {
                match tag {
                    Tag::TableHead => in_head = true,
                    Tag::TableRow => in_head = false,
                    _ => {}
                }
                let (begin, end) = tags(tag, in_head, open.contains(&LINK_END));
                out.push_str(&begin);
                open.push(end);
                if open.len() > DEEPEST {
                    return None;
                }
            }
            Event::End(_) => out.push_str(open.pop()?),
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => out.push_str(&encode_text(&text)),
            Event::Code(code) => out.push_str(&format!("<code>{}</code>", encode_text(&code))),
            Event::SoftBreak => out.push('\n'),
            Event::HardBreak => out.push_str("<br>\n"),
            Event::Rule => out.push_str("<hr>\n"),
            Event::InlineMath(_) | Event::DisplayMath(_) | Event::FootnoteReference(_) | Event::TaskListMarker(_) => {}
        }
    }
    Some(out)
}

const LINK_END: &str = "</a>";

fn tags(tag: Tag<'_>, in_head: bool, in_link: bool) -> (String, &'static str) {
    let (begin, end) = match tag {
        Tag::Paragraph | Tag::HtmlBlock => ("<p>", "</p>\n"),
        Tag::Heading { level, .. } => match level {
            HeadingLevel::H1 => ("<h1>", "</h1>\n"),
            HeadingLevel::H2 => ("<h2>", "</h2>\n"),
            HeadingLevel::H3 => ("<h3>", "</h3>\n"),
            HeadingLevel::H4 => ("<h4>", "</h4>\n"),
            HeadingLevel::H5 => ("<h5>", "</h5>\n"),
            HeadingLevel::H6 => ("<h6>", "</h6>\n"),
        },
        Tag::BlockQuote(_) => ("<blockquote>\n", "</blockquote>\n"),
        Tag::CodeBlock(kind) => {
            let language = match &kind {
                CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or_default(),
                CodeBlockKind::Indented => "",
            };
            let is_name = |c: char| c.is_ascii_alphanumeric() || "+-_#.".contains(c);
            let class = if !language.is_empty() && language.chars().all(is_name) {
                format!(" class=\"language-{language}\"")
            } else {
                String::new()
            };
            return (format!("<pre><code{class}>"), "</code></pre>\n");
        }
        Tag::List(Some(first)) => return (format!("<ol start=\"{first}\">\n"), "</ol>\n"),
        Tag::List(None) => ("<ul>\n", "</ul>\n"),
        Tag::Item => ("<li>", "</li>\n"),
        Tag::Table(_) => ("<table>\n", "</tbody></table>\n"),
        Tag::TableHead => ("<thead><tr>", "</tr></thead>\n<tbody>\n"),
        Tag::TableRow => ("<tr>", "</tr>\n"),
        Tag::TableCell if in_head => ("<th>", "</th>"),
        Tag::TableCell => ("<td>", "</td>"),
        Tag::Emphasis => ("<em>", "</em>"),
        Tag::Strong => ("<strong>", "</strong>"),
        Tag::Strikethrough => ("<del>", "</del>"),
        // A client would ask for the image from wherever it is, so there is only a link to it.
        Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
            let start = dest_url.get(..8).unwrap_or(&dest_url).to_ascii_lowercase();
            if in_link || !["http://", "https://", "mailto:"].iter().any(|scheme| start.starts_with(scheme)) {
                return (String::new(), "");
            }
            return (format!("<a href=\"{}\">", encode_double_quoted_attribute(&dest_url)), LINK_END);
        }
        Tag::FootnoteDefinition(_)
        | Tag::DefinitionList
        | Tag::DefinitionListTitle
        | Tag::DefinitionListDefinition
        | Tag::Superscript
        | Tag::Subscript
        | Tag::MetadataBlock(_) => ("", ""),
    };
    (begin.to_owned(), end)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The text of each style, cut out as Signal does it.
    fn shown(styled: &Styled) -> Vec<(Style, String)> {
        let units: Vec<u16> = styled.text.encode_utf16().collect();
        let cut = |span: &Span| String::from_utf16(&units[span.start..span.start + span.length]).unwrap();
        styled.styles.iter().map(|span| (span.style, cut(span))).collect()
    }

    fn signal(markdown: &str) -> Styled {
        let mut parts = signal_parts(markdown);
        assert_eq!(parts.len(), 1);
        parts.remove(0)
    }

    fn html(markdown: &str) -> String {
        let mut parts = matrix_parts(markdown);
        assert_eq!((parts.len(), parts[0].0.as_str()), (1, markdown));
        parts.remove(0).1
    }

    #[test]
    fn styles_are_counted_in_utf_16() {
        let styled = signal("👩‍👩‍👧 é **bold *both*** ~~gone~~ `code`");
        assert_eq!(styled.text, "👩‍👩‍👧 é bold both gone code");
        let of = |style, text: &str| (style, text.to_owned());
        let expected = [
            of(Style::Italic, "both"),
            of(Style::Bold, "bold both"),
            of(Style::Strikethrough, "gone"),
            of(Style::Monospace, "code"),
        ];
        assert_eq!(shown(&styled), expected);
        assert_eq!(signal("😀 **bold**").styles[0].to_string(), "3:4:BOLD");
    }

    #[test]
    fn signal_gets_plain_text_that_reads_well() {
        for (markdown, text) in [
            ("# Moss\nIt *grows*.\n\nSlowly.", "Moss\n\nIt grows.\n\nSlowly."),
            ("- one\n- two\n  - three\n\nend", "• one\n• two\n  • three\n\nend"),
            ("3. one\n4. two\n   more", "3. one\n4. two\n   more"),
            ("- one\n\n  more\n- two", "• one\n\n  more\n\n• two"),
            ("> a\n> b\n>\n> c\n\nd", "> a\n> b\n>\n> c\n\nd"),
            ("- > a\n  > b", "• > a\n  > b"),
            ("```rust\nfn a() {\n\n    b\n}\n```\nend", "fn a() {\n\n    b\n}\n\nend"),
            ("See [the page](https://example.org/a).", "See the page (https://example.org/a)."),
            ("<https://example.org> and [](https://example.org/b)", "https://example.org and https://example.org/b"),
            ("![moss](https://example.org/m.png)", "moss (https://example.org/m.png)"),
            ("| Name | Age |\n|---|--:|\n| **Tom** | 3 |\n| Rex | |\n\nend", "• Name: Tom; Age: 3\n• Name: Rex\n\nend"),
            ("| Name | Age |\n|---|---|", "Name; Age"),
            ("a\n\n---\n\nb", "a\n\n———\n\nb"),
            ("a <b>c</b>\n\n<div>\nd\n</div>", "a <b>c</b>\n\n<div>\nd\n</div>"),
            ("-\n- a", "•\n• a"),
            // Nothing of it is seen, but an empty message cannot be sent.
            ("[a]: https://example.org", "[a]: https://example.org"),
        ] {
            assert_eq!(signal(markdown).text, text, "{markdown}");
        }
        let table = signal("| Name |\n|---|\n| **Tom** |");
        assert_eq!(shown(&table), [(Style::Bold, "Tom".to_owned())]);
        assert_eq!(shown(&signal("# Moss")), [(Style::Bold, "Moss".to_owned())]);
    }

    #[test]
    fn matrix_gets_html_in_which_nothing_of_the_model_is_a_tag() {
        for (markdown, expected) in [
            ("a **b** *c* ~~d~~ `<e>`", "<p>a <strong>b</strong> <em>c</em> <del>d</del> <code>&lt;e&gt;</code></p>\n"),
            ("# a\n\n> b", "<h1>a</h1>\n<blockquote>\n<p>b</p>\n</blockquote>\n"),
            ("2. a\n3. b", "<ol start=\"2\">\n<li>a</li>\n<li>b</li>\n</ol>\n"),
            ("- a", "<ul>\n<li>a</li>\n</ul>\n"),
            ("a\\\nb\nc", "<p>a<br>\nb\nc</p>\n"),
            ("```rust x\na < b\n```", "<pre><code class=\"language-rust\">a &lt; b\n</code></pre>\n"),
            ("```\"><b>\na\n```", "<pre><code>a\n</code></pre>\n"),
            (
                "| a |\n|---|\n| b |",
                "<table>\n<thead><tr><th>a</th></tr></thead>\n<tbody>\n<tr><td>b</td></tr>\n</tbody></table>\n",
            ),
            ("[a](https://example.org/?b=\"&c)", "<p><a href=\"https://example.org/?b=&quot;&amp;c\">a</a></p>\n"),
            ("[a](javascript:alert)", "<p>a</p>\n"),
            ("![a](https://example.org/a.png)", "<p><a href=\"https://example.org/a.png\">a</a></p>\n"),
            ("<img src=x onerror=y>", "<p>&lt;img src=x onerror=y&gt;</p>\n"),
        ] {
            assert_eq!(html(markdown), expected, "{markdown}");
        }
        let deep = ">".repeat(200) + " a";
        assert_eq!(html(&deep), format!("<p>{} a</p>\n", "&gt;".repeat(200)));
    }

    fn length(text: &str) -> usize {
        text.encode_utf16().count()
    }

    #[test]
    fn a_long_answer_is_cut_between_paragraphs() {
        let paragraph = |c: &str| c.repeat(2500);
        let text = ["a", "b", "c", "d", "e"].map(paragraph).join("\n\n");
        let parts = cut_for_signal(&text);
        let pair = |one: &str, two: &str| format!("{}\n\n{}", paragraph(one), paragraph(two));
        assert_eq!(parts, [pair("a", "b"), pair("c", "d"), paragraph("e")]);
        assert_eq!(cut_for_signal(&text), parts);
        assert_eq!(cut_for_matrix(&text), [text]);
    }

    #[test]
    fn a_code_block_that_is_cut_is_closed_and_opened_again() {
        let lines: Vec<String> = (0..900).map(|n| format!("    line {n};")).collect();
        let text = format!("Look:\n\n~~~rust\n{}\n~~~\n\nThat *is* all.", lines.join("\n"));
        let parts = cut_for_signal(&text);
        assert!(parts.len() > 2, "{}", parts.len());
        let mut found = Vec::new();
        for (number, part) in parts.iter().enumerate() {
            if number == 0 {
                assert_eq!(part, "Look:");
                continue;
            }
            let is_last = number == parts.len() - 1;
            assert!(length(part) <= 6100);
            assert!(part.starts_with("~~~rust\n"), "{part}");
            assert!(part.ends_with(if is_last { "That *is* all." } else { "\n~~~" }), "{part}");
            found.extend(part.lines().filter(|line| line.starts_with("    line")).map(str::to_owned));
            let code = to_html(part);
            assert_eq!(code.matches("<pre>").count(), 1, "{code}");
        }
        assert_eq!(found, lines);
        assert!(to_html(parts.last().unwrap()).ends_with("<p>That <em>is</em> all.</p>\n"));
    }

    #[test]
    fn a_code_block_in_a_list_is_cut_without_what_follows_becoming_code() {
        let lines: Vec<String> = (0..900).map(|n| format!("     line {n};")).collect();
        let text = format!("1.  Look:\n\n    ```\n{}\n    ```\n\n    That is all.\n\nEnd.", lines.join("\n"));
        let parts = cut_for_signal(&text);
        assert!(parts.len() > 1);
        let html = to_html(parts.last().unwrap());
        assert!(html.contains("<p>That is all.</p>") || html.contains("That is all."), "{html}");
        assert!(html.ends_with("<p>End.</p>\n"), "{html}");
        let code: String = parts.iter().map(|part| styled(part).text).collect::<Vec<_>>().join("\n");
        assert_eq!(code.lines().filter(|line| line.trim_start().starts_with("line ")).count(), 900);
        let monospace = styled(parts.last().unwrap()).styles;
        assert_eq!(monospace.len(), 1);
    }

    #[test]
    fn the_head_of_a_table_is_repeated() {
        let rows: String = (0..600).map(|n| format!("| moss {n} | {n} |\n")).collect();
        let parts = cut_for_signal(&format!("| Name | Age |\n|---|---|\n{rows}"));
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(styled(part).text.starts_with("• Name: moss "), "{part}");
        }
        let rows = parts.iter().map(|part| styled(part).text.lines().count()).sum::<usize>();
        assert_eq!(rows, 600);
    }

    #[test]
    fn whatever_the_text_is_no_part_is_too_long_and_no_word_is_lost() {
        let words: String = (0..4000).map(|n| format!("w{n} ")).collect();
        let list: String = (0..2000).map(|n| format!("- w{n}\n")).collect();
        for text in [
            words.clone(),
            list,
            format!("```\n{words}\n```"),
            format!("> {words}"),
            format!("    {words}"),
            format!("- a\n\n  ```\n  {words}\n  ```"),
            format!("[a]: https://example.org\n\n{words}"),
        ] {
            for parts in [cut_for_signal(&text), cut_for_matrix(&text)] {
                let all = parts.join(" ");
                let count = all.split_whitespace().filter(|word| word.starts_with('w')).count();
                assert_eq!(count, text.split_whitespace().filter(|word| word.starts_with('w')).count());
            }
            assert!(signal_parts(&text).iter().all(|part| length(&part.text) <= 6000), "{}", &text[..20]);
        }
        for text in [
            "😀".repeat(20_000),
            "<".repeat(50_000),
            "`".repeat(20_000),
            format!("{}{}", "\n".repeat(9), "é".repeat(40_000)),
        ] {
            let signs = |text: &str| text.chars().filter(|c| *c != '\n').count();
            assert!(signal_parts(&text).iter().all(|part| length(&part.text) <= 6000));
            assert_eq!(cut_for_signal(&text).iter().map(|part| signs(part)).sum::<usize>(), signs(&text));
            let size = |text: &str| serde_json::to_string(text).unwrap().len();
            for (body, html) in matrix_parts(&text) {
                assert!(body.len() <= 30_000 && size(&body) + size(&html) <= 45_000);
            }
        }
        assert_eq!(cut_for_signal(" \n"), [""; 0]);
    }

    /// The same on every run.
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, most: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % most as u64) as usize
        }
    }

    /// What is repeated in several parts is in capitals here.
    fn odd_text(dice: &mut Dice) -> String {
        const PIECES: [&str; 34] = [
            "moss ",
            "fern",
            "\n",
            "\n\n",
            "   ",
            "      ",
            "\t",
            "> ",
            ">",
            "- ",
            "1. ",
            "```",
            "```RUST\n",
            "~~~\n",
            "````",
            "\n```\n",
            "\n> ```X\n> a\n",
            "| A | B |\n|---|---|\n",
            "| a | b |\n",
            "|",
            "**",
            "_",
            "~~",
            "`",
            "[a](https://b.c/d)",
            "![",
            "](",
            "<div>",
            "&amp;",
            "\\",
            "😀",
            "é",
            "# ",
            "\n---\n",
        ];
        let mut text = String::new();
        for _ in 0..1 + dice.below(12) {
            let piece = PIECES[dice.below(PIECES.len())];
            let times = [1, 1, 3, 40, 700, 7_000, 31_000][dice.below(7)];
            let longest = 70_000 / piece.len();
            text.push_str(&piece.repeat(times.min(longest)));
        }
        text
    }

    #[test]
    fn of_odd_texts_no_part_is_too_long_or_empty_and_nothing_is_lost() {
        let words = |text: &str| text.chars().filter(|c| c.is_lowercase() || *c == '😀').collect::<String>();
        let size = |text: &str| serde_json::to_string(text).unwrap().len();
        let mut dice = Dice(0x5eed_1234_5678_9abc);
        let mut texts: Vec<String> = (0..30).map(|_| odd_text(&mut dice)).collect();
        texts.push(format!("{}```{}\n{}", "> ".repeat(4_000), "X".repeat(400), "a ".repeat(9_000)));
        texts.push(format!("> ```{}\n> {}", "x".repeat(9_000), "a ".repeat(9_000)));
        texts.push(format!("```\n{}a{}\n```", " ".repeat(40_000), "\n".repeat(40_000)));
        texts.push(format!("{}a", " \n".repeat(40_000)));
        for (number, text) in texts.iter().enumerate() {
            let signal = cut_for_signal(text);
            let matrix = cut_for_matrix(text);
            for part in &signal {
                let units = length(&styled(part).text);
                assert!((1..=6_000).contains(&units), "{number}: {units}");
            }
            for part in &matrix {
                assert!(!part.trim().is_empty() && part.len() <= 30_000, "{number}: {}", part.len());
                assert!(size(part) + size(&to_html(part)) <= 45_000, "{number}");
            }
            assert!(signal.len().max(matrix.len()) < 400, "{number}");
            for parts in [signal, matrix] {
                assert!(words(&parts.concat()) == words(text), "{number}");
            }
        }
    }
}
