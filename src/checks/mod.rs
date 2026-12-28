//! Whether an answer claims what did not happen, and whether a worker has reached its objective: what is asked, what a
//! judge is shown, and who judges.

mod evidence;
mod judge;
mod questions;
mod repeats;

pub(crate) use evidence::experience;
pub use evidence::{Evidence, evidence, under_way};
pub(crate) use judge::decide;
pub use judge::{DecisionModel, Judgement, Judges, likeliest};
pub use questions::{Call, Facts, Wordings, correction, doubt};
pub(crate) use questions::{asks_for_status, calls, changes};
pub use repeats::{is_alike, is_repeated};
