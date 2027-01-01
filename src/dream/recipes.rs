//! The recipes of dreams, and which of them a night uses: those whose dreams were of use get more of its requests.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::PhaseName;
use super::schema::FEWEST_MEMBERS;
use crate::evolution::odds::Random;
use crate::evolution::rules::{
    DREAM_BEFORE, DREAM_DAYS_BACK, DREAM_HIGH, DREAM_LOW, DREAM_MOST, DREAM_NIGHTS, DREAM_SEEDS,
};

/// In the prompt of a phase, what stands below is the form of the answer. Code reads that, so no recipe changes it.
pub(crate) const FORMAT: &str = "<!-- format -->";

/// What a phase does with them stands there. Between which numbers they lie is in `rules.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct RecipeSettings {
    /// How many memories a dream is made from.
    pub seeds: u32,
    /// How similar two of them are, from...
    pub low: f64,
    /// ...to.
    pub high: f64,
    /// How much one dream may write.
    pub most: u32,
    pub days_back: u32,
}

/// By so many the share of each recipe is known to about one in a hundred.
const SHARE_DRAWS: u32 = 2_000;
/// The two bounds of an association lie at least so far apart, or there are hardly any pairs between them.
const NARROWEST: f64 = 0.1;

impl RecipeSettings {
    /// Those of them that the phase goes by, in words.
    pub(crate) fn told(self, phase: PhaseName) -> String {
        let Self { seeds, low, high, most, days_back } = self;
        let results = if most == 1 { "1 result".to_owned() } else { format!("{most} results") };
        match phase {
            PhaseName::Association => {
                format!("Up to {seeds} memories in pairs that are alike by {low} to {high}, up to {results}")
            }
            PhaseName::Schema => {
                format!("{FEWEST_MEMBERS} to {seeds} memories that are alike by at least {high}, 1 result")
            }
            PhaseName::Prediction => format!("Your messages of the last {days_back} days, up to {results}"),
            PhaseName::WhatIf => format!("Up to {results}"),
        }
    }

