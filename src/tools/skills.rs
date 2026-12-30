//! The tool `skill`: procedures that a model saves once they have worked, and reads before it does the same again.
//!
//! What is read is text that the model is meant to follow, so it is given without a mark. A judge is asked before a version
//! is saved while content from outside is in view: it could be what that wants done. A run that is given a version that no
//! judge has cleared is marked, because what it does then can come from there.

use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::engine::prompt::SkillList;
use crate::error::Error;
use crate::memory::valid::{self, SkillText};
use crate::store::changes::Kind;
use crate::store::decisions::About;
use crate::store::memories::{Asked as AskedBy, Source};
use crate::store::skills::{AddedVersion, NewVersion, Skill, SkillVersion, VersionState, Versioned};
use crate::tools::path::{without_headings, without_marks};
use crate::tools::planted::PLANTED;
use crate::tools::{Caller, Refusal, ToolOutput, Toolbox, text_arg};

const NOT_POSSIBLE: &str = "The skills cannot be reached because of an internal error; try again later.";
const NO_NAME: &str = "Give in skill_name the name of the skill to read.";
const NO_QUERY: &str = "Give in query what the skill is to be for.";
const NOTHING_FOUND: &str = "No skill was found with these words. Try others, or do without one.";
pub(super) const FOUND: &str = "The best match first. Read one with the action read before you follow it.";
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
        let done = match Asked::read(&self.cleaned(args)) {
            Ok(Asked::Add(text)) => self.save_skill(text, caller).await,
            Ok(Asked::Read(name)) => self.read_skill(&name, caller.run).await,
            Ok(Asked::Search(query)) => self.find_skills(&query, caller.run).await,
            Err(sentence) => Err(sentence.into()),
        };
        done.map_or_else(|refusal| refusal.told(caller.run, NOT_POSSIBLE), ToolOutput::done)
    }

    async fn save_skill(&self, text: SkillText, caller: Caller<'_>) -> Result<String, Refusal> {
        let judged = if caller.outside && !caller.is_approved {
            self.is_planted(&text.whole(), &self.view(caller.run).await?).await
        } else {
            None
        };
        let now = OffsetDateTime::now_utc();
        if let Some(judged) = judged.as_ref().filter(|judged| judged.decided.is_yes()) {
            self.store.save_decision(judged, About::Skill(None), Some(caller.run), now).await?;
            return Err(PLANTED.into());
        }
        let SkillText { name, summary, documentation } = text;
        let version = NewVersion {
            name,
            summary,
            documentation,
            source: if caller.scope.worker.is_some() { Source::Worker } else { Source::Chat },
            outside: caller.outside,
            asked: Some(AskedBy { run: caller.run, message: caller.message, call: caller.call.to_owned() }),
        };
        let added = if caller.is_approved {
            self.store.add_approved_version(version, now).await?
        } else {
            self.store.add_judged_version(version, judged.as_ref(), now).await?
        };
        Ok(match added {
            AddedVersion::New(version) => saved(&version),
            AddedVersion::Known(Versioned { skill, .. }) => format!("The skill {} says that already.", skill.name),
        })
    }

    async fn read_skill(&self, name: &str, run: i64) -> Result<String, Refusal> {
        if let Some(Skill { id, name, current: Some(current), .. }) = self.store.read_skill(run, name).await? {
            self.store.note_found(run, Kind::Skill, &[id]).await?;
            self.mark_if_uncleared(run, std::slice::from_ref(&current)).await?;
            let SkillVersion { version, documentation, .. } = current;
            let documentation = without_headings(&without_marks(&documentation));
            return Ok(format!("The skill {name}, version {version}:\n\n{documentation}"));
        }
        Err(format!("There is no skill {name}; look for one with the action search.").into())
    }

    async fn mark_if_uncleared(&self, run: i64, given: &[SkillVersion]) -> Result<(), Error> {
        let from_outside: Vec<i64> = given.iter().filter(|version| version.outside).map(|version| version.id).collect();
        if !from_outside.is_empty() && !self.store.uncleared_versions_among(&from_outside).await?.is_empty() {
            self.store.mark_outside(run).await?;
        }
        Ok(())
    }

    async fn find_skills(&self, query: &str, run: i64) -> Result<String, Refusal> {
        let (mut lines, mut given, mut ids) = (String::new(), Vec::new(), Vec::new());
        for found in self.search.skills(query, MOST_FOUND).await? {
            // The owner can have deleted it at this moment.
            if let Some(skill) = self.store.skill_with_id(found.item).await?.filter(Skill::is_active) {
                lines.push_str(&SkillList::line(&skill));
                ids.push(skill.id);
                given.extend(skill.current);
            }
        }
        self.store.note_found(run, Kind::Skill, &ids).await?;
        self.mark_if_uncleared(run, &given).await?;
        Ok(if lines.is_empty() { NOTHING_FOUND.to_owned() } else { format!("{FOUND}\n{lines}") })
    }
}

/// The answer to a call that has saved this version, also when it is made again.
pub(super) fn saved(Versioned { skill, version }: &Versioned) -> String {
    let (name, number) = (&skill.name, version.version);
    let in_use = skill.current.as_ref().filter(|_| skill.is_active());
    match version.state {
        VersionState::Approved if in_use.is_some_and(|current| current.id == version.id) => {
            format!("Saved as version {number} of the skill {name}.")
        }
        VersionState::Waiting | VersionState::Approved | VersionState::Rejected => {
            format!("Version {number} of the skill {name} was saved, but is not in use now.")
        }
    }
}
