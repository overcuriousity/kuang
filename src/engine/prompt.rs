//! The texts the model is given, built in or replaced by files in the data directory.

use std::io::ErrorKind;
use std::path::Path;

use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Summary;
use crate::tools::defs::{TOOL_NAMES, ToolDef};
use crate::tools::path::marked;

const HISTORY: &str = "{history}";
const OUTSIDE_SECTION: &str = "outside content";
const BASE: &str = include_str!("../../prompts/base.txt");
const FALLBACK_LANGUAGE: &str = "en";
const SEEDS: [(&str, &str); 7] = [
    ("de", include_str!("../../prompts/seed/de.txt")),
    (FALLBACK_LANGUAGE, include_str!("../../prompts/seed/en.txt")),
    ("es", include_str!("../../prompts/seed/es.txt")),
    ("fr", include_str!("../../prompts/seed/fr.txt")),
    ("it", include_str!("../../prompts/seed/it.txt")),
    ("ja", include_str!("../../prompts/seed/ja.txt")),
    ("zh", include_str!("../../prompts/seed/zh.txt")),
];

#[derive(Debug, Clone)]
pub struct Prompts {
    base: Vec<Section>,
    compaction: String,
    seeds: Vec<(&'static str, String)>,
}

/// A part of the base prompt that is left out unless the tools it speaks of are there.
#[derive(Debug, Clone)]
struct Section {
    name: String,
    requires: Vec<String>,
    text: String,
}

impl Prompts {
    /// A file in `<data_dir>/prompts/` replaces the built-in one.
    pub fn load(data_dir: &Path) -> Result<Self, Error> {
        let dir = data_dir.join("prompts");

        let path = dir.join("base.txt");
        let mut base = sections(&read(&path, BASE)?);
        if base.is_empty() {
            return Err(unusable(&path, "has no text in it; add some or remove the file"));
        }
        let known =
            |word: &&String| ["always", "tools"].contains(&word.as_str()) || TOOL_NAMES.contains(&word.as_str());
        if let Some(word) = base.iter().flat_map(|s| &s.requires).find(|word| !known(word)) {
            let what = format!("requires {word}, which is not known; use always, tools or a tool name");
            return Err(unusable(&path, &what));
        }
        // It guards against what tools bring in, so a file of the user's own cannot drop it.
        let guards = |s: &Section| s.name == OUTSIDE_SECTION && s.requires.iter().all(|word| word == "always");
        if !base.iter().any(guards) {
            base.extend(sections(BASE).into_iter().filter(guards));
        }

        let path = dir.join("compaction.txt");
        let compaction = read(&path, include_str!("../../prompts/compaction.txt"))?;
        if !compaction.contains(HISTORY) {
            return Err(unusable(&path, "lacks {history}; add it where the conversation belongs"));
        }

        let seeds = SEEDS
            .iter()
            .map(|(language, built_in)| {
                let text = read(&dir.join("seed").join(format!("{language}.txt")), built_in)?;
                Ok((*language, text))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Self { base, compaction, seeds })
    }

    pub fn system(&self, tools: &[ToolDef], now: OffsetDateTime, timezone: &str, summary: Option<&Summary>) -> String {
        let has = |name: &String| match name.as_str() {
            "always" => true,
            "tools" => !tools.is_empty(),
            name => tools.iter().any(|tool| tool.name == name),
        };
        let mut parts: Vec<String> =
            self.base.iter().filter(|s| s.requires.iter().all(has)).map(|s| s.text.clone()).collect();
        if let Some(summary) = summary {
            parts.push(format!("# Summary of the earlier conversation\n\n{}", summary_text(summary)));
        }
        // Last, so that a model server can reuse what it has cached of the text before.
        parts.push(format!("Current date and time: {}", local(now, timezone)));
        parts.join("\n\n")
    }

    pub fn seed(&self, language: &str) -> &str {
        let find = |wanted: &str| self.seeds.iter().find(|(language, _)| *language == wanted);
        find(language).or_else(|| find(FALLBACK_LANGUAGE)).map_or("", |(_, text)| text)
    }

    pub fn compaction(&self, history: &str) -> String {
        self.compaction.replace(HISTORY, history)
    }
}

/// A summary as a model is given it.
pub(super) fn summary_text(summary: &Summary) -> String {
    if summary.outside { marked("summary", &summary.content) } else { summary.content.clone() }
}

fn read(path: &Path, built_in: &str) -> Result<String, Error> {
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| unusable(path, "is not UTF-8; save it as UTF-8"))?,
        Err(e) if e.kind() == ErrorKind::NotFound => built_in.to_owned(),
        Err(e) => return Err(unusable(path, &format!("cannot be read ({e}); check its permissions"))),
    };
    let text = text.trim();
    if text.is_empty() {
        return Err(unusable(path, "is empty; add text or remove the file"));
    }
    Ok(text.to_owned())
}

fn unusable(path: &Path, what: &str) -> Error {
    Error::Config(format!("The prompt file {} {what}.", path.display()))
}

/// A line `<!-- section: name requires: a,b -->` starts a section; text before the first one is always used.
fn sections(text: &str) -> Vec<Section> {
    let mut sections = vec![Section { name: String::new(), requires: Vec::new(), text: String::new() }];
    for line in text.lines() {
        let marker = line.trim().strip_prefix("<!-- section:").and_then(|rest| rest.strip_suffix("-->"));
        if let Some(marker) = marker {
            let (name, requires) = marker.split_once("requires:").unwrap_or((marker, ""));
            let requires = requires.split(',').map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned).collect();
            sections.push(Section { name: name.trim().to_owned(), requires, text: String::new() });
        } else if let Some(section) = sections.last_mut() {
            section.text.push_str(line);
            section.text.push('\n');
        }
    }
    for section in &mut sections {
        section.text = section.text.trim().to_owned();
    }
    sections.retain(|section| !section.text.is_empty());
    sections
}

fn local(now: OffsetDateTime, timezone: &str) -> String {
    let (time, name) = zoned(now, timezone);
    format!("{} ({name}, UTC{})", time.strftime("%A, %Y-%m-%d %H:%M"), time.strftime("%:z"))
}

/// With the name of the time zone. It has passed `Settings::validate`; UTC stands in should it not have.
pub(crate) fn zoned(time: OffsetDateTime, timezone: &str) -> (jiff::ZonedDateTime, &str) {
    let (zone, name) = match jiff::tz::TimeZoneDatabase::bundled().get(timezone) {
        Ok(zone) => (zone, timezone),
        Err(_) => (jiff::tz::TimeZone::UTC, "UTC"),
    };
    (jiff::Timestamp::from_second(time.unix_timestamp()).unwrap_or_default().to_zoned_datetime(zone), name)
}
