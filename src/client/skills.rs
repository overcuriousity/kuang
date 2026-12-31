//! `kuang skills`.

use clap::Subcommand;
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use super::Error;
use super::config::Login;
use super::http::{About, Server, no_skill};
use super::memory::{Change, origin};
use super::terminal::{Screen, aligned, one_line, quoted, safe_json};

#[derive(Subcommand)]
pub enum Action {
    /// List all skills.
    List,
    /// Show a skill: the version in use, whole, and all of its versions.
    Show { name: String },
    /// Put another version in use.
    Use { name: String, version: u32 },
}

#[derive(Deserialize)]
struct Skill {
    name: String,
    state: String,
    version: Option<u32>,
    summary: Option<String>,
    source: Option<String>,
    outside: bool,
    met: u32,
    not_met: u32,
    /// Not said by an older server.
    #[serde(default)]
    suspended: Option<String>,
}

#[derive(Deserialize)]
struct Detail {
    #[serde(flatten)]
    skill: Skill,
    versions: Vec<Version>,
}

#[derive(Deserialize)]
struct Version {
    version: u32,
    state: String,
    summary: String,
    documentation: String,
    source: String,
    outside: bool,
}

pub(super) async fn skills(action: Option<Action>, json: bool) -> Result<(), Error> {
    let server = Server::new(&Login::load()?)?;
    let action = action.unwrap_or(Action::List);
    let answer = ask(&server, &action).await?;
    let mut screen = Screen::new();
    if json {
        return screen.print(&format!("{}\n", safe_json(&answer)));
    }
    let done = |answer, what: String| Ok::<_, Error>(server.understood::<Change>(answer)?.done(&what));
    screen.print(&match action {
        Action::List => listed(&server.understood::<Vec<Skill>>(answer)?),
        Action::Show { .. } => server.understood::<Detail>(answer)?.text(),
        Action::Use { name, version } => done(answer, format!("Version {version} of {name} is in use now."))?,
    })
}

async fn ask(server: &Server, action: &Action) -> Result<Value, Error> {
    let (name, version) = match action {
        Action::List => return server.learned(Method::GET, "/skills", &[], None, About::All).await,
        Action::Show { name } => {
            check_name(name)?;
            return server.learned(Method::GET, &format!("/skills/{name}"), &[], None, About::Skill(name)).await;
        }
        Action::Use { name, version } => (name, version),
    };
    check_name(name)?;
    let path = format!("/skills/{name}/versions/{version}/use");
    server.learned(Method::POST, &path, &[], None, About::Version(name, *version)).await
}

/// A name that no skill can have would lead to another address.
fn check_name(name: &str) -> Result<(), Error> {
    let is_name = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if is_name { Ok(()) } else { Err(no_skill(name)) }
}

fn listed(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return "There are no skills.\n".to_owned();
    }
    let mut rows = vec![["NAME", "STATE", "VERSION", "CONFIRMED", "SUMMARY"].map(str::to_owned)];
    rows.extend(skills.iter().map(|skill| {
        let or_none = |text: Option<String>| text.unwrap_or_else(|| "-".to_owned());
        [
            one_line(&skill.name),
            one_line(&skill.state),
            or_none(skill.version.map(|version| version.to_string())),
            or_none(skill.rate()),
            or_none(skill.summary.as_deref().map(one_line)),
        ]
    }));
    aligned(&rows)
}

impl Skill {
    /// `2 of 3`, of the runs that have read it.
    fn rate(&self) -> Option<String> {
        let runs = self.met + self.not_met;
        (runs > 0).then(|| format!("{} of {runs}", self.met))
    }
}

impl Detail {
    fn text(&self) -> String {
        let Self { skill, versions } = self;
        let name = one_line(&skill.name);
        let mut parts = Vec::new();
        let in_use = skill.version.and_then(|number| versions.iter().find(|version| version.version == number));
        parts.push(match in_use {
            Some(version) => {
                let from = origin(skill.source.as_deref().unwrap_or_default(), false);
                let mark = if skill.outside { ", with text from a web page, a file or a command" } else { "" };
                let rate = skill.rate().map(|rate| format!(", confirmed in {rate} runs")).unwrap_or_default();
                let deleted = if skill.state == "active" { "is in use" } else { "was in use until it was deleted" };
                format!(
                    "Version {} of {name} {deleted}, from {from}{mark}{rate}:\n{}",
                    version.version,
                    version.texts()
                )
            }
            None => {
                let why = skill.suspended.as_deref().map(|why| format!(" {}", one_line(why))).unwrap_or_default();
                format!("No version of {name} is in use.{why}\n")
            }
        });
        if versions.len() > 1 {
            let mut rows = vec![["VERSION", "STATE", "FROM", "SUMMARY"].map(str::to_owned)];
            rows.extend(versions.iter().map(|version| {
                let from = origin(&version.source, version.outside);
                let state = match version.state.as_str() {
                    "rejected" => "rejected",
                    _ if skill.version == Some(version.version) && skill.state == "active" => "in use",
                    _ => "not in use",
                };
                [version.version.to_string(), state.to_owned(), from, one_line(&version.summary)]
            }));
            parts.push(aligned(&rows));
        }
        parts.join("\n")
    }
}

impl Version {
    fn texts(&self) -> String {
        format!("{}\n{}", quoted(&self.summary), quoted(&self.documentation))
    }
}
