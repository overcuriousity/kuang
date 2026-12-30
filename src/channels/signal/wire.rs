//! What `signal-cli` says, and what is made of it. The forms are those of its version 0.14; what is not known is ignored.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;

use super::held::WHO_IS_KUANG;
use crate::channels::{Arrived, Author, ChatKind, Media, MediaKind, Quoted, Reaction};

/// A long text comes in such a file too, but the message has all of it.
const LONG_TEXT: &str = "text/x-signal-plain";
/// Who it is need not be known to everybody in a group, so neither the number nor the ACI stands in the text.
const SOMEBODY: &str = "@somebody";
const SEEN_ONCE: &str = "[Something came that was to be seen once. It was not kept.]";
const LONGEST_ENDING: usize = 8;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Person {
    pub aci: Option<String>,
    pub number: Option<String>,
}

impl Person {
    fn new(aci: Option<&String>, number: Option<&String>) -> Self {
        let known = |name: Option<&String>| name.filter(|name| !name.is_empty()).cloned();
        Self { aci: known(aci), number: known(number) }
    }

    /// The ACI if it is known, because it stays when the number changes or is hidden.
    pub fn id(&self) -> Option<&str> {
        self.aci.as_deref().or(self.number.as_deref())
    }
}

/// Who is who, as far as the configuration and Signal's directory say.
#[derive(Default)]
pub(super) struct People {
    pub account: String,
    pub owners: Vec<String>,
    pub guests: Vec<String>,
    pub groups: Vec<String>,
    pub own_aci: Option<String>,
    /// The listed number of a UUID. Whoever hides the number is known by nothing else. The directory gives the PNI,
    /// without saying so, for somebody whom `signal-cli` does not know yet. That does no harm here, because the
    /// sender of what comes has only an ACI.
    pub numbers: HashMap<String, String>,
    /// The numbers, listed or the own one, whose ACI is certain.
    pub seen: HashSet<String>,
}

impl People {
    fn is_kuang(&self, person: &Person) -> bool {
        person.number.as_ref() == Some(&self.account) || person.aci.is_some() && person.aci == self.own_aci
    }

    /// The own number and those in the lists.
    pub fn all_numbers(&self) -> Vec<String> {
        let listed = self.owners.iter().chain(&self.guests).filter(|person| person.starts_with('+'));
        std::iter::once(&self.account).chain(listed).cloned().collect()
    }

    /// Whether somebody listed by number may have an ACI that is not known.
    pub fn is_anybody_unseen(&self) -> bool {
        self.all_numbers().iter().any(|number| *number != self.account && !self.seen.contains(number))
    }

    /// What the directory says. It is less than what somebody was seen with.
    pub fn learn(&mut self, number: &str, uuid: String) {
        if self.seen.contains(number) {
            return;
        }
        if number == self.account {
            self.own_aci = Some(uuid);
        } else {
            self.numbers.retain(|_, known| known != number);
            self.numbers.insert(uuid, number.to_owned());
        }
    }

    /// Learns from what has come, and says whether it was something new. The UUID of a sender is their ACI, and a
    /// number beside a UUID is what `signal-cli` knows itself. But whoever mentions somebody chooses the UUID, which
    /// can be a PNI that the directory gave, so alone it says nothing.
    pub fn see(&mut self, envelope: &Envelope) -> bool {
        let mut is_new = false;
        let sender = envelope.sender();
        let known = sender.aci.as_ref().filter(|_| sender.number.is_none()).and_then(|aci| self.number_of(aci));
        if let Some(number) = known {
            is_new |= self.seen.insert(number);
        }
        for Person { aci, number } in std::iter::once(sender).chain(envelope.mentioned()) {
            let (Some(aci), Some(number)) = (aci, number) else { continue };
            if !self.all_numbers().contains(&number) {
                continue;
            }
            let was_seen = self.seen.remove(&number);
            is_new |= !was_seen || self.number_of(&aci).as_ref() != Some(&number);
            self.learn(&number, aci);
            self.seen.insert(number);
        }
        is_new
    }

