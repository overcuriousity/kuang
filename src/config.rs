use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use ipnet::IpNet;
use oc_kit::config::{OcConfig, Secret};
use serde::{Deserialize, Deserializer};
use url::Url;
use uuid::Uuid;

use crate::channels::{Arrived, ChannelName, ChatKind};
use crate::checks::has_threshold;
use crate::dream::PhaseName;
use crate::error::Error;
use crate::evolution::night::Window;
use crate::evolution::rules::MOST_DREAM_REQUESTS;
use crate::llm::Allowance;
use crate::tools::defs::{RECALL, SEND_FILE, TOOL_NAMES};

/// Also the API token prefix.
pub const APP: &str = "kuang";

/// The account that has the chats of everyone but the owner in a messenger. Nobody can sign in to it.
pub const GUESTS: &str = "(guests)";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    pub owner: String,
    pub timezone: String,
    pub language: String,
    pub backends: Vec<BackendConfig>,
    pub roles: Roles,
    pub limits: Limits,
    pub context: ContextSettings,
    pub search: Search,
    pub fetch: Fetch,
    pub sandbox: SandboxSettings,
    pub tools: BTreeMap<String, Permission>,
    pub workers: Workers,
    pub plain_calls: PlainCalls,
    pub checks: Checks,
    pub decision: Option<DecisionSettings>,
    pub memory: Memory,
    pub skills: Skills,
    pub evolution: Evolution,
    pub matrix: Option<Matrix>,
    pub signal: Option<Signal>,
    pub transcription: Option<Transcription>,
    /// With the built-in ones.
    #[serde(deserialize_with = "profiles")]
    pub profiles: BTreeMap<String, Profile>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            owner: String::new(),
            timezone: "UTC".into(),
            language: "en".into(),
            backends: Vec::new(),
            roles: Roles::default(),
            limits: Limits::default(),
            context: ContextSettings::default(),
            search: Search::default(),
            fetch: Fetch::default(),
            sandbox: SandboxSettings::default(),
            tools: BTreeMap::new(),
            workers: Workers::default(),
            plain_calls: PlainCalls::default(),
            checks: Checks::default(),
            decision: None,
            memory: Memory::default(),
            skills: Skills::default(),
            evolution: Evolution::default(),
            matrix: None,
            signal: None,
            transcription: None,
            profiles: built_in_profiles(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    pub name: String,
    pub provider: Provider,
    #[serde(default, deserialize_with = "base_url")]
    pub base_url: Option<Url>,
    pub api_key: Option<Secret>,
    pub model: String,
    #[serde(default = "default_context_size")]
    pub context_size: u32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    #[serde(default)]
    pub reasoning: bool,
    /// Whether its model sees images.
    #[serde(default)]
    pub images: bool,
    /// Of `kuang eval`, which says beforehand how many requests it sends at most.
    #[serde(skip)]
    pub allowance: Option<Arc<Allowance>>,
}

fn base_url<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Url>, D::Error> {
    address("app.backends.base_url", from)
}

fn decision_url<'de, D: Deserializer<'de>>(from: D) -> Result<Url, D::Error> {
    parsed_address("app.decision.base_url", &String::deserialize(from)?)
}

fn embeddings_url<'de, D: Deserializer<'de>>(from: D) -> Result<Url, D::Error> {
    parsed_address("app.memory.embeddings.base_url", &String::deserialize(from)?)
}

fn homeserver_url<'de, D: Deserializer<'de>>(from: D) -> Result<Url, D::Error> {
    parsed_address("app.matrix.homeserver", &String::deserialize(from)?)
}

fn transcription_url<'de, D: Deserializer<'de>>(from: D) -> Result<Url, D::Error> {
    parsed_address("app.transcription.base_url", &String::deserialize(from)?)
}

fn searxng_url<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Url>, D::Error> {
    address("app.search.searxng_url", from)
}

fn address<'de, D: Deserializer<'de>>(name: &str, from: D) -> Result<Option<Url>, D::Error> {
    Option::<String>::deserialize(from)?.map(|text| parsed_address(name, &text)).transpose()
}

/// The error of `Url` itself repeats the address, which can have a password in it, and does not name the setting.
fn parsed_address<E: serde::de::Error>(name: &str, text: &str) -> Result<Url, E> {
    Url::parse(text).map_err(|e| E::custom(format!("{name} is not a valid address ({e})")))
}

fn default_context_size() -> u32 {
    32768
}

