//! Looks for what connects memories that seem to have nothing to do with each other.

use std::collections::{BTreeSet, HashSet};

use jiff::civil::Date;
use serde_json::{Value, json};

use super::material::{Remembered, is_new_beside};
use super::recipes::Recipe;
use super::{Material, Phase, PhaseName, Written};
use crate::error::Error;

const NONE_APART: &str = "No two memories lie as far from each other as the recipe wants.";

pub struct Association(Remembered);

impl Association {
    pub fn new(remembered: Remembered) -> Self {
        Self(remembered)
    }
}

impl Phase for Association {
    fn name(&self) -> PhaseName {
        PhaseName::Association
    }

    async fn material(&self, recipe: &Recipe, night: Date) -> Result<Result<Material, String>, Error> {
        let settings = recipe.settings;
        let pairs = settings.seeds as usize / 2;
        let drawn = self.0.draw(recipe, night, HashSet::new(), move |drawn| {
            let found = drawn.pairs(pairs, settings.low, settings.high);
            let end = format!("Write at most {} sentences. Answer with JSON only.", settings.most);
            (!found.is_empty()).then(|| drawn.material(&found, &end, schema(), settings.most))
        });
        Ok(drawn.await?.and_then(|material| material.ok_or_else(|| NONE_APART.to_owned())))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        let dreams = answer["dreams"].as_array().into_iter().flatten();
        let written = dreams.filter_map(|dream| {
            let text = dream["text"].as_str()?;
            let numbers = dream["from"].as_array()?.iter().filter_map(Value::as_u64);
            let places = numbers.filter_map(|number| usize::try_from(number).ok()?.checked_sub(1));
            let from: BTreeSet<i64> = places.filter_map(|place| material.memories.get(place).copied()).collect();
            (from.len() >= 2 && is_new_beside(text, &material.texts)).then(|| Written::Memory {
                text: text.to_owned(),
                from: from.into_iter().collect(),
                outside: material.outside,
            })
        });
        written.collect()
    }
}

fn schema() -> Value {
    json!({
        "type": "object", "required": ["dreams"], "additionalProperties": false,
        "properties": {"dreams": {"type": "array", "items": {
            "type": "object", "required": ["from", "text"], "additionalProperties": false,
            "properties": {"from": {"type": "array", "items": {"type": "integer"}}, "text": {"type": "string"}},
        }}},
    })
}
