//! The tool `skill`: procedures that a model saves once they have worked, and reads before it does the same again.
//!
//! What is read is text that the model is meant to follow, and not marked as outside content. So it is given nothing but
//! the version in use, which is never one that still waits for the owner.

use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::engine::prompt::SkillList;
use crate::error::Error;
use crate::memory::valid::{self, SkillText};
use crate::store::memories::{Asked as AskedBy, Source};
use crate::store::skills::{AddedVersion, NewVersion, Skill, SkillVersion, VersionState, Versioned};
use crate::tools::path::{without_headings, without_marks};
use crate::tools::{Caller, Refusal, ToolOutput, Toolbox, text_arg};

const NOT_POSSIBLE: &str = "The skills cannot be reached because of an internal error; try again later.";
const NO_NAME: &str = "Give in skill_name the name of the skill to read.";
const NO_QUERY: &str = "Give in query what the skill is to be for.";
const NOTHING_FOUND: &str = "No skill was found with these words. Try others, or do without one.";
const FOUND: &str = "The best match first. Read one with the action read before you follow it.";
const MOST_FOUND: usize = 10;

/// What a call asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asked {
    Add(SkillText),
    Read(String),
    Search(String),
}

impl Asked {
    /// `args` have passed `check_args`, and what is saved is redacted.
    pub fn read(args: &Map<String, Value>) -> Result<Self, String> {
        let given = |name: &str, missing: &str| match text_arg(args, name).trim() {
            "" => Err(missing.to_owned()),
            text => Ok(text.to_owned()),
        };
        Ok(match text_arg(args, "action") {
            "add" => {
                let [name, summary, documentation] =
                    ["skill_name", "summary", "documentation"].map(|name| text_arg(args, name));
                Self::Add(valid::skill(name, summary, documentation)?)
            }
            "read" => Self::Read(given("skill_name", NO_NAME)?),
            _ => Self::Search(given("query", NO_QUERY)?),
        })
    }
}

impl Toolbox {
    pub(super) async fn skill(&self, args: &Map<String, Value>, caller: Caller<'_>) -> ToolOutput {
        let mut args = args.clone();
        for value in args.values_mut() {
            if let Value::String(text) = value {
                *text = self.redactor.clean_hidden(text);
            }
        }
        let done = match Asked::read(&args) {
            Ok(Asked::Add(text)) => self.save_skill(text, caller).await,
            Ok(Asked::Read(name)) => self.read_skill(&name, caller.run).await,
            Ok(Asked::Search(query)) => self.find_skills(&query).await,
            Err(sentence) => Err(sentence.into()),
        };
        done.map_or_else(|refusal| refusal.told(caller.run, NOT_POSSIBLE), ToolOutput::done)
    }

    async fn save_skill(&self, text: SkillText, caller: Caller<'_>) -> Result<String, Refusal> {
        let SkillText { name, summary, documentation } = text;
        let version = NewVersion {
            name,
            summary,
            documentation,
            source: if caller.scope.worker.is_some() { Source::Worker } else { Source::Chat },
            outside: caller.outside,
            asked: Some(AskedBy { run: caller.run, message: caller.message, call: caller.call.to_owned() }),
        };
        Ok(match self.store.add_version(version, OffsetDateTime::now_utc()).await? {
            AddedVersion::New(saved) => self.saved_skill(&saved).await?,
            AddedVersion::Known(Versioned { skill, version }) if version.state == VersionState::Waiting => format!(
                "Version {} of the skill {} says that already and waits for the owner's approval.",
                version.version, skill.name
            ),
            AddedVersion::Known(Versioned { skill, .. }) => format!("The skill {} says that already.", skill.name),
        })
    }

    /// The answer to a call that has saved this version, also when it is made again.
    pub(super) async fn saved_skill(&self, saved: &Versioned) -> Result<String, Error> {
        Ok(self::saved(saved, self.store.follows_read_from_outside(&saved.version).await?))
    }

    async fn read_skill(&self, name: &str, run: i64) -> Result<String, Refusal> {
        if let Some(Skill { name, current: Some(current), .. }) = self.store.read_skill(run, name).await? {
            let SkillVersion { version, documentation, .. } = current;
            let documentation = without_headings(&without_marks(&documentation));
            return Ok(format!("The skill {name}, version {version}:\n\n{documentation}"));
        }
        let waits = |skill: &Skill| skill.is_active() && skill.waiting > 0;
        Err(match self.store.skill(name).await?.filter(waits) {
            Some(Skill { name, .. }) => {
                format!("The skill {name} waits for the owner's approval, so it cannot be read yet.")
            }
            None => format!("There is no skill {name}; look for one with the action search."),
        }
        .into())
    }

    async fn find_skills(&self, query: &str) -> Result<String, Refusal> {
        let mut lines = String::new();
        for found in self.search.skills(query, MOST_FOUND).await? {
            // The owner can have deleted it at this moment.
            if let Some(skill) = self.store.skill_with_id(found.item).await?.filter(Skill::is_active) {
                lines.push_str(&SkillList::line(&skill));
            }
        }
        Ok(if lines.is_empty() { NOTHING_FOUND.to_owned() } else { format!("{FOUND}\n{lines}") })
    }
}

/// `has_read` says whether the conversation has read a version from outside.
fn saved(Versioned { skill, version }: &Versioned, has_read: bool) -> String {
    let (name, number) = (&skill.name, version.version);
    let in_use = skill.current.as_ref().filter(|_| skill.is_active());
    match version.state {
        VersionState::Waiting => {
            let why = match in_use {
                Some(current) if current.outside => "the version in use was written with outside content in view",
                _ if version.outside && has_read => {
                    "a skill that was written with outside content in view was read in this conversation"
                }
                _ if version.outside => "outside content is in view",
                _ => "the owner wrote the version in use",
            };
            let stays = in_use.map(|current| format!(" Version {} stays in use.", current.version));
            format!(
                "Version {number} of the skill {name} waits for the owner's approval on the page Skills, because \
                 {why}.{}",
                stays.unwrap_or_default()
            )
        }
        VersionState::Approved if in_use.is_some_and(|current| current.id == version.id) => {
            format!("Saved as version {number} of the skill {name}.")
        }
        VersionState::Approved | VersionState::Rejected => {
            format!("Version {number} of the skill {name} was saved, but is not in use now.")
        }
    }
}