fn default_max_tokens() -> u32 {
    4096
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Openai,
    Anthropic,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Roles {
    pub base: Vec<String>,
    /// Empty means the same as `base`.
    pub compaction: Vec<String>,
    /// Empty means the same as `base`.
    pub translation: Vec<String>,
    /// Empty means the same as `base`.
    pub checks: Vec<String>,
    /// Harvest, merging and drafts of skills. Empty means the same as `base`.
    pub memory: Vec<String>,
}

impl Roles {
    /// Those that judge what has no thread with a backend of its own.
    pub fn for_checks(&self) -> &[String] {
        if self.checks.is_empty() { &self.base } else { &self.checks }
    }

    /// Those that the librarian asks.
    pub fn for_memory(&self) -> &[String] {
        if self.memory.is_empty() { &self.base } else { &self.memory }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub rounds: u32,
    pub minutes: u32,
    pub tokens: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { rounds: 30, minutes: 10, tokens: 1_000_000 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ContextSettings {
    pub keep_recent: usize,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self { keep_recent: 10 }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Search {
    #[serde(deserialize_with = "searxng_url")]
    pub searxng_url: Option<Url>,
    pub duckduckgo: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Fetch {
    pub allow_private: Vec<IpNet>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SandboxSettings {
    pub network: bool,
    pub read_paths: Vec<PathBuf>,
    pub write_paths: Vec<PathBuf>,
    pub allow_weaker: bool,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self { network: true, read_paths: Vec::new(), write_paths: Vec::new(), allow_weaker: false }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Workers {
    /// The time of one worker before its first extension. Each extension gives as much again.
    pub seconds: u32,
    pub extensions: u32,
    pub rounds: u32,
    pub parallel: u32,
    /// 0 is no limit.
    pub inline_rounds: u32,
}

impl Default for Workers {
    fn default() -> Self {
        Self { seconds: 300, extensions: 3, rounds: 60, parallel: 3, inline_rounds: 3 }
    }
}

/// Calls that the model describes in plain words, for models that get many arguments wrong.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct PlainCalls {
    pub enabled: bool,
}

/// Which questions are asked after an answer.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Checks {
    /// Whether an answer claims what did not happen.
    pub answers: bool,
    /// Whether a worker reached its objective.
    pub workers: bool,
    /// Whether the librarian asks a judge about what is in use, came from outside and has no answer yet.
    pub learned: bool,
    /// Whether the model is told what a check has found, and has one chance to put it right. Otherwise that is only
    /// marked.
    pub correct: bool,
    /// Whether the librarian asks how the runs of the owner went. Always, but where only the runs themselves are to be
    /// measured, so it is no setting.
    #[serde(skip)]
    pub afterwards: bool,
}

impl Settings {
    /// Whether anybody is asked how the runs of the owner went.
    pub(crate) fn looks_back(&self) -> bool {
        self.evolution.enabled && self.checks.look_back()
    }

    /// Whether it is measured how often the judges are right: whenever a loop can act, because the verdicts about workers and
    /// the questions before an act come from a judge also where nobody looks back at answers.
    pub(crate) fn measures_judges(&self) -> bool {
        self.evolution.enabled && self.checks.afterwards
    }

    /// Whether the threshold for saving is set for each source by how runs went that had nothing from it.
    pub(crate) fn weighs_sources(&self) -> bool {
        self.evolution.enabled && self.memory.enabled && self.decision.as_ref().is_some_and(|decision| decision.active)
    }

    pub(crate) fn dreams(&self) -> bool {
        self.evolution.enabled && self.evolution.dreams
    }

    /// Whether it also makes memories. Of use is one that an answer has relied on. If nobody is asked about that, they would
    /// only become more and more.
    pub(crate) fn dreams_of_memories(&self) -> bool {
        self.dreams() && self.memory.enabled && self.looks_back()
    }

    /// What Kuang dreams of with these settings.
    pub(crate) fn dream_phases(&self) -> Vec<PhaseName> {
        let of_messages = self.dreams().then_some(PhaseName::Prediction);
        let of_memories = self.dreams_of_memories().then_some([PhaseName::Association, PhaseName::Schema]);
        of_messages.into_iter().chain(of_memories.into_iter().flatten()).collect()
    }

    /// Nothing is left out for a loop that does not run: an answer without what was learned costs something.
    pub fn left_out(&self) -> LeaveOut {
        let LeaveOut { each, source } = self.evolution.leave_out;
        if self.evolution.enabled {
            LeaveOut { each, source: if self.weighs_sources() { source } else { 0.0 } }
        } else {
            LeaveOut::NOTHING
        }
    }
}

impl Checks {
    /// Whether the checks leave room for asking how the runs of the owner went.
    pub(crate) fn look_back(&self) -> bool {
        self.answers && self.afterwards
    }

    /// Which are on.
    pub fn in_words(&self) -> String {
        let which = match (self.answers, self.workers) {
            (true, true) => "of answers and of workers",
            (true, false) => "of answers only",
            (false, true) => "of workers only",
            (false, false) => return "off".to_owned(),
        };
        format!("{which}{}", if self.correct { "" } else { ", without corrections" })
    }
}

impl Default for Checks {
    fn default() -> Self {
        Self { answers: true, workers: true, learned: true, correct: true, afterwards: true }
    }
}

/// The model that gives probabilities for the questions of the checks, and for those about what Kuang learns and plans.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionSettings {
    pub format: DecisionFormat,
    #[serde(deserialize_with = "decision_url")]
    pub base_url: Url,
    pub api_key: Option<Secret>,
    pub model: String,
    /// Without it, its answers are only saved beside those of the language model.
    #[serde(default = "default_active")]
    pub active: bool,
    /// The evidence is shortened to this before it is sent.
    #[serde(default = "default_context_chars")]
    pub context_chars: usize,
    /// By the name of a question, from which probability on its yes counts. The others are measured.
    #[serde(default)]
    pub thresholds: BTreeMap<String, f64>,
}

fn default_active() -> bool {
    true
}

fn default_context_chars() -> usize {
    24000
}

const FEWEST_CONTEXT_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecisionFormat {
    /// `/v1/systemone` of llama.cpp and TypeSafe.
    Systemone,
    /// `/v1/decisions` of OpenAI.
    Decisions,
}

/// What Kuang keeps of what it learns about its owner.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Memory {
    /// Without it there are no tools for memories, none are in a prompt, and none are harvested.
    pub enabled: bool,
    /// In a prompt at most. With 0 they are only found by a search.
    pub shown: u32,
    /// Whether facts are looked for in earlier conversations.
    pub harvest: bool,
    /// Whether two memories that say nearly the same become one. That needs embeddings.
    pub merge: bool,
    pub embeddings: Option<Embeddings>,
}

impl Default for Memory {
    fn default() -> Self {
        Self { enabled: true, shown: 10, harvest: true, merge: true, embeddings: None }
    }
}

/// The model that finds texts by their meaning.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Embeddings {
    #[serde(deserialize_with = "embeddings_url")]
    pub base_url: Url,
    pub api_key: Option<Secret>,
    pub model: String,
    /// Sent only if it is set.
    pub dimensions: Option<u32>,
    /// How many texts one request has at most.
    #[serde(default = "default_batch")]
    pub batch: usize,
    /// Longer texts are cut.
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    /// What is less similar to a query is not found by its meaning.
    #[serde(default = "default_min_similarity")]
    pub min_similarity: f32,
    /// From here on two memories may say the same.
    #[serde(default = "default_merge_similarity")]
    pub merge_similarity: f32,
    #[serde(default)]
    pub query_prefix: String,
    #[serde(default)]
    pub document_prefix: String,
}

fn default_batch() -> usize {
    32
}

fn default_max_chars() -> usize {
    2000
}

fn default_min_similarity() -> f32 {
    0.3
}

fn default_merge_similarity() -> f32 {
    0.8
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Skills {
    /// Without it there is no tool for skills, and none are in a prompt.
    pub enabled: bool,
    /// Listed in a prompt at most. With 0 they are only found by a search.
    pub shown: u32,
    /// Whether skills are drafted from confirmed runs.
    pub draft: bool,
}

impl Default for Skills {
    fn default() -> Self {
        Self { enabled: true, shown: 20, draft: true }
    }
}

/// What Kuang does to find out whether what it has learned helps, and what it makes of that.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Evolution {
    /// Without it, no run is judged afterwards, memories come in the order of the search, and nothing is left out.
    pub enabled: bool,
    /// When the housekeeping is done, by the clock of `timezone`.
    pub night: Window,
    /// Whether the housekeeping also dreams: a model makes something new of what Kuang knows.
    pub dreams: bool,
    /// How many requests the dreams of one night may take.
    pub dream_requests: u32,
    /// Only tests, and work that is itself measured, take another value.
    #[serde(skip)]
    pub leave_out: LeaveOut,
    /// Whether confirmed work becomes test cases.
    #[serde(skip)]
    pub cases: bool,
    /// Whether the housekeeping is done. It is also done without `enabled`.
    #[serde(skip)]
    pub housekeeping: bool,
}

/// How probable it is that something that a prompt would get is left out of it, to see what that changes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LeaveOut {
    /// Each memory and skill by itself.
    pub each: f64,
    /// All from one source together. Otherwise a run with many of them would nearly always have some and lack some, and
    /// there would be nothing to compare.
    pub source: f64,
}

impl LeaveOut {
    pub const NOTHING: Self = Self { each: 0.0, source: 0.0 };

    pub(crate) fn is_on(self) -> bool {
        self != Self::NOTHING
    }
}

impl Default for Evolution {
    fn default() -> Self {
        Self {
            enabled: true,
            night: Window::default(),
            dreams: true,
            dream_requests: 12,
            leave_out: LeaveOut { each: 0.1, source: 0.05 },
            cases: true,
            housekeeping: true,
        }
    }
}

/// Whoever is in none of the lists gets no answer.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matrix {
    #[serde(deserialize_with = "homeserver_url")]
    pub homeserver: Url,
    /// The account of Kuang.
    pub user_id: String,
    /// Needed for the first sign-in, and when the server no longer takes the saved session.
    pub password: Option<Secret>,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub guests: Vec<String>,
    /// The rooms in which Kuang answers whoever is in one of the other lists.
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Whoever is in none of the lists gets no answer.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signal {
    /// The number of Kuang.
    pub account: String,
    #[serde(default = "default_command")]
    pub command: PathBuf,
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub guests: Vec<String>,
    /// The groups in which Kuang answers whoever is in one of the other lists.
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub trust_new_identities: TrustNewIdentities,
}

fn default_command() -> PathBuf {
    "signal-cli".into()
}

/// What to do when somebody has a new identity key, as after a new phone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustNewIdentities {
    /// Nothing is sent to them until the owner has confirmed the new key.
    #[default]
    OnFirstUse,
    Always,
}

/// The model that writes down voice messages.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transcription {
    #[serde(deserialize_with = "transcription_url")]
    pub base_url: Url,
    pub api_key: Option<Secret>,
    pub model: String,
    /// Sent only if it is set.
    pub language: Option<String>,
    /// Longer recordings are declined. At most 120, because all of the sound is held in memory.
    #[serde(default = "default_max_minutes")]
    pub max_minutes: u32,
}