    /// With one number moved by a quarter of its range, up or down, and what that is in words. Only one that the phase goes by,
    /// or nothing would change. Nothing if all that this can give are in `taken`.
    pub fn moved(self, phase: PhaseName, random: &mut Random, taken: &[Self]) -> Option<(Self, String)> {
        let whole = |now: u32, range: &RangeInclusive<u32>, up: bool| {
            let step = (range.end() - range.start()).div_ceil(4);
            let to = if up { now.saturating_add(step) } else { now.saturating_sub(step) };
            to.clamp(*range.start(), *range.end())
        };
        let share = |now: f64, range: &RangeInclusive<f64>, up: bool| {
            let step = (range.end() - range.start()) / 4.0;
            let to = if up { now + step } else { now - step };
            (to.clamp(*range.start(), *range.end()) * 1000.0).round() / 1000.0
        };
        let (is_pairs, is_rule) = (phase == PhaseName::Association, phase == PhaseName::Schema);
        let mut ways = Vec::new();
        for up in [true, false] {
            if is_pairs || is_rule {
                let seeds = whole(self.seeds, &DREAM_SEEDS, up);
                let why = format!("with up to {seeds} memories instead of {}", self.seeds);
                ways.push((Self { seeds, ..self }, why));
                let high = share(self.high, &DREAM_HIGH, up);
                let end = if is_rule { "least" } else { "most" };
                let why = format!("with memories that are alike by at {end} {high} instead of {}", self.high);
                ways.push((Self { high, ..self }, why));
            }
            if is_pairs {
                let low = share(self.low, &DREAM_LOW, up);
                let why = format!("with memories that are alike by at least {low} instead of {}", self.low);
                ways.push((Self { low, ..self }, why));
            }
            if !is_rule {
                let most = whole(self.most, &DREAM_MOST, up);
                ways.push((Self { most, ..self }, format!("with up to {most} results instead of {}", self.most)));
            }
            if phase == PhaseName::Prediction {
                let days_back = whole(self.days_back, &DREAM_DAYS_BACK, up);
                let why = format!("by the last {days_back} days instead of {}", self.days_back);
                ways.push((Self { days_back, ..self }, why));
            }
        }
        ways.retain(|(to, _)| {
            let has_room = !is_pairs || to.high - to.low >= NARROWEST;
            has_room && *to != self && !taken.contains(to)
        });
        random.shuffle(&mut ways);
        ways.pop()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Recipe {
    pub id: i64,
    pub phase: PhaseName,
    pub settings: RecipeSettings,
    /// What stands in place of the task in the prompt of the phase. Empty if nothing does, so that an update of Kuang, or a
    /// file of the owner, reaches the recipe.
    pub prompt: String,
    pub parent: Option<i64>,
    pub why: String,
}

impl Recipe {
    /// The whole system prompt. `bundled` is that of the phase.
    pub fn text(&self, bundled: &str) -> String {
        let (task, form) = bundled.split_once(FORMAT).unwrap_or((bundled, ""));
        let task = if self.prompt.trim().is_empty() { task } else { &self.prompt };
        [task.trim(), form.trim()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n")
    }
}

/// Those that Kuang begins with: the values of Wintermute, one nearer and one farther. In associations and rules that is how
/// similar the memories are, in predictions how long ago what they are made from was.
pub(crate) const FIRST: [(PhaseName, RecipeSettings, &str); 9] = {
    const fn of(seeds: u32, low: f64, high: f64, most: u32, days_back: u32) -> RecipeSettings {
        RecipeSettings { seeds, low, high, most, days_back }
    }
    const KNOWN: &str = "As Wintermute dreamt.";
    const NEARER: &str = "Nearer than Wintermute dreamt.";
    const FARTHER: &str = "Farther than Wintermute dreamt.";
    [
        (PhaseName::Association, of(8, 0.3, 0.6, 5, 30), KNOWN),
        (PhaseName::Association, of(8, 0.45, 0.75, 5, 30), NEARER),
        (PhaseName::Association, of(8, 0.15, 0.45, 5, 30), FARTHER),
        (PhaseName::Schema, of(8, 0.3, 0.6, 1, 30), KNOWN),
        (PhaseName::Schema, of(8, 0.3, 0.75, 1, 30), NEARER),
        (PhaseName::Schema, of(8, 0.3, 0.5, 1, 30), FARTHER),
        (PhaseName::Prediction, of(8, 0.3, 0.6, 3, 30), KNOWN),
        (PhaseName::Prediction, of(8, 0.3, 0.6, 3, 14), NEARER),
        (PhaseName::Prediction, of(8, 0.3, 0.6, 3, 60), FARTHER),
    ]
};

/// A recipe in use, and what became of what its dreams have written.
#[derive(Debug, Clone, PartialEq)]
pub struct Known {
    pub recipe: Recipe,
    pub useful: u32,
    pub useless: u32,
    /// How many requests brought nothing that was saved.
    pub empty: u32,
}

/// All that a night has to know to draw.
#[derive(Debug, Clone, PartialEq)]
pub struct Recipes {
    /// How many requests there are.
    pub requests: u32,
    pub known: Vec<Known>,
    /// The last night in which each phase had a request.
    pub last: BTreeMap<PhaseName, Date>,
}

impl Recipes {
    /// One for each request, in the order in which they are made. First come the phases that have waited for too long, the one
    /// that has waited longest before the others.
    pub fn draw(&self, night: Date, random: &mut Random) -> Vec<Recipe> {
        let phases: BTreeSet<PhaseName> = self.known.iter().map(|known| known.recipe.phase).collect();
        let has_waited = |last: &Date| night.since(*last).is_ok_and(|nights| nights.get_days() >= DREAM_NIGHTS);
        let mut due: Vec<(Option<Date>, PhaseName)> =
            phases.into_iter().map(|phase| (self.last.get(&phase).copied(), phase)).collect();
        due.retain(|(last, _)| last.as_ref().is_none_or(has_waited));
        due.sort_unstable();
        let first = due.into_iter().map(|(_, phase)| Some(phase));
        let requests = usize::try_from(self.requests).unwrap_or(usize::MAX);
        first.chain(std::iter::repeat(None)).take(requests).map_while(|phase| self.draw_one(phase, random)).collect()
    }

    /// Which part of the requests that are not taken by a phase that waits each recipe gets, by its number. Found by drawing often,
    /// always with the same seed, so that it only changes with what is known.
    pub(crate) fn shares(&self) -> BTreeMap<i64, f64> {
        let mut random = Random::seeded("shares");
        let mut shares: BTreeMap<i64, f64> = self.known.iter().map(|known| (known.recipe.id, 0.0)).collect();
        for recipe in (0..SHARE_DRAWS).filter_map(|_| self.draw_one(None, &mut random)) {
            *shares.entry(recipe.id).or_default() += 1.0 / f64::from(SHARE_DRAWS);
        }
        shares
    }

    /// Each has one draw of what its share of use may be, and the highest is taken. One that is hardly known can have a high
    /// one, so it has its turn now and then. A request that brought nothing counts as one without use, because a night has only
    /// so many.
    fn draw_one(&self, phase: Option<PhaseName>, random: &mut Random) -> Option<Recipe> {
        let (useful, useless) = DREAM_BEFORE;
        let of_phase = self.known.iter().filter(|known| phase.is_none_or(|phase| known.recipe.phase == phase));
        let drawn =
            of_phase.map(|known| (random.beta(useful + known.useful, useless + known.useless + known.empty), known));
        drawn.max_by(|(one, _), (other, _)| one.total_cmp(other)).map(|(_, known)| known.recipe.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evolution::rules::{DREAM_DAYS_BACK, DREAM_HIGH, DREAM_LOW, DREAM_MOST, DREAM_SEEDS};

    #[test]
    fn the_first_recipes_lie_between_their_limits_and_differ() {
        for (place, (phase, settings, why)) in FIRST.iter().enumerate() {
            let RecipeSettings { seeds, low, high, most, days_back } = settings;
            let fits = DREAM_SEEDS.contains(seeds)
                && DREAM_LOW.contains(low)
                && DREAM_HIGH.contains(high)
                && DREAM_MOST.contains(most)
                && DREAM_DAYS_BACK.contains(days_back);
            assert!(fits && low < high, "{phase:?}, {why}");
            assert!(FIRST[..place].iter().all(|(of, other, _)| (of, other) != (phase, settings)), "{phase:?}, {why}");
        }
    }

    #[test]
    fn a_recipe_changes_the_task_and_never_the_form() {
        let mut recipe = Recipe {
            id: 1,
            phase: PhaseName::Schema,
            settings: FIRST[3].1,
            prompt: String::new(),
            parent: None,
            why: String::new(),
        };
        let bundled = "Find a rule.\n\n<!-- format -->\nAnswer with JSON.\n";
        assert_eq!(recipe.text(bundled), "Find a rule.\n\nAnswer with JSON.");
        recipe.prompt = "Find a better rule.\n".to_owned();
        assert_eq!(recipe.text(bundled), "Find a better rule.\n\nAnswer with JSON.");
        assert_eq!(recipe.text("Find a rule."), "Find a better rule.");
    }
}
