//! The part of the page of the loops that is about dreaming.

use askama::Template;
use oc_kit::OcError;
use oc_kit::ui::Html;

use super::turn::visible;
use super::{Ctx, learned, memories};
use crate::engine::prompt::shown;
use crate::service::dreams::{Dreaming, ForecastView, NightView, RecipeView, predicted};
use crate::state::AppState;
use crate::store::changes::Area;
use crate::store::{Dreamt, ForecastState};
use crate::tools::path::one_line;

#[derive(Template)]
#[template(path = "dreams.html")]
struct DreamsPart {
    told: String,
    /// Why the last night had fewer dreams than it could have had.
    why: Option<String>,
    dreamt: Vec<DreamtView>,
    /// How many there are in each state.
    predicted: String,
    forecasts: Vec<OneForecast>,
    recipes: Vec<OneRecipe>,
    is_log_open: bool,
    log: Html,
}

struct DreamtView {
    /// Such as `memory-3`.
    id: String,
    text: Html,
    name: String,
    place: String,
    state: &'static str,
    use_of: &'static str,
    outside: bool,
    recipe: i64,
}

struct OneForecast {
    id: i64,
    text: Html,
    counted: String,
    state: &'static str,
    certain: Option<String>,
    since: String,
    /// The number, and where it stands in the log.
    change: Option<(i64, String)>,
}

struct OneRecipe {
    view: RecipeView,
    why: Html,
    task: Option<Html>,
    change: Option<(i64, String)>,
}

fn checks_in_words(state: ForecastState) -> &'static str {
    match state {
        ForecastState::Checking => "Being checked",
        ForecastState::Kept => "In use",
        ForecastState::Dropped => "Dropped",
    }
}

impl DreamtView {
    /// Nothing for what this page does not know.
    fn new(recipe: i64, of: &Dreamt) -> Option<Self> {
        let (id, name, place, state) = match (of.memory, of.forecast) {
            (Some(memory), _) => (
                format!("memory-{memory}"),
                format!("Memory {memory}"),
                memories::place_of(memory),
                memories::state_name(of.state?),
            ),
            (None, Some(forecast)) => (
                format!("forecast-{forecast}"),
                format!("Prediction {forecast}"),
                format!("#forecast-{forecast}"),
                checks_in_words(of.checks?),
            ),
            (None, None) => return None,
        };
        let use_of = match (of.useful, of.judged) {
            (Some(true), _) => "Was of use",
            (Some(false), _) => "Was of no use",
            (None, true) => "Went with what it was made from",
            (None, false) => "Not known yet whether it is of use",
        };
        // Only its number is left of one that was deleted long ago.
        let text = if of.text.is_empty() { visible("Deleted for good") } else { visible(&one_line(&of.text)) };
        Some(Self { id, text, name, place, state, use_of, outside: of.outside, recipe })
    }
}

fn in_log(change: Option<i64>) -> Option<(i64, String)> {
    change.map(|change| (change, learned::place_of(Area::Dreams, change)))
}

/// `from` is the first change of the log that is shown. Without it, that is the newest.
pub(super) async fn part(st: &AppState, ctx: &Ctx, dreaming: Dreaming, from: Option<i64>) -> Result<Html, OcError> {
    let timezone = &st.settings.timezone;
    let Dreaming { told, night, forecasts, recipes, .. } = dreaming;
    let (why, dreams) = match night {
        Some(NightView { why, dreams, .. }) => (why, dreams),
        None => (None, Vec::new()),
    };
    let dreamt = dreams.iter().flat_map(|dream| dream.wrote.iter().map(|of| (dream.recipe, of)));
    let forecast = |of: &ForecastView| OneForecast {
        id: of.id,
        text: visible(&one_line(&of.text)),
        counted: of.counted(),
        state: checks_in_words(of.state),
        // Never more certain than it is.
        certain: of.certainty.map(|certainty| format!("{:.0}% certain", (certainty * 100.0).floor())),
        since: shown(of.created_at, timezone, "%Y-%m-%d"),
        change: in_log(of.change),
    };
    let recipe = |view: RecipeView| OneRecipe {
        why: visible(&one_line(&view.why)),
        task: view.task.as_deref().map(|task| visible(&one_line(task))),
        change: in_log(view.change),
        view,
    };
    Ok(Html::render(&DreamsPart {
        told: told.into_iter().next().unwrap_or_default(),
        why,
        dreamt: dreamt.filter_map(|(recipe, of)| DreamtView::new(recipe, of)).collect(),
        predicted: predicted(&forecasts).unwrap_or_default(),
        forecasts: forecasts.iter().map(forecast).collect(),
        recipes: recipes.into_iter().map(recipe).collect(),
        is_log_open: from.is_some(),
        log: learned::log(st, ctx, Area::Dreams, from).await?,
    }))
}
