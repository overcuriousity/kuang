//! Markdown of a model as HTML. The model may repeat what a page or a file told it to say, so nothing in its text is
//! trusted: every tag below is written here, and everything else is escaped.

use std::mem::take;

use html_escape::{encode_double_quoted_attribute, encode_text};
use oc_kit::ui::{CopyButton, Html};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag};

/// Beyond these, the text is shown as it is. A short table or list can otherwise become a page no browser can hold.
const LONGEST: usize = 512 * 1024;
const LONGEST_HTML: usize = 4 * 1024 * 1024;
const DEEPEST: usize = 64;

pub fn to_html(text: &str) -> Html {
    let html = if text.len() > LONGEST { None } else { Writer::default().write(text) };
    Html::raw(html.unwrap_or_else(|| format!("<p class=\"kg-text\">{}</p>", encode_text(text))))
}

/// A tag that has been written and what has to follow it.
struct Open {
    close: &'static str,
    /// The address of a link, and where its text begins. It is shown when there is no text.
    link: Option<(String, usize)>,
}

#[derive(Default)]
struct Writer {
    out: String,
    open: Vec<Open>,
    code: Option<String>,
    columns: Vec<Alignment>,
    column: usize,
    in_head: bool,
}

impl Writer {
    /// Nothing when the text goes beyond the bounds.
    fn write(mut self, text: &str) -> Option<String> {
        for event in Parser::new_ext(text, Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH) {
            match event {
                Event::Start(tag) => {
                    let open = self.start(tag);
                    self.open.push(open);
                }
                Event::End(_) => self.end()?,
                Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => match &mut self.code {
                    Some(code) => code.push_str(&text),
                    None => self.out.push_str(&encode_text(&text)),
                },
                Event::Code(code) => {
                    self.out.push_str("<code>");
                    self.out.push_str(&encode_text(&code));
                    self.out.push_str("</code>");
                }
                Event::SoftBreak => self.out.push('\n'),
                Event::HardBreak => self.out.push_str("<br>\n"),
                Event::Rule => self.out.push_str("<hr>\n"),
                // Of extensions that are not switched on.
                Event::InlineMath(_)
                | Event::DisplayMath(_)
                | Event::FootnoteReference(_)
                | Event::TaskListMarker(_) => {}
            }
            if self.open.len() > DEEPEST || self.out.len() > LONGEST_HTML {
                return None;
            }
        }
        Some(self.out)
    }

    fn start(&mut self, tag: Tag<'_>) -> Open {
        let (tag, close) = match tag {
            Tag::Paragraph => ("<p>", "</p>\n"),
            Tag::Heading { level, .. } => match level {
                HeadingLevel::H1 => ("<h3>", "</h3>\n"),
                HeadingLevel::H2 => ("<h4>", "</h4>\n"),
                HeadingLevel::H3 => ("<h5>", "</h5>\n"),
                _ => ("<h6>", "</h6>\n"),
            },
            Tag::BlockQuote(_) => ("<blockquote>\n", "</blockquote>\n"),
            Tag::CodeBlock(CodeBlockKind::Indented | CodeBlockKind::Fenced(_)) => {
                self.code = Some(String::new());
                ("<div class=\"kg-code\"><pre tabindex=\"0\"><code>", "</div>\n")
            }
            Tag::HtmlBlock => ("<p class=\"kg-text\">", "</p>\n"),
            Tag::List(Some(first)) => {
                self.out.push_str(&format!("<ol start=\"{first}\">\n"));
                ("", "</ol>\n")
            }
            Tag::List(None) => ("<ul>\n", "</ul>\n"),
            Tag::Item => ("<li>", "</li>\n"),
            Tag::Table(columns) => {
                self.columns = columns;
                ("<div class=\"kg-table\" tabindex=\"0\"><table>\n", "</tbody></table></div>\n")
            }
            Tag::TableHead => {
                (self.in_head, self.column) = (true, 0);
                ("<thead><tr>", "</tr></thead><tbody>\n")
            }
            Tag::TableRow => {
                (self.in_head, self.column) = (false, 0);
                ("<tr>", "</tr>\n")
            }
            Tag::TableCell => {
                let right = self.columns.get(self.column) == Some(&Alignment::Right);
                self.column += 1;
                match (self.in_head, right) {
                    (true, true) => ("<th class=\"oc-num\">", "</th>"),
                    (true, false) => ("<th>", "</th>"),
                    (false, true) => ("<td class=\"oc-num\">", "</td>"),
                    (false, false) => ("<td>", "</td>"),
                }
            }
            Tag::Emphasis => ("<em>", "</em>"),
            Tag::Strong => ("<strong>", "</strong>"),
            Tag::Strikethrough => ("<del>", "</del>"),
            // The page may not load a picture from elsewhere.
            Tag::Link { link_type: LinkType::Email, dest_url, .. } => {
                // In such a link, these would begin a field of the message or an escape.
                let to = dest_url.replace('%', "%25").replace('?', "%3F").replace('&', "%26").replace('#', "%23");
                return self.link(&format!("mailto:{to}"));
            }
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => return self.link(&dest_url),
            Tag::FootnoteDefinition(_)
            | Tag::DefinitionList
            | Tag::DefinitionListTitle
            | Tag::DefinitionListDefinition
            | Tag::Superscript
            | Tag::Subscript
            | Tag::MetadataBlock(_) => ("", ""),
        };
        self.out.push_str(tag);
        Open { close, link: None }
    }

    fn link(&mut self, url: &str) -> Open {
        let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
        let allowed = ["http://", "https://", "mailto:"].iter().any(|scheme| lower.starts_with(scheme));
        if !allowed || self.open.iter().any(|open| open.link.is_some()) {
            return Open { close: "", link: None };
        }
        let href = encode_double_quoted_attribute(url);
        self.out.push_str(&format!("<a href=\"{href}\" rel=\"noopener noreferrer\">"));
        Open { close: "</a>", link: Some((url.to_owned(), self.out.len())) }
    }

    fn end(&mut self) -> Option<()> {
        let open = self.open.pop()?;
        if let Some((url, start)) = open.link
            && self.out[start..].trim().is_empty()
        {
            self.out.push_str(&encode_text(&url));
        }
        if let Some(code) = take(&mut self.code) {
            let copy = Html::from(CopyButton::new(code.as_str(), "code"));
            self.out.push_str(&encode_text(&code));
            self.out.push_str("</code></pre>");
            self.out.push_str(copy.as_str());
        }
        self.out.push_str(open.close);
        Some(())
    }
}
