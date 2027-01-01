//! The recipes of dreams, and which of them a night uses: those whose dreams were of use get more of its requests.

use std::collections::{BTreeMap, BTreeSet};

use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use super::PhaseName;
use crate::evolution::odds::Random;
use crate::evolution::rules::{DREAM_BEFORE, DREAM_NIGHTS};

/// In the prompt of a phase, what stands below is the form of the answer. Code reads that, so no recipe changes it.
pub(crate) const FORMAT: &str = "<!-- format -->";

/// What a phase does with them stands there. Between which numbers they lie is in `rules.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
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

    /// Each has one draw of what its share of use may be, and the highest is taken. One that is hardly known can have a high
    /// one, so it has its turn now and then.
    fn draw_one(&self, phase: Option<PhaseName>, random: &mut Random) -> Option<Recipe> {
        let (useful, useless) = DREAM_BEFORE;
        let of_phase = self.known.iter().filter(|known| phase.is_none_or(|phase| known.recipe.phase == phase));
        let drawn = of_phase.map(|known| (random.beta(useful + known.useful, useless + known.useless), known));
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
