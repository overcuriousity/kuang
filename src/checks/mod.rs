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
pub(crate) use evidence::{experience, used, work};
pub(crate) use judge::decide;
pub use judge::{DecisionModel, Judgement, Judges, likeliest};
pub use questions::{Call, Facts, Wordings, correction, doubt};
pub(crate) use questions::{asks_for_status, calls, changes};
pub use repeats::{is_alike, is_repeated};
