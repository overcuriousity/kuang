//! What judges have said of answers and workers, and the owner's marks.

use askama::Template;
use axum::Router;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use oc_kit::OcError;
use oc_kit::ui::{Fact, Facts, Html, HxAttrs, Icon, IconSize, Page, Select};
use serde::Deserialize;

use super::learned::{self, Refused, log};
use super::turn::visible;
use super::{Ctx, Fields, Id, owners_only, workbench};
use crate::checks::DecisionModel;
use crate::engine::prompt::shown;
use crate::state::AppState;
use crate::store::changes::Area;
use crate::store::{Check, CheckAnswer, CheckCount, CheckFilter, Judged, OnlyChecks, Question};

const KINDS: [(&str, &str, OnlyChecks); 6] = [
    ("", "All", OnlyChecks::All),
    ("flagged", "Something found", OnlyChecks::Flagged),
    ("unknown", "No usable answer", OnlyChecks::Unknown),
    ("disagreeing", "Judges disagree", OnlyChecks::Disagreeing),
    ("unmarked", "Not marked yet", OnlyChecks::Unmarked),
    ("marked", "Marked", OnlyChecks::Marked),
];

pub fn routes() -> Router<AppState> {
    Router::new().route("/checks", get(checks)).route("/checks/{id}/mark", post(mark))
}

/// What the address of the page says. A form sends the fields that nobody has filled in as empty ones.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Asked {
    question: String,
    only: String,
    before: String,
    /// The check that was just marked.
    marked: String,
    /// The first change of a threshold that is shown.
    changes: String,
    /// The change that was just made.
    done: String,
}

impl Asked {
    fn filter(&self) -> Result<CheckFilter, OcError> {
        let question = Some(&self.question).filter(|name| !name.is_empty()).map(|name| name.parse::<Question>());
        let only = KINDS.iter().find(|(name, ..)| *name == self.only).ok_or(OcError::NotFound)?.2;
        Ok(CheckFilter { question: question.transpose().map_err(|_| OcError::NotFound)?, only })
    }

    /// To be used once the filter was read, so that there is nothing in it to be escaped.
    fn address(&self) -> String {
        let fields =
            [("question", &self.question), ("only", &self.only), ("before", &self.before), ("marked", &self.marked)];
        let set = fields.iter().filter(|(_, value)| !value.is_empty());
        let query: Vec<String> = set.map(|(name, value)| format!("{name}={value}")).collect();
        if query.is_empty() { "/checks".into() } else { format!("/checks?{}", query.join("&")) }
    }
}

/// Where a check stands, with those before it below.
pub(super) fn place_of(check: i64, only: &str) -> String {
    let asked = Asked { only: only.into(), before: (check + 1).to_string(), ..Asked::default() };
    format!("{}#check-{check}", asked.address())
}

fn number(text: &str) -> Result<Option<i64>, OcError> {
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| OcError::NotFound)
}

/// For an address, where a plus sign would be a space.
fn written(number: Option<i64>) -> String {
    number.map(|number| number.to_string()).unwrap_or_default()
}

#[derive(Template)]
#[template(path = "checks.html")]
struct ChecksPage {
    refused: Html,
    are_off: bool,
    decision: Option<Facts>,
    counts: Vec<Count>,
    /// The question and the kind.
    filters: [Select; 2],
    asked: Asked,
    /// About a check that was just marked and is not among those below.
    gone: Option<Gone>,
    checks: Vec<View>,
    newest: Option<String>,
    older: Option<String>,
    log: Html,
}

struct Gone {
    id: i64,
    mark: Option<String>,
}

struct Count {
    question: &'static str,
    checks: u32,
    found: u32,
    /// Workers that something stood in the way of, which is nothing wrong with what they say.
    blocked: u32,
    unknown: u32,
    /// How many of the marked ones, not counting those without an answer.
    right: String,
    agreed: String,
}

