//! Looks for the general rule behind memories that are similar. They stay as they are, because each says more than the rule.

use jiff::civil::Date;
use serde_json::{Value, json};

use super::material::{Remembered, is_new_beside};
use super::recipes::Recipe;
use super::{Material, Phase, PhaseName, Written};
use crate::error::Error;

/// Two alike can be chance.
const FEWEST_MEMBERS: usize = 3;
/// For so many nights none of a group is looked at again.
const NIGHTS_OF_REST: i32 = 14;
const NO_GROUP: &str = "No three memories are similar enough that were not dreamt about in the last 14 nights.";
const END: &str = "Write one sentence. Answer with JSON only.";

pub struct Schema(Remembered);

impl Schema {
    pub fn new(remembered: Remembered) -> Self {
        Self(remembered)
    }
}

impl Phase for Schema {
    fn name(&self) -> PhaseName {
        PhaseName::Schema
    }

    async fn material(&self, recipe: &Recipe, night: Date) -> Result<Result<Material, String>, Error> {
        let settings = recipe.settings;
        let rested = night.checked_sub(jiff::Span::new().days(NIGHTS_OF_REST)).map_err(|_| Error::Impossible)?;
        let resting = self.0.store.dreamt_from_since(self.name(), &rested.to_string()).await?;
        let drawn = self.0.draw(recipe, night, resting, move |drawn| {
            let group = drawn.group(FEWEST_MEMBERS, settings.seeds as usize, settings.high)?;
            Some(drawn.material(&group, END, schema(), 1))
        });
        Ok(drawn.await?.and_then(|material| material.ok_or_else(|| NO_GROUP.to_owned())))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        let rule = answer["rule"].as_str().filter(|rule| is_new_beside(rule, &material.texts));
        let written = rule.map(|rule| Written::Memory {
            text: rule.to_owned(),
            from: material.memories.clone(),
            outside: material.outside,
        });
        written.into_iter().collect()
    }
}

fn schema() -> Value {
    json!({
        "type": "object", "required": ["rule"], "additionalProperties": false,
        "properties": {"rule": {"type": "string"}},
    })
}
