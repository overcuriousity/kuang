//! What the owner sees of dreaming: what the last night has brought, what Kuang expects, and by which recipes it dreams.

use oc_kit::OcError;
use serde::Serialize;
use time::OffsetDateTime;
use utoipa::ToSchema;

use super::{Service, ServiceParts, counted};
use crate::dream::recipes::{RecipeSettings, Recipes};
use crate::dream::{AWAY, NO_REQUESTS, PhaseName};
use crate::error::Error;
use crate::evolution::rules::DREAM_AWAY;
use crate::store::{Dream, DreamEnd, ForecastRow, ForecastState, NightOfDreams, RecipeRow};

const OFF: &str = "Dreaming is off. Turn it on in the configuration, with dreams = true under app.evolution.";
const NEVER: &str =
    "Kuang has not dreamt yet. That takes at least 10 memories, or messages on 7 different days. It dreams at night.";

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Dreaming {
    pub on: bool,
    /// The last night and the predictions, in a line each.
    pub told: Vec<String>,
    /// The last night that has begun. Nothing before the first one.
    pub night: Option<NightView>,
    pub forecasts: Vec<ForecastView>,
    /// Those in use.
    pub recipes: Vec<RecipeView>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NightView {
    /// The date on which it began, such as `2026-12-31`.
    pub night: String,
    /// What the dreams have brought, in a sentence, or that there were none.
    pub told: String,
    /// Why there were none, or fewer than there could have been.
    pub why: Option<String>,
    /// How many dreams were asked for, with those that failed or were given up.
    pub requests: u32,
    pub dreams: Vec<Dream>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ForecastView {
    pub id: i64,
    pub text: String,
    pub state: ForecastState,
    /// On so many days it was checked.
    pub days: u32,
    /// On so many of them it came true.
    pub hits: u32,
    /// How often the same could have happened at other times of the same length, and how often it did.
    pub others: u32,
    pub others_hit: u32,
    /// How certain it was at the last look that it does better than these. Nothing before the first look.
    pub certainty: Option<f64>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// The last change in the log about it, which can be undone unless that was done already.
    pub change: Option<i64>,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RecipeView {
    pub id: i64,
    pub phase: PhaseName,
    pub settings: RecipeSettings,
    /// The settings that count for this phase, in words.
    pub told: String,
    /// What stands in place of the task in the prompt. Nothing if that is the one that comes with Kuang, or the owner's own.
    pub task: Option<String>,
    /// The recipe that it is a changed copy of.
    pub parent: Option<i64>,
    pub why: String,
    /// Of what it has written, so much was of use, of no use, or is still open.
    pub useful: u32,
    pub useless: u32,
    pub open: u32,
    /// Answers that had found nothing, and those of which nothing could be used, with requests that failed.
    pub empty: u32,
    pub refused: u32,
    /// Which part of the requests it gets, from 0 to 1. Nothing if this phase is not dreamt now.
    pub share: Option<f64>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// The last change in the log about it. The first ones have none.
    pub change: Option<i64>,
}

impl ForecastView {
    pub fn counted(&self) -> String {
        let Self { days, hits, others, others_hit, .. } = self;
        match days {
            0 => "Not checked yet. Only days count on which you write.".to_owned(),
            _ => format!(
                "It came true on {hits} of {}, and at other times in {others_hit} of {}.",
                counted(*days, "day"),
                counted(*others, "case")
            ),
        }
    }
}

impl RecipeView {
    /// What became of what it has written, in two parts of a sentence.
    pub fn record(&self) -> Vec<String> {
        let Self { useful, useless, open, empty, refused, .. } = self;
        if useful + useless + open + empty + refused == 0 {
            return vec!["Nothing known yet".to_owned()];
        }
        vec![
            format!("{useful} of use, {useless} of no use, {open} not known yet"),
            format!("{} without a find, {refused} that could not be used", counted(*empty, "answer")),
        ]
    }

    pub fn percent(&self) -> Option<String> {
        self.share.map(|share| format!("{:.0}% of the requests", share * 100.0))
    }
}

impl From<ForecastRow> for ForecastView {
    fn from(row: ForecastRow) -> Self {
        let ForecastRow { id, text, state, certainty, created_at, days, hits, others, others_hit, change } = row;
        Self { id, text, state, days, hits, others, others_hit, certainty, created_at, change }
    }
}

impl RecipeView {
    fn new(row: RecipeRow, share: Option<f64>) -> Self {
        let RecipeRow { id, phase, settings, prompt, parent, why, created_at, .. } = row;
        let RecipeRow { useful, useless, open, empty, refused, change, .. } = row;
        let (settings, told) = (settings.0, settings.0.told(phase));
        let task = (!prompt.trim().is_empty()).then_some(prompt);
        Self {
            id,
            phase,
            settings,
            told,
            task,
            parent,
            why,
            useful,
            useless,
            open,
            empty,
            refused,
            share,
            created_at,
            change,
        }
    }
}

impl NightView {
    fn new(NightOfDreams { night, requests, away, why, is_over }: NightOfDreams, dreams: Vec<Dream>) -> Self {
        let came = |of: DreamEnd| dreams.iter().filter(|dream| dream.came == of).count();
        let wrote = || dreams.iter().flat_map(|dream| &dream.wrote);
        let memories = wrote().filter(|written| written.memory.is_some()).count();
        let parts: Vec<String> =
            [(memories, "memory", "memories"), (wrote().count() - memories, "prediction", "predictions")]
                .into_iter()
                .filter(|(count, ..)| *count > 0)
                .map(|(count, one, many)| format!("{count} {}", if count == 1 { one } else { many }))
                .collect();
        let made = requests.unwrap_or_default();
        let told = match (made, requests) {
            (0, None) if !is_over => "not over yet, and Kuang dreams last.".to_owned(),
            (0, None) => "no dreams. Kuang did not come to dreaming.".to_owned(),
            (0, Some(_)) => "no dreams.".to_owned(),
            (_, _) if parts.is_empty() => format!("{} brought nothing.", counted(made, "request")),
            (_, _) => format!("{} brought {}.", counted(made, "request"), parts.join(" and ")),
        };
        let (empty, unusable) = (came(DreamEnd::Nothing), came(DreamEnd::Refused) + came(DreamEnd::Failed));
        let rest = match (empty, unusable) {
            (0, 0) => String::new(),
            (empty, 0) => format!(" Nothing was found in {empty}."),
            (0, unusable) => format!(" In {unusable} there was nothing of use."),
            (empty, unusable) => format!(" Nothing was found in {empty}, and in {unusable} there was nothing of use."),
        };
        // That is only noted as a count.
        let gone =
            (away >= DREAM_AWAY).then_some(AWAY).filter(|away| why.as_ref().is_none_or(|why| !why.contains(away)));
        let why: Vec<&str> = why.as_deref().into_iter().chain(gone).collect();
        let why = (!why.is_empty()).then(|| why.join(" "));
        Self { told: format!("Night of {night}: {told}{rest}"), night, why, requests: made, dreams }
    }
}

impl Service {
    pub(super) async fn dreaming(&self, now: OffsetDateTime) -> Result<Dreaming, Error> {
        let ServiceParts { store, settings, .. } = &*self.parts;
        let on = settings.dreams();
        let night = match store.last_night_of_dreams().await? {
            Some(night) => {
                let dreams = store.dreams_of(&night.night).await?;
                Some(NightView::new(night, dreams))
            }
            None => None,
        };
        let forecasts: Vec<ForecastView> =
            store.forecasts_with_checks(now).await?.into_iter().map(ForecastView::from).collect();
        let recipes: Recipes = store.recipes(&settings.dream_phases(), settings.evolution.dream_requests).await?;
        // A chat must not wait for so many draws.
        let shares = tokio::task::spawn_blocking(move || recipes.shares()).await;
        let shares = shares.map_err(|error| OcError::internal(format!("drawing recipes has failed: {error}")))?;
        let recipes = store.recipes_in_use().await?.into_iter();
        let recipes = recipes.map(|row| {
            let share = shares.get(&row.id).copied();
            RecipeView::new(row, share)
        });
        let first = match &night {
            _ if !on => OFF.to_owned(),
            _ if settings.evolution.dream_requests == 0 => NO_REQUESTS.to_owned(),
            None => NEVER.to_owned(),
            Some(night) => night.told.clone(),
        };
        let told = std::iter::once(first).chain(predicted(&forecasts)).collect();
        Ok(Dreaming { on, told, night, recipes: recipes.collect(), forecasts })
    }
}

/// How many predictions there are in each state. Nothing if there are none.
pub fn predicted(forecasts: &[ForecastView]) -> Option<String> {
    let [checking, kept, dropped] = [ForecastState::Checking, ForecastState::Kept, ForecastState::Dropped]
        .map(|state| forecasts.iter().filter(|forecast| forecast.state == state).count());
    (!forecasts.is_empty())
        .then(|| format!("Predictions: {checking} being checked, {kept} in use, {dropped} dropped not long ago"))
}