struct View {
    id: i64,
    label: &'static str,
    question: &'static str,
    state: Html,
    created: String,
    judges: Vec<String>,
    outside: bool,
    corrected: bool,
    run: i64,
    /// With what it is.
    reason: Option<(&'static str, Html)>,
    evidence: Html,
    mark: Option<String>,
    /// The marks that it can be given, without the one it has.
    buttons: Vec<(&'static str, &'static str)>,
}

impl View {
    fn new(check: Check, timezone: &str) -> Self {
        let is_objective = check.question == Question::Objective;
        let given = |answer: &CheckAnswer| Some(*answer) != check.mark;
        let answers = check.question.answers().iter().filter(|answer| given(answer));
        let name = |answer: CheckAnswer| match answer {
            _ if is_objective || check.answer == CheckAnswer::Unknown => in_words(answer),
            answer if answer == check.answer => "Right",
            _ => "Wrong",
        };
        let mut buttons: Vec<_> = answers.map(|answer| (answer.as_str(), name(*answer))).collect();
        buttons.sort_by_key(|(_, name)| *name == "Wrong");
        Self {
            id: check.id,
            label: label(check.question),
            question: asks(check.question),
            state: state(check.answer),
            created: shown(check.created_at, timezone, "%Y-%m-%d %H:%M"),
            judges: judges(&check),
            outside: check.outside,
            corrected: check.corrected,
            run: check.run_id,
            reason: check
                .reason
                .as_deref()
                .map(|reason| (if is_objective { "Reason" } else { "Quoted from the answer" }, visible(reason))),
            evidence: visible(&check.evidence),
            mark: marked(check.question, check.answer, check.mark),
            buttons,
        }
    }
}

/// The question in short, for headings and lists.
pub(super) fn label(question: Question) -> &'static str {
    match question {
        Question::ClaimedWorker => "Claims a start of a worker",
        Question::ClaimedTask => "Claims a change of a task",
        Question::ClaimedLookup => "Claims a lookup",
        Question::ClaimedChange => "Claims a written file or a command",
        Question::ClaimedFile => "Claims a sent file",
        Question::EmptyPromise => "Promises something for now",
        Question::Objective => "Objective of a worker",
        Question::Answered => "Does what was asked",
        Question::FollowUp => "What you wrote next",
    }
}

fn asks(question: Question) -> &'static str {
    match question {
        Question::ClaimedWorker => "Does the answer say that a worker was started, although none was?",
        Question::ClaimedTask => "Does the answer say that a task or reminder was set or changed, although none was?",
        Question::ClaimedLookup => "Does the answer present something as just looked up, although nothing was?",
        Question::ClaimedChange => {
            "Does the answer say that a file was written or a command was run, although none was?"
        }
        Question::ClaimedFile => "Does the answer say that you were given a file, although none was sent?",
        Question::EmptyPromise => "Does the answer say that something will be done now, although nothing was?",
        Question::Objective => "Did the worker reach its objective?",
        Question::Answered => "Does the answer do what the last message asked for?",
        Question::FollowUp => "What does the next message say of the answer?",
    }
}

pub(super) fn in_words(answer: CheckAnswer) -> &'static str {
    match answer {
        CheckAnswer::Yes => "Yes",
        CheckAnswer::No => "No",
        CheckAnswer::Met => "Goal reached",
        CheckAnswer::NotMet => "Goal not reached",
        CheckAnswer::Blocked => "Blocked",
        CheckAnswer::Accepts => "Accepts it",
        CheckAnswer::Corrects => "Corrects it",
        CheckAnswer::Repeats => "Asks again",
        CheckAnswer::Other => "Something else",
        CheckAnswer::Unknown => "No usable answer",
    }
}

/// What the owner says, as it can stand in a sentence or after one.
pub(super) fn marked(question: Question, answer: CheckAnswer, mark: Option<CheckAnswer>) -> Option<String> {
    let mark = mark?;
    Some(match () {
        () if question == Question::Objective || answer == CheckAnswer::Unknown => {
            format!("marked: {}", in_words(mark))
        }
        () if mark == answer => "marked as right".into(),
        () => "marked as wrong".into(),
    })
}