fn default_max_minutes() -> u32 {
    30
}

/// What a worker is for, as far as its tools say so.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub tools: Vec<String>,
}

fn built_in_profiles() -> BTreeMap<String, Profile> {
    let profiles: [(&str, &[&str]); 4] = [
        ("researcher", &["search_web", "fetch_url"]),
        ("file_worker", &["execute_shell", "read_file", "write_file", "skill"]),
        ("full_worker", &["execute_shell", "read_file", "write_file", "search_web", "fetch_url", "skill"]),
        ("orchestrator", &["worker_delegation", "task", "append_memory", "skill"]),
    ];
    let owned = |tools: &[&str]| Profile { tools: tools.iter().map(|tool| (*tool).to_owned()).collect() };
    profiles.into_iter().map(|(name, tools)| (name.to_owned(), owned(tools))).collect()
}

fn profiles<'de, D: Deserializer<'de>>(from: D) -> Result<BTreeMap<String, Profile>, D::Error> {
    let mut profiles = built_in_profiles();
    profiles.extend(BTreeMap::<String, Profile>::deserialize(from)?);
    Ok(profiles)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permission {
    #[default]
    Allow,
    Ask,
    Deny,
}

impl Settings {
    pub fn validate(&self) -> Result<(), Error> {
        if self.owner.trim().is_empty() {
            return refuse("Set app.owner to your username.");
        }
        if self.is_owner(GUESTS) {
            return refuse(format!(
                "app.owner cannot be {GUESTS}, which is the account of the guests; use another name."
            ));
        }
        if jiff::tz::TimeZoneDatabase::bundled().get(&self.timezone).is_err() {
            return refuse(format!(
                "app.timezone {} is not a known time zone; use a name such as Europe/Berlin.",
                self.timezone
            ));
        }
        self.validate_backends()?;
        if let Some(url) = &self.search.searxng_url {
            if !is_http(url) {
                return refuse("app.search.searxng_url must start with http:// or https://.");
            }
            if has_login(url) {
                return refuse(
                    "app.search.searxng_url must not have a user name or password in it; leave that part out.",
                );
            }
        }
        if let Some(decision) = &self.decision {
            decision.validate()?;
        }
        if let Some(embeddings) = &self.memory.embeddings {
            embeddings.validate()?;
        }
        if let Some(matrix) = &self.matrix {
            matrix.validate()?;
        }
        if let Some(signal) = &self.signal {
            signal.validate()?;
        }
        if let Some(transcription) = &self.transcription {
            transcription.validate()?;
        }
        let Limits { rounds, minutes, tokens } = self.limits;
        for (name, value) in [("rounds", u64::from(rounds)), ("minutes", u64::from(minutes)), ("tokens", tokens)] {
            if value == 0 {
                return refuse(format!("Set app.limits.{name} to a number above zero."));
            }
        }
        if let Some(name) = self.tools.keys().find(|n| !TOOL_NAMES.contains(&n.as_str())) {
            return refuse(format!(
                "app.tools names {name}, which is not a tool; use one of {}.",
                TOOL_NAMES.join(", ")
            ));
        }
        if self.evolution.dream_requests > MOST_DREAM_REQUESTS {
            return refuse(format!("Set app.evolution.dream_requests to a number from 0 to {MOST_DREAM_REQUESTS}."));
        }
        self.validate_workers()
    }

    fn validate_workers(&self) -> Result<(), Error> {
        let Workers { seconds, extensions, rounds, parallel, .. } = self.workers;
        for (name, value, least, most) in
            [("seconds", seconds, 10, 3600), ("extensions", extensions, 0, 10), ("parallel", parallel, 1, 32)]
        {
            if !(least..=most).contains(&value) {
                return refuse(format!("Set app.workers.{name} to a number from {least} to {most}."));
            }
        }
        if rounds == 0 {
            return refuse("Set app.workers.rounds to a number above zero.");
        }
        for (name, profile) in &self.profiles {
            if profile.tools.is_empty() {
                return refuse(format!("Give app.profiles.{name} at least one tool."));
            }
            if let Some(tool) = profile.tools.iter().find(|tool| [RECALL, SEND_FILE].contains(&tool.as_str())) {
                return refuse(format!("app.profiles.{name} names {tool}, which no worker can use; leave it out."));
            }
            if let Some(tool) = profile.tools.iter().find(|tool| !TOOL_NAMES.contains(&tool.as_str())) {
                return refuse(format!(
                    "app.profiles.{name} names {tool}, which is not a tool; use one of {}.",
                    TOOL_NAMES.join(", ")
                ));
            }
        }
        Ok(())
    }

    pub fn profile(&self, name: &str) -> Option<&Profile> {
        self.profiles.get(name)
    }

    /// That of the model asked first in a thread, which may have a backend of its own.
    pub(crate) fn context_size(&self, own: Option<&str>) -> u32 {
        let named = |name: &str| self.backends.iter().find(|backend| backend.name == name);
        let first = own.and_then(named).or_else(|| self.roles.base.first().and_then(|name| named(name)));
        first.map_or(0, |backend| backend.context_size)
    }

    pub fn profile_names(&self) -> Vec<&str> {
        self.profiles.keys().map(String::as_str).collect()
    }

    /// Whether somebody in the lists of the messenger has written this, in a chat that Kuang answers in.
    pub fn admits(&self, channel: ChannelName, message: &Arrived) -> bool {
        let person = if message.kind == ChatKind::Owner { ChatKind::Owner } else { ChatKind::Guest };
        self.lists(channel, person, &message.address, &message.sender)
            && (message.kind != ChatKind::Group || self.lists(channel, ChatKind::Group, &message.address, ""))
    }

    /// Also in a group, where the owner is a guest otherwise.
    pub(crate) fn is_from_owner(&self, channel: ChannelName, message: &Arrived) -> bool {
        self.lists(channel, ChatKind::Owner, &message.address, &message.sender)
    }

    /// Whether a chat of this kind still belongs to somebody in the lists: a group by its address, any other one by the
    /// `sender` who has written there.
    pub(crate) fn lists(&self, channel: ChannelName, kind: ChatKind, address: &str, sender: &str) -> bool {
        let lists = match channel {
            ChannelName::Matrix => self.matrix.as_ref().map(|m| (&m.owners, &m.guests, &m.groups)),
            ChannelName::Signal => self.signal.as_ref().map(|s| (&s.owners, &s.guests, &s.groups)),
        };
        let Some((owners, guests, groups)) = lists else { return false };
        let is_in = |list: &[String], entry: &str| list.iter().any(|listed| listed == entry);
        match kind {
            ChatKind::Owner => is_in(owners, sender),
            ChatKind::Guest => is_in(owners, sender) || is_in(guests, sender),
            ChatKind::Group => is_in(groups, address.strip_prefix("group:").unwrap_or(address)),
        }
    }

    /// Usernames are the same whatever their case, as in the table of users.
    pub fn is_owner(&self, username: &str) -> bool {
        self.owner.trim().eq_ignore_ascii_case(username)
    }

    fn validate_backends(&self) -> Result<(), Error> {
        if self.backends.is_empty() {
            return refuse("Add a model server under app.backends.");
        }
        let mut names = BTreeSet::new();
        for b in &self.backends {
            if b.name.trim().is_empty() {
                return refuse("Give every entry in app.backends a name.");
            }
            if !names.insert(b.name.as_str()) {
                return refuse(format!("app.backends has two entries named {}; give each its own name.", b.name));
            }
            if b.provider == Provider::Openai && b.base_url.is_none() {
                return refuse(format!(
                    "Set base_url for the backend {}, for example http://127.0.0.1:11434/v1.",
                    b.name
                ));
            }
            b.validate()?;
        }
        if self.roles.base.is_empty() {
            return refuse("Set app.roles.base to the name of a backend.");
        }
        let Roles { base, compaction, translation, checks, memory } = &self.roles;
        for (role, used) in [
            ("base", base),
            ("compaction", compaction),
            ("translation", translation),
            ("checks", checks),
            ("memory", memory),
        ] {
            if let Some(name) = used.iter().find(|n| !names.contains(n.as_str())) {
                return refuse(format!("app.roles.{role} names {name}, which is not in app.backends."));
            }
        }
        Ok(())
    }
}

impl BackendConfig {
    fn validate(&self) -> Result<(), Error> {
        let name = &self.name;
        if self.base_url.as_ref().is_some_and(|url| !is_http(url)) {
            return refuse(format!("base_url of the backend {name} must start with http:// or https://."));
        }
        if self.base_url.as_ref().is_some_and(has_login) {
            return refuse(format!(
                "base_url of the backend {name} must not have a user name or password in it; use api_key for a key."
            ));
        }
        if self.model.trim().is_empty() {
            return refuse(format!("Set model for the backend {name}."));
        }
        if self.context_size == 0 {
            return refuse(format!("Set context_size for the backend {name} to a number above zero."));
        }
        if self.max_tokens >= self.context_size {
            return refuse(format!("Set max_tokens for the backend {name} below its context_size."));
        }
        Ok(())
    }
}

impl DecisionSettings {
    fn validate(&self) -> Result<(), Error> {
        if !is_http(&self.base_url) {
            return refuse("app.decision.base_url must start with http:// or https://.");
        }
        if has_login(&self.base_url) {
            return refuse("app.decision.base_url must not have a user name or password in it; use api_key for a key.");
        }
        if self.model.trim().is_empty() {
            return refuse("Set app.decision.model to the name of a model.");
        }
        if self.context_chars < FEWEST_CONTEXT_CHARS {
            return refuse(format!("Set app.decision.context_chars to a number of at least {FEWEST_CONTEXT_CHARS}."));
        }
        for (question, threshold) in &self.thresholds {
            if !has_threshold(question) {
                return refuse(format!(
                    "app.decision.thresholds has {question}, which is no question with a threshold; `kuang eval checks \
                     --judge decision` lists the questions."
                ));
            }
            if !(0.0..=1.0).contains(threshold) {
                return refuse(format!("Set app.decision.thresholds.{question} to a number from 0 to 1."));
            }
        }
        Ok(())
    }
}

impl Embeddings {
    fn validate(&self) -> Result<(), Error> {
        if !is_http(&self.base_url) {
            return refuse("app.memory.embeddings.base_url must start with http:// or https://.");
        }
        if has_login(&self.base_url) {
            return refuse(
                "app.memory.embeddings.base_url must not have a user name or password in it; use api_key for a key.",
            );
        }
        if self.model.trim().is_empty() {
            return refuse("Set app.memory.embeddings.model to the name of a model.");
        }
        for (name, is_zero) in
            [("dimensions", self.dimensions == Some(0)), ("batch", self.batch == 0), ("max_chars", self.max_chars == 0)]
        {
            if is_zero {
                return refuse(format!("Set app.memory.embeddings.{name} to a number above zero."));
            }
        }
        for (name, value) in [("min_similarity", self.min_similarity), ("merge_similarity", self.merge_similarity)] {
            if !(0.0..=1.0).contains(&value) {
                return refuse(format!("Set app.memory.embeddings.{name} to a number from 0 to 1."));
            }
        }
        Ok(())
    }
}

impl Matrix {
    fn validate(&self) -> Result<(), Error> {
        if !is_http(&self.homeserver) {
            return refuse("app.matrix.homeserver must start with http:// or https://.");
        }
        if has_login(&self.homeserver) {
            return refuse(
                "app.matrix.homeserver must not have a user name or password in it; use app.matrix.password.",
            );
        }
        if !is_matrix_id(&self.user_id) {
            return refuse(
                "Set app.matrix.user_id to the Matrix ID of Kuang in small letters, such as @kuang:example.org.",
            );
        }
        if self.owners.is_empty() {
            return refuse("Add your own Matrix ID to app.matrix.owners, or nobody can write to Kuang there.");
        }
        for (name, people) in [("owners", &self.owners), ("guests", &self.guests)] {
            if let Some(person) = people.iter().find(|person| person.contains(char::is_uppercase)) {
                return refuse(format!(
                    "app.matrix.{name} has {person}, which has capital letters; write it in small ones, as Matrix does."
                ));
            }
            if people.contains(&self.user_id) {
                return refuse(itself("matrix", name));
            }
            if let Some(person) = people.iter().find(|person| !is_matrix_id(person)) {
                return refuse(format!(
                    "app.matrix.{name} has {person}, which is not a Matrix ID; use one such as @you:example.org."
                ));
            }
        }
        if let Some(room) = self.groups.iter().find(|room| !room.starts_with('!')) {
            return refuse(format!(
                "app.matrix.groups has {room}, which is not the ID of a room; use the one that begins with an \
                 exclamation mark, from the settings of the room."
            ));
        }
        Ok(())
    }
}

/// What is written in another way would let nobody in.
fn is_matrix_id(text: &str) -> bool {
    let parts = text.strip_prefix('@').and_then(|rest| rest.split_once(':'));
    let is_odd = |c: char| c.is_whitespace() || c.is_uppercase();
    parts.is_some_and(|(name, server)| !name.is_empty() && !server.is_empty()) && !text.contains(is_odd)
}

fn itself(messenger: &str, list: &str) -> String {
    format!("app.{messenger}.{list} has the account of Kuang itself; it is not to answer itself.")
}

impl Signal {
    fn validate(&self) -> Result<(), Error> {
        if !is_number(&self.account) {
            return refuse(
                "Set app.signal.account to the number of Kuang with its country code, such as +4915112345678.",
            );
        }
        if self.command.as_os_str().is_empty() {
            return refuse("Set app.signal.command to the program signal-cli.");
        }
        if self.owners.is_empty() {
            return refuse("Add your own number or ACI to app.signal.owners, or nobody can write to Kuang there.");
        }
        for (name, people) in [("owners", &self.owners), ("guests", &self.guests)] {
            if people.contains(&self.account) {
                return refuse(itself("signal", name));
            }
            if let Some(person) = people.iter().find(|person| !is_number(person) && !is_aci(person)) {
                return refuse(format!(
                    "app.signal.{name} has {person}, which is neither a number such as +4915112345678 nor an ACI in \
                     small letters."
                ));
            }
        }
        if self.groups.iter().any(|group| group.trim().is_empty()) {
            return refuse("app.signal.groups has an empty entry; use the IDs of groups.");
        }
        Ok(())
    }
}

/// With the country code and nothing between the digits, as Signal gives it.
fn is_number(text: &str) -> bool {
    text.strip_prefix('+').is_some_and(|digits| {
        (7..=15).contains(&digits.len()) && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// In the one form in which Signal gives it.
fn is_aci(text: &str) -> bool {
    Uuid::parse_str(text).is_ok_and(|aci| aci.to_string() == text)
}

impl Transcription {
    fn validate(&self) -> Result<(), Error> {
        if !is_http(&self.base_url) {
            return refuse("app.transcription.base_url must start with http:// or https://.");
        }
        if has_login(&self.base_url) {
            return refuse(
                "app.transcription.base_url must not have a user name or password in it; use api_key for a key.",
            );
        }
        if self.model.trim().is_empty() {
            return refuse("Set app.transcription.model to the name of a model.");
        }
        if !(1..=120).contains(&self.max_minutes) {
            return refuse("Set app.transcription.max_minutes to a number from 1 to 120.");
        }
        Ok(())
    }
}

fn is_http(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

pub(crate) fn has_login(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn refuse(sentence: impl Into<String>) -> Result<(), Error> {
    Err(Error::Config(sentence.into()))
}

/// Every configured value that must never appear in a reply or a log.
pub fn secrets(cfg: &OcConfig, settings: &Settings) -> Vec<String> {
    let oidc = cfg.auth.oidc.as_ref().map(|o| &o.client_secret);
    settings
        .backends
        .iter()
        .map(|b| &b.api_key)
        .chain(settings.decision.as_ref().map(|d| &d.api_key))
        .chain(settings.memory.embeddings.as_ref().map(|e| &e.api_key))
        .chain(settings.matrix.as_ref().map(|m| &m.password))
        .chain(settings.transcription.as_ref().map(|t| &t.api_key))
        .flatten()
        .chain(oidc)
        // Trimmed, as they are sent.
        .map(|s| s.expose().trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use oc_kit::config::OidcConfig;

    use super::*;

    #[test]
    fn a_source_is_left_out_only_while_somebody_compares_it() {
        let decides = |active| {
            let toml =
                format!("format = \"systemone\"\nbase_url = \"http://127.0.0.1:1/\"\nmodel = \"m\"\nactive = {active}");
            Settings { decision: Some(toml::from_str(&toml).unwrap()), ..Settings::default() }
        };
        let of = |settings: &Settings| (settings.left_out().each, settings.left_out().source);
        assert_eq!(of(&decides(true)), (0.1, 0.05));
        assert_eq!(of(&decides(false)), (0.1, 0.0));
        assert_eq!(of(&Settings::default()), (0.1, 0.0));
        let mut settings = decides(true);
        settings.memory.enabled = false;
        assert_eq!(of(&settings), (0.1, 0.0));
        settings.evolution.enabled = false;
        assert_eq!(of(&settings), (0.0, 0.0));
    }

    #[test]
    fn memories_are_dreamt_only_if_somebody_is_asked_what_became_of_them() {
        let mut settings = Settings::default();
        assert!(settings.dreams_of_memories());
        settings.checks.answers = false;
        assert!(settings.dreams() && !settings.dreams_of_memories());
        settings.checks.answers = true;
        settings.memory.enabled = false;
        assert!(!settings.dreams_of_memories());
    }

    #[test]
    fn secrets_are_all_configured_keys_and_passwords() {
        let backend = |name: &str, api_key: Option<&str>| BackendConfig {
            name: name.into(),
            provider: Provider::Anthropic,
            base_url: None,
            api_key: api_key.map(Secret::new),
            model: "m".into(),
            context_size: default_context_size(),
            max_tokens: default_max_tokens(),
            reasoning: false,
            images: false,
            allowance: None,
        };
        let settings = Settings {
            backends: vec![backend("a", Some(" key-a\n")), backend("b", None), backend("c", Some("  "))],
            decision: Some(DecisionSettings {
                format: DecisionFormat::Systemone,
                base_url: "http://127.0.0.1:8080/v1".parse().unwrap(),
                api_key: Some(Secret::new("key-d\n")),
                model: "m".into(),
                active: false,
                context_chars: default_context_chars(),
                thresholds: BTreeMap::new(),
            }),
            memory: toml::from_str(
                "[embeddings]\nbase_url = \"http://127.0.0.1:8081/v1\"\nmodel = \"m\"\napi_key = \" key-e \"",
            )
            .unwrap(),
            matrix: Some(
                toml::from_str(
                    "homeserver = \"https://m.example.org\"\nuser_id = \"@k:example.org\"\npassword = \"pw-m\\n\"",
                )
                .unwrap(),
            ),
            transcription: Some(
                toml::from_str("base_url = \"http://127.0.0.1:8082/v1\"\nmodel = \"m\"\napi_key = \"key-t\"").unwrap(),
            ),
            ..Settings::default()
        };
        let mut cfg = OcConfig::default();
        cfg.auth.oidc = Some(OidcConfig {
            issuer: "https://id.example.org".into(),
            client_id: APP.into(),
            client_secret: Secret::new("oidc-secret"),
            scopes: Vec::new(),
            auto_provision: false,
            display_name: "SSO".into(),
        });
        assert_eq!(secrets(&cfg, &settings), ["key-a", "key-d", "key-e", "pw-m", "key-t", "oidc-secret"]);
    }

    #[test]
    fn a_profile_replaces_the_built_in_one_of_its_name_only() {
        let given = "[profiles.researcher]\ntools = [\"fetch_url\"]\n[profiles.reader]\ntools = [\"read_file\"]";
        let settings: Settings = toml::from_str(given).unwrap();
        assert_eq!(settings.profile_names(), ["file_worker", "full_worker", "orchestrator", "reader", "researcher"]);
        assert_eq!(settings.profile("researcher").unwrap().tools, ["fetch_url"]);
        assert_eq!(settings.profile("full_worker").unwrap().tools.len(), 6);
        assert!(settings.profile("painter").is_none());
        assert_eq!(toml::from_str::<Settings>("").unwrap().profiles, Settings::default().profiles);
    }
}
