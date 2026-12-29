//! `kuang skills`.

use clap::Subcommand;
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;

use super::Error;
use super::config::Login;
use super::http::{About, Server, no_skill};
use super::memory::{Change, origin, reason};
use super::terminal::{Screen, aligned, one_line, quoted, safe_json};

#[derive(Subcommand)]
pub enum Action {
    /// List all skills.
    List,
    /// Show a skill: the versions that wait for your approval, whole, then the one in use.
    Show { name: String },
    /// Approve a version that waits and put it in use. Its number stands for the text that was shown.
    Approve {
        name: String,
        version: u32,
        /// The version in use that it was compared with, or 0 for none. If another one is in use by now, nothing is
        /// approved.
        #[arg(long, value_name = "VERSION")]
        in_use: Option<u32>,
    },
    /// Reject a version that waits.
    Reject { name: String, version: u32 },
    /// Put an approved version in use.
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
    waiting: u32,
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
    why: Option<String>,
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
        Action::Approve { name, version, .. } => {
            done(answer, format!("Approved version {version} of {name}, which is in use now."))?
        }
        Action::Reject { name, version } => done(answer, format!("Rejected version {version} of {name}."))?,
        Action::Use { name, version } => done(answer, format!("Version {version} of {name} is in use now."))?,
    })
}

async fn ask(server: &Server, action: &Action) -> Result<Value, Error> {
    let (name, version, what) = match action {
        Action::List => return server.learned(Method::GET, "/skills", &[], None, About::All).await,
        Action::Show { name } => {
            check_name(name)?;
            return server.learned(Method::GET, &format!("/skills/{name}"), &[], None, About::Skill(name)).await;
        }
        Action::Approve { name, version, .. } => (name, version, "approve"),
        Action::Reject { name, version } => (name, version, "reject"),
        Action::Use { name, version } => (name, version, "use"),
    };
    check_name(name)?;
    let path = format!("/skills/{name}/versions/{version}/{what}");
    let in_use = match action {
        Action::Approve { in_use: Some(in_use), .. } => Some(in_use.to_string()),
        _ => None,
    };
    let query: Vec<(&str, &str)> = in_use.iter().map(|in_use| ("in_use", in_use.as_str())).collect();
    server.learned(Method::POST, &path, &query, None, About::Version(name, *version)).await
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
    let mut text = String::new();
    for Skill { name, waiting, .. } in skills.iter().filter(|skill| skill.waiting > 0) {
        let versions = if *waiting == 1 { "1 version" } else { &format!("{waiting} versions") };
        let wait = if *waiting == 1 { "waits" } else { "wait" };
        let line = format!("{versions} of {name} {wait} for your approval; read with `kuang skills show {name}`.");
        text.push_str(&format!("{}\n", one_line(&line)));
    }
    if !text.is_empty() {
        text.push('\n');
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
    text.push_str(&aligned(&rows));
    text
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
        let waiting = versions.iter().filter(|version| version.state == "waiting" && skill.state == "active");
        let mut parts: Vec<String> = waiting.map(|version| version.whole(&name, skill.version)).collect();
        let in_use = skill.version.and_then(|number| versions.iter().find(|version| version.version == number));
        parts.push(match in_use {
            Some(version) => {
                let from = one_line(skill.source.as_deref().unwrap_or_default());
                let mark = if skill.outside { ", with text from a web page, a file or a command" } else { "" };
                let rate = skill.rate().map(|rate| format!(", confirmed in {rate} runs")).unwrap_or_default();
                let deleted = if skill.state == "active" { "is in use" } else { "was in use until it was deleted" };
                format!(
                    "Version {} of {name} {deleted}, from {from}{mark}{rate}:\n{}",
                    version.version,
                    version.texts()
                )
            }
            None => format!("No version of {name} is in use.\n"),
        });
        if versions.len() > 1 {
            let mut rows = vec![["VERSION", "STATE", "FROM", "SUMMARY"].map(str::to_owned)];
            rows.extend(versions.iter().map(|version| {
                let from = origin(&version.source, version.outside);
                [version.version.to_string(), one_line(&version.state), from, one_line(&version.summary)]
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

    /// With all that is approved, and the version in use, which is shown too.
    fn whole(&self, name: &str, in_use: Option<u32>) -> String {
        let (number, in_use) = (self.version, in_use.unwrap_or(0));
        format!(
            "Version {number} of {name} waits for your approval{}:\n{}Approve it with `kuang skills approve {name} \
             {number} --in-use {in_use}`, or reject it with `kuang skills reject {name} {number}`.\n",
            reason(self.why.as_deref()),
            self.texts()
        )
    }
}