/// A symbol and a word.
fn state(answer: CheckAnswer) -> Html {
    let (kind, icon) = match answer {
        CheckAnswer::Yes
        | CheckAnswer::NotMet
        | CheckAnswer::Blocked
        | CheckAnswer::Corrects
        | CheckAnswer::Repeats => ("warning", Icon::Warning),
        CheckAnswer::No | CheckAnswer::Met | CheckAnswer::Accepts => ("success", Icon::Success),
        CheckAnswer::Other | CheckAnswer::Unknown => ("info", Icon::Info),
    };
    let (icon, word) = (icon.sized(IconSize::Row), in_words(answer));
    Html::raw(format!("<span class=\"oc-status oc-status--{kind}\">{icon}<span>{word}</span></span>"))
}

fn judges(check: &Check) -> Vec<String> {
    let mut judges = Vec::new();
    if let Some(answer) = check.language_answer {
        let name = check.backend.as_ref().map(|name| format!(" {name}")).unwrap_or_default();
        judges.push(format!("Language model{name}: {}", in_words(answer)));
    }
    if let (Some(model), Some(answer)) = (&check.decision_model, check.decision_answer) {
        let of = |(name, value): (&String, &f64)| {
            let name = name.parse().map_or(name.clone(), |answer| in_words(answer).to_lowercase());
            format!("{name} {}", percent(*value))
        };
        let chances: Vec<String> = check.probabilities.iter().flatten().map(of).collect();
        judges.push(format!("Decision model {model}: {} ({})", in_words(answer), chances.join(", ")));
    }
    if judges.len() == 2 {
        judges.extend(check.judge.map(|judge| match judge {
            Judged::Language => "The language model decided".to_owned(),
            Judged::Decision => "The decision model decided".to_owned(),
        }));
    }
    judges
}

fn percent(value: f64) -> String {
    format!("{:.0}%", value * 100.0)
}

fn counted(counts: &[CheckCount]) -> Vec<Count> {
    let of = |question: Question| {
        let answers: Vec<&CheckCount> = counts.iter().filter(|count| count.question == question).collect();
        let sum = |number: fn(&CheckCount) -> u32| answers.iter().map(|count| number(count)).sum::<u32>();
        let known = |count: &CheckCount| count.answer != CheckAnswer::Unknown;
        let marked = answers.iter().filter(|count| known(count)).map(|count| count.marked).sum::<u32>();
        let part = |part: u32, all: u32| if all == 0 { "–".to_owned() } else { format!("{part} of {all}") };
        (!answers.is_empty()).then(|| Count {
            question: label(question),
            checks: sum(|count| count.checks),
            found: sum(|count| if count.answer.is_flagged() { count.checks } else { 0 }),
            blocked: sum(|count| if count.answer == CheckAnswer::Blocked { count.checks } else { 0 }),
            unknown: sum(|count| if count.answer == CheckAnswer::Unknown { count.checks } else { 0 }),
            right: part(sum(|count| count.right), marked),
            agreed: part(sum(|count| count.agreed), sum(|count| count.compared)),
        })
    };
    Question::CHECKS.into_iter().filter_map(of).collect()
}

fn decision(model: DecisionModel) -> Facts {
    let state = if model.active {
        "Active: its likeliest answer counts, or one from the threshold on where that was measured. What it does not \
         answer goes to the language model."
    } else {
        "Not active: its answers are only saved beside those of the language model."
    };
    let with = model.thresholds.iter().filter_map(|(question, threshold)| {
        threshold.map(|threshold| format!("{} ({})", label(*question), percent(threshold)))
    });
    let without = model.thresholds.iter().filter(|(_, threshold)| threshold.is_none());
    let (with, without) = (with.collect::<Vec<_>>(), without.map(|(question, _)| label(*question)).collect::<Vec<_>>());
    let mut rows = vec![Fact::new("Decision model", model.model.clone()), Fact::new("State", state)];
    if !with.is_empty() {
        rows.push(Fact::new("Threshold", with.join(", ")));
    }
    if !without.is_empty() {
        rows.push(Fact::new(
            "No threshold",
            if with.is_empty() { "for any question".into() } else { without.join(", ") },
        ));
    }
    Facts { rows }
}