    fn number_of(&self, uuid: &str) -> Option<String> {
        if self.own_aci.as_deref() == Some(uuid) {
            return Some(self.account.clone());
        }
        self.numbers.get(uuid).cloned()
    }

    /// With what else is known for certain.
    pub fn completed(&self, person: Person) -> Person {
        let Person { mut aci, mut number } = person;
        if let (Some(aci), None) = (&aci, &number) {
            number = self.numbers.get(aci).cloned();
        } else if let (None, Some(number)) = (&aci, &number)
            && self.seen.contains(number)
        {
            aci = self.numbers.iter().find(|(_, known)| *known == number).map(|(aci, _)| aci.clone());
        }
        Person { aci, number }
    }

    /// In which list somebody is, and how it has them.
    pub fn listed(&self, person: &Person) -> Option<(ChatKind, &str)> {
        let by_directory = person.aci.as_ref().and_then(|aci| self.numbers.get(aci));
        let names = [person.aci.as_ref(), person.number.as_ref(), by_directory];
        let find = |list: &'_ [String]| list.iter().position(|entry| names.contains(&Some(entry)));
        let owner = find(&self.owners).map(|at| (ChatKind::Owner, self.owners[at].as_str()));
        owner.or_else(|| find(&self.guests).map(|at| (ChatKind::Guest, self.guests[at].as_str())))
    }
}

/// Of a message in a form that is not known, whom it is from and in which chat, as far as it is one for Kuang.
pub(super) fn odd(line: &[u8], people: &People) -> Option<Arrived> {
    let line: Value = serde_json::from_slice(line).ok()?;
    let params = &line["params"];
    let envelope = params.get("result").unwrap_or(params).get("envelope")?;
    let data = envelope.get("dataMessage").filter(|data| data.is_object())?;
    let is_about_another = ["reaction", "remoteDelete", "storyContext"].iter().any(|name| !data[*name].is_null());
    if is_about_another || data["isExpirationUpdate"] == true {
        return None;
    }
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let person = |aci: &Value, number: &Value| Person::new(text(aci).as_ref(), text(number).as_ref());
    let sender = people.completed(person(&envelope["sourceUuid"], &envelope["sourceNumber"]));
    if people.is_kuang(&sender) {
        return None;
    }
    let (id, (listed_as, listed)) = (sender.id()?, people.listed(&sender)?);
    let (kind, address) = match &data["groupInfo"] {
        Value::Null => (listed_as, format!("user:{id}")),
        group => {
            let mut mentions = data["mentions"].as_array()?.iter();
            if !mentions.any(|mention| people.is_kuang(&person(&mention["uuid"], &mention["number"]))) {
                return None;
            }
            (ChatKind::Group, format!("group:{}", group["groupId"].as_str()?))
        }
    };
    let at = data["timestamp"].as_i64().or_else(|| envelope["timestamp"].as_i64())?;
    Some(Arrived {
        event: format!("{id}:{at}"),
        chat_name: text(&envelope["sourceName"]).unwrap_or_else(|| address.clone()),
        address,
        sender: listed.to_owned(),
        kind,
        text: String::new(),
        quoted: None,
        forwarded: false,
        media: Vec::new(),
        reaction: None,
        sent_at: sent_at(at),
    })
}

fn sent_at(milliseconds: i64) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(i128::from(milliseconds) * 1_000_000)
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
}

/// The parameters of a `receive`, which has them in `result` if it was subscribed to.
#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Given {
    Subscribed { result: Incoming },
    Plain(Incoming),
}

