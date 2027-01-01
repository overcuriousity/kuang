//! Whether an answer claims what did not happen, and whether a worker has reached its objective: what is asked, what a
//! judge is shown, and who judges. Also who decides in place of the owner about what Kuang learns and plans.

mod decide;
mod evidence;
mod judge;
mod questions;
mod repeats;

pub use decide::{Asked, Decided, Decider, Matter};
pub(crate) use evidence::own_words;
pub use evidence::{Evidence, evidence, follow_up, looking_back, under_way};
pub(crate) use evidence::{Worked, experience, finished, of_case, reasoned, revising, used, work};
pub use judge::{DecisionModel, Judgement, Judges, likeliest};
pub(crate) use judge::{decide, fitted};
pub use questions::{Call, Facts, Wordings, correction, doubt};
pub(crate) use questions::{asks_for_status, calls, changes};
pub use repeats::{is_alike, is_repeated};

use crate::store::Question;

/// Whether an answer to the question of this name depends on from which probability on yes counts. The others have more
/// than two answers, of which the likeliest counts.
pub(crate) fn has_threshold(question: &str) -> bool {
    question.parse::<Question>().is_ok_and(|question| question != Question::FollowUp)
        || Matter::ALL.into_iter().any(|matter| matter.as_str() == question && matter.is_yes_or_no())
}