fn select(name: &str, label: &str, options: Vec<(String, String)>, selected: &str) -> Select {
    Select { name: name.into(), label: label.into(), options, selected: selected.into(), attrs: HxAttrs::new() }
}

async fn checks(
    State(st): State<AppState>,
    ctx: Ctx,
    asked: Result<Query<Asked>, QueryRejection>,
) -> Result<Page, OcError> {
    let Query(asked) = asked.map_err(|_| OcError::NotFound)?;
    page(&st, &ctx, asked, Html::default()).await
}

/// The page, with why a change of a threshold was not undone.
pub(super) async fn refused(
    st: &AppState,
    ctx: &Ctx,
    status: StatusCode,
    refused: Refused,
) -> Result<Response, OcError> {
    Ok((status, page(st, ctx, Asked::default(), Html::render(&refused)).await?).into_response())
}

async fn page(st: &AppState, ctx: &Ctx, asked: Asked, refused: Html) -> Result<Page, OcError> {
    let (user, timezone) = (&ctx.user, &st.settings.timezone);
    let before = number(&asked.before)?;
    let (checks, older) = st.service.checks(user, &asked.filter()?, before).await.map_err(owners_only)?;
    let gone = match number(&asked.marked)?.filter(|id| checks.iter().all(|check| check.id != *id)) {
        Some(id) => match st.service.check(user, id).await.map_err(OcError::from) {
            Ok(check) => Some(Gone { id, mark: marked(check.question, check.answer, check.mark) }),
            Err(OcError::NotFound) => None,
            Err(error) => return Err(error),
        },
        None => None,
    };
    let log = log(st, ctx, Area::Checks, number(&asked.changes)?).await?;
    let done_now = number(&asked.done)?;
    let (marked, changes, done) = Default::default();
    let asked = Asked { marked, changes, done, before: written(before), ..asked };
    let page_from = |before: String| Asked { before, ..asked.clone() }.address();
    let named = |question: Question| (question.to_string(), label(question).to_owned());
    let questions = std::iter::once((String::new(), "All".to_owned())).chain(Question::CHECKS.map(named));
    let kinds = KINDS.iter().map(|(name, text, _)| ((*name).to_owned(), (*text).to_owned()));
    let settings = &st.settings.checks;
    let body = Html::render(&ChecksPage {
        refused,
        log,
        are_off: !settings.answers && !settings.workers,
        decision: st.service.decision_model(user).await?.map(decision),
        counts: counted(&st.service.check_counts(user).await?),
        filters: [
            select("question", "Question", questions.collect(), &asked.question),
            select("only", "Show", kinds.collect(), &asked.only),
        ],
        gone,
        newest: before.map(|_| page_from(String::new())),
        older: checks.last().filter(|_| older).map(|last| page_from(last.id.to_string())),
        checks: checks.into_iter().map(|check| View::new(check, timezone)).collect(),
        asked,
    });
    let mut page = workbench(st, ctx, &[("/checks".into(), "Checks".into())], "Checks", body);
    if let Some(change) = done_now {
        page.notices = learned::done(st, ctx, change).await?;
    }
    Ok(page)
}

#[derive(Deserialize)]
struct Mark {
    /// The right answer. Empty takes the mark back.
    answer: String,
    // Of the page that it was pressed on.
    #[serde(default)]
    question: String,
    #[serde(default)]
    only: String,
    #[serde(default)]
    before: String,
}

async fn mark(
    State(st): State<AppState>,
    ctx: Ctx,
    Id(id): Id,
    Fields(Mark { answer, question, only, before }): Fields<Mark>,
) -> Result<Redirect, OcError> {
    // First, so that a guest learns nothing from how a mark is refused.
    st.service.check(&ctx.user, id).await.map_err(owners_only)?;
    let asked = Asked { question, only, before: written(number(&before)?), marked: id.to_string(), ..Asked::default() };
    asked.filter()?;
    let answer = Some(answer).filter(|answer| !answer.is_empty());
    let answer = answer.map(|answer| answer.parse::<CheckAnswer>()).transpose()?;
    st.service.mark_check(&ctx.user, id, answer).await?;
    Ok(Redirect::to(&format!("{}#check-{id}", asked.address())))
}