impl Given {
    pub fn incoming(self) -> Incoming {
        match self {
            Self::Subscribed { result } => result,
            Self::Plain(incoming) => incoming,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct Incoming {
    pub envelope: Envelope,
    exception: Option<Exception>,
}

#[derive(Deserialize)]
struct Exception {
    #[serde(rename = "type")]
    kind: Option<String>,
}

impl Incoming {
    /// The message could not be read, because its sender has another key than before.
    pub fn has_changed_key(&self) -> bool {
        self.exception.as_ref().and_then(|e| e.kind.as_deref()) == Some("UntrustedIdentityException")
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Envelope {
    source_number: Option<String>,
    source_uuid: Option<String>,
    source_name: Option<String>,
    data_message: Option<Data>,
    edit_message: Option<Edit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edit {
    data_message: Option<Data>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Data {
    timestamp: i64,
    message: Option<String>,
    is_expiration_update: Option<bool>,
    reaction: Option<Value>,
    remote_delete: Option<Value>,
    story_context: Option<Value>,
    quote: Option<Quote>,
    mentions: Option<Vec<Mention>>,
    attachments: Option<Vec<Attachment>>,
    group_info: Option<Group>,
    view_once: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reacted {
    emoji: String,
    target_author_number: Option<String>,
    target_author_uuid: Option<String>,
    target_sent_timestamp: i64,
    is_remove: bool,
}

impl Reacted {
    /// Of the message that it is at.
    fn author(&self) -> Person {
        Person::new(self.target_author_uuid.as_ref(), self.target_author_number.as_ref())
    }

    /// Nothing for one at a message of somebody else. Each person has one at a message, so any other emoji has taken the
    /// place of a thumb.
    fn reaction(&self, people: &People) -> Option<Reaction> {
        let to = self.target_sent_timestamp.to_string();
        people.is_kuang(&self.author()).then(|| match Reaction::thumb(&self.emoji).filter(|_| !self.is_remove) {
            Some(up) => Reaction::Given { to, up },
            None => Reaction::Taken { to },
        })
    }
}

#[derive(Deserialize)]
struct Mention {
    number: Option<String>,
    uuid: Option<String>,
    /// In UTF-16 units, as the length.
    start: i64,
    length: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attachment {
    id: Option<String>,
    content_type: Option<String>,
    filename: Option<String>,
    size: Option<u64>,
    is_voice_note: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Quote {
    author_number: Option<String>,
    author_uuid: Option<String>,
    text: Option<String>,
    mentions: Option<Vec<Mention>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Group {
    group_id: String,
    group_name: Option<String>,
}

/// Of what it depends whether a message is for Kuang, as long as the directory may have given the PNI for it.
pub(super) struct Doubt {
    pub sender: Option<String>,
    /// Somebody who may be Kuang is mentioned, or has written what a reaction is at.
    pub is_perhaps_for_kuang: bool,
}

impl Doubt {
    /// What the directory is asked for.
    pub fn questions(self) -> Vec<String> {
        self.sender.into_iter().chain(self.is_perhaps_for_kuang.then(|| WHO_IS_KUANG.to_owned())).collect()
    }
}

impl Data {
    fn reacted(&self) -> Option<Reacted> {
        serde_json::from_value(self.reaction.clone()?).ok()
    }

    /// What somebody has said with an emoji of a message of Kuang.
    fn reaction(&self, people: &People) -> Option<Reaction> {
        self.reacted()?.reaction(people)
    }

    /// A reaction, a change or an answer to a story asks Kuang for nothing.
    fn is_message(&self) -> bool {
        let is_about_another = self.reaction.is_some() || self.remote_delete.is_some() || self.story_context.is_some();
        !is_about_another && self.is_expiration_update != Some(true)
    }

    fn mentioned(&self) -> impl Iterator<Item = Person> {
        self.mentions.iter().flatten().map(|mention| Person::new(mention.uuid.as_ref(), mention.number.as_ref()))
    }
}

impl Envelope {
    fn mentioned(&self) -> impl Iterator<Item = Person> {
        self.data_message.iter().flat_map(Data::mentioned)
    }

    /// The same for all messages of a chat, as far as they say it.
    pub fn chat(&self) -> Option<String> {
        let data = self.data_message.as_ref()?;
        match &data.group_info {
            Some(group) => Some(format!("group:{}", group.group_id)),
            None => self.sender().id().map(|id| format!("user:{id}")),
        }
    }

    /// Nothing if it is clear whom the message is from and for.
    pub fn doubt(&self, people: &People) -> Option<Doubt> {
        let data = self.data_message.as_ref()?;
        let sender = self.sender();
        let reacted = data.reacted();
        let has_text = data.message.as_ref().is_some_and(|text| !text.trim().is_empty());
        let has_content = has_text || data.attachments.as_ref().is_some_and(|files| !files.is_empty());
        if people.is_kuang(&sender) || reacted.is_none() && !(data.is_message() && has_content) {
            return None;
        }
        let is_known = people.listed(&sender).is_some();
        if !is_known && (sender.number.is_some() || !people.is_anybody_unseen()) {
            return None;
        }
        if data.group_info.as_ref().is_some_and(|group| !people.groups.contains(&group.group_id)) {
            return None;
        }
        // Whom it has to be about to be for Kuang. In a chat with one person each message is.
        let about: Option<Vec<Person>> = match &reacted {
            Some(reacted) => Some(vec![reacted.author()]),
            None => data.group_info.is_some().then(|| self.mentioned().collect()),
        };
        let mut is_perhaps_for_kuang = false;
        if let Some(about) = about.filter(|about| !about.iter().any(|person| people.is_kuang(person))) {
            let may_be_kuang =
                |person: &Person| person.number.is_none() && person.aci.is_some() && people.listed(person).is_none();
            is_perhaps_for_kuang = about.iter().any(may_be_kuang);
            if people.seen.contains(&people.account) || !is_perhaps_for_kuang {
                return None;
            }
        }
        let sender = if is_known { None } else { Some(sender.aci?) };
        (sender.is_some() || is_perhaps_for_kuang).then_some(Doubt { sender, is_perhaps_for_kuang })
    }

    pub fn sender(&self) -> Person {
        Person::new(self.source_uuid.as_ref(), self.source_number.as_ref())
    }

    pub fn is_direct(&self) -> bool {
        self.data_message.as_ref().is_some_and(|data| data.group_info.is_none())
    }

    /// The names of all files that have come with it.
    pub fn files(&self) -> impl Iterator<Item = &str> {
        let edited = self.edit_message.as_ref().and_then(|edit| edit.data_message.as_ref());
        let all = self.data_message.iter().chain(edited).flat_map(|data| data.attachments.iter().flatten());
        all.filter_map(|attachment| attachment.id.as_deref())
    }

    /// Nothing for what asks Kuang for nothing, as an edit, a story, or a message in a group that does not mention it.
    pub fn message(&self, people: &People) -> Option<Arrived> {
        let data = self.data_message.as_ref()?;
        let sender = people.completed(self.sender());
        let id = sender.id()?;
        // Of anybody but an owner it says nothing.
        let is_owner = people.listed(&sender).is_some_and(|(kind, _)| kind == ChatKind::Owner);
        let reaction = data.reaction(people).filter(|_| is_owner);
        if !data.is_message() && reaction.is_none() || people.is_kuang(&sender) {
            return None;
        }
        let (mut text, is_mentioned) = plain(data.message.as_deref().unwrap_or_default(), &data.mentions, people);
        let mut media: Vec<Media> = data.attachments.iter().flatten().filter_map(Attachment::media).collect();
        if data.view_once == Some(true) {
            media.clear();
            text = format!("{text}\n{SEEN_ONCE}").trim().to_owned();
        }
        if reaction.is_some() {
            (text, media) = (String::new(), Vec::new());
        } else if text.is_empty() && media.is_empty() || data.group_info.is_some() && !is_mentioned {
            return None;
        }
        let (person, listed) = people.listed(&sender).unwrap_or((ChatKind::Guest, id));
        let named = |name: &Option<String>| name.clone().filter(|name| !name.trim().is_empty());
        let (kind, address, chat_name) = match &data.group_info {
            Some(group) => {
                let name = named(&group.group_name).unwrap_or_else(|| group.group_id.clone());
                (ChatKind::Group, format!("group:{}", group.group_id), name)
            }
            None => {
                let name = named(&self.source_name).or_else(|| self.source_number.clone());
                (person, format!("user:{id}"), name.unwrap_or_else(|| id.to_owned()))
            }
        };
        Some(Arrived {
            event: format!("{id}:{}", data.timestamp),
            address,
            chat_name,
            sender: listed.to_owned(),
            kind,
            text,
            quoted: data.quote.as_ref().and_then(|quote| quote.quoted(&sender, kind, people)),
            // Signal does not say it.
            forwarded: false,
            media,
            reaction,
            sent_at: sent_at(data.timestamp),
        })
    }
}

impl Quote {
    fn quoted(&self, sender: &Person, kind: ChatKind, people: &People) -> Option<Quoted> {
        let author = Person::new(self.author_uuid.as_ref(), self.author_number.as_ref());
        let is_sender = author.aci.is_some() && author.aci == sender.aci
            || author.number.is_some() && author.number == sender.number
            || kind == ChatKind::Owner && people.listed(&author).is_some_and(|(kind, _)| kind == ChatKind::Owner);
        let by = if people.is_kuang(&author) {
            Author::Kuang
        } else if is_sender {
            Author::User
        } else {
            Author::Other
        };
        let (text, _) = marked(self.text.as_deref().unwrap_or_default(), &self.mentions, |_| Some(SOMEBODY));
        // Others in a group have not written to Kuang.
        let is_for_kuang = kind != ChatKind::Group || by != Author::Other;
        (is_for_kuang && !text.is_empty()).then_some(Quoted { text, by })
    }
}

impl Attachment {
    fn media(&self) -> Option<Media> {
        let mime = self.content_type.clone().unwrap_or_else(|| "application/octet-stream".to_owned());
        if mime == LONG_TEXT {
            return None;
        }
        let kind = match () {
            () if self.is_voice_note == Some(true) => MediaKind::Voice,
            () if mime.starts_with("image/") => MediaKind::Image,
            () => MediaKind::File,
        };
        let id = self.id.as_deref().unwrap_or_default();
        let name = self.filename.clone().filter(|name| !name.trim().is_empty()).unwrap_or_else(|| {
            let name = match kind {
                MediaKind::Voice => "voice",
                MediaKind::Image => "image",
                MediaKind::File => "file",
            };
            let ending = id.rsplit_once('.').map(|(_, ending)| ending).filter(|ending| {
                (1..=LONGEST_ENDING).contains(&ending.len()) && ending.bytes().all(|b| b.is_ascii_alphanumeric())
            });
            ending.map_or_else(|| name.to_owned(), |ending| format!("{name}.{ending}"))
        });
        // Without an id there is nothing to fetch, and whoever has sent it is told so.
        let (bytes, source) = (self.size.unwrap_or(0), json!({ "id": id }));
        Some(Media { kind, name, mime, bytes, seconds: None, source })
    }
}

/// The text without the mentions of Kuang, and whether there are any.
fn plain(text: &str, mentions: &Option<Vec<Mention>>, people: &People) -> (String, bool) {
    marked(text, mentions, |person| (!people.is_kuang(person)).then_some(SOMEBODY))
}

/// Puts what `named` gives for them in the place of the mentions, and says whether it gave nothing for one.
fn marked(
    text: &str,
    mentions: &Option<Vec<Mention>>,
    named: impl Fn(&Person) -> Option<&'static str>,
) -> (String, bool) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut mentions: Vec<&Mention> = mentions.iter().flatten().collect();
    mentions.sort_by_key(|mention| mention.start);
    let (mut out, mut at, mut is_cut) = (Vec::with_capacity(units.len()), 0, false);
    for mention in mentions {
        let name = named(&Person::new(mention.uuid.as_ref(), mention.number.as_ref()));
        is_cut |= name.is_none();
        let place = usize::try_from(mention.start).ok().zip(usize::try_from(mention.length).ok());
        let Some((start, end)) = place.and_then(|(start, length)| Some((start, start.checked_add(length)?))) else {
            continue;
        };
        if start < at || end > units.len() {
            continue;
        }
        out.extend_from_slice(&units[at..start]);
        at = end;
        let blank = u16::from(b' ');
        match name {
            Some(name) => out.extend(name.encode_utf16()),
            // Not two blanks where it was.
            None if units.get(at) == Some(&blank) && out.last().is_none_or(|last| *last == blank) => at += 1,
            None => {}
        }
    }
    out.extend_from_slice(&units[at..]);
    (String::from_utf16_lossy(&out).trim().to_owned(), is_cut)
}

/// An entry in the answer to `getUserStatus`.
#[derive(Deserialize)]
pub(super) struct Status {
    pub recipient: String,
    pub uuid: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct Refusal {
    pub code: i64,
    #[serde(default)]
    message: String,
    data: Option<Value>,
}

/// Why something was not sent.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Failure {
    Network,
    RateLimit {
        after: Option<Duration>,
        /// For the CAPTCHA that would lift it.
        token: Option<String>,
    },
    /// The keys of a device were not to be had.
    NotReady,
    /// Whose key has changed, if it says so.
    Identity(Option<String>),
    Unregistered,
    NotInGroup,
    /// Asking again would change nothing.
    Unsuited,
    /// Something in `signal-cli` itself.
    Broken,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendResult {
    recipient_address: Option<Recipient>,
    #[serde(rename = "type")]
    kind: String,
    token: Option<String>,
    retry_after_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct Recipient {
    uuid: Option<String>,
    number: Option<String>,
}

impl Refusal {
    pub fn failure(&self) -> Failure {
        let results = self.data.as_ref().and_then(|data| data["response"].get("results")).cloned();
        let results: Vec<SendResult> = results.and_then(|all| serde_json::from_value(all).ok()).unwrap_or_default();
        let has = |kind: &str| results.iter().any(|result| result.kind == kind);
        let says = |part: &str| self.message.contains(part);
        // Nobody has got it. As long as one of several may get it later, it is worth another attempt.
        if has("RATE_LIMIT_FAILURE") || self.code == -5 {
            let after = results.iter().filter_map(|result| result.retry_after_seconds).max();
            let token = results.iter().find_map(|result| result.token.clone());
            return Failure::RateLimit { after: after.map(Duration::from_secs), token };
        }
        if has("NETWORK_FAILURE") || self.code == -3 {
            return Failure::Network;
        }
        if has("INVALID_PRE_KEY_FAILURE") || says("No prekeys available") {
            return Failure::NotReady;
        }
        if has("IDENTITY_FAILURE") || self.code == -4 {
            let changed = results.iter().filter(|result| result.kind == "IDENTITY_FAILURE");
            let mut people = changed.filter_map(|result| result.recipient_address.as_ref());
            let id = people.find_map(|of| Person::new(of.uuid.as_ref(), of.number.as_ref()).id().map(str::to_owned));
            return Failure::Identity(id);
        }
        if has("UNREGISTERED_FAILURE") || self.code == -1 && says("is not registered") {
            return Failure::Unregistered;
        }
        let of_group = ["Group not found", "is not a member in group", "is not allowed to send message to group"];
        match self.code {
            -1 if of_group.iter().any(|part| says(part)) => Failure::NotInGroup,
            -32603 if !says("AttachmentInvalidException") => Failure::Broken,
            _ => Failure::Unsuited,
        }
    }
}
