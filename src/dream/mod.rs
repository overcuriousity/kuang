//! Dreaming: at night a model makes something new of what Kuang knows, and each time that is done by a recipe. What becomes of
//! it decides later which recipes are used more.
//!
//! A phase collects the material and checks the answer, both by code. All else is the same for each of them and stands here:
//! whose turn it is, the request, and saving what came of it.

pub mod association;
pub mod forecasts;
pub mod material;
pub mod prediction;
pub mod recipes;
pub mod schema;
mod sentence;

use std::borrow::Cow;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use jiff::civil::{Date, Time};
use oc_kit::OcError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use utoipa::ToSchema;

use self::forecasts::Said;
use self::recipes::Recipe;
use crate::error::Error;
use crate::evolution::odds::Random;
use crate::evolution::rules::{DREAM_AWAY, DREAM_FAILED, FORECAST_OPEN, FORECAST_WEEKLY};
use crate::llm::Pool;
use crate::memory::asking::{Answer, Asker, Question, is_an_example};
use crate::memory::valid;
use crate::store::{DreamOf, Store};
use crate::tools::redact::Redactor;

/// For five sentences with what they are made from.
const MAX_TOKENS: u32 = 1024;
const TOO_LONG: &str = "What a dream is made from does not fit the model. Check context_size of its backend.";
pub(crate) const NO_REQUESTS: &str = "Kuang does not dream, because app.evolution.dream_requests is 0.";
const NO_RECIPES: &str = "Kuang did not dream, because no recipe is in use.";
/// For a run, or because the server was stopped.
const GIVEN_UP: &str = "A dream was given up for something else, which cost the night a request.";
const FAILED: &str = "Kuang stopped dreaming, because three dreams in a row have failed.";
const ONCE: &str =
    "More predictions can come in the next night, because nothing that they are made from changes before.";
pub(crate) const AWAY: &str = "Kuang stopped dreaming, because no model answered.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, sqlx::Type, Serialize, Deserialize, ToSchema)]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum PhaseName {
    /// Finds what distant memories have in common.
    Association,
    /// Finds the rule behind similar ones.
    Schema,
    Prediction,
    /// Proposes changes of Kuang's own setup.
    WhatIf,
}

impl PhaseName {
    pub(crate) fn in_words(self) -> &'static str {
        match self {
            Self::Association => "associations",
            Self::Schema => "rules",
            Self::Prediction => "predictions",
            Self::WhatIf => "changes of the setup",
        }
    }
}

/// What a model is given for one dream.
#[derive(Debug, Clone, PartialEq)]
pub struct Material {
    /// The whole message.
    pub text: String,
    /// The form of the answer.
    pub schema: Value,
    /// The memories in it, in their order.
    pub memories: Vec<i64>,
    /// What they say, in the same order.
    pub texts: Vec<String>,
    /// What the owner has written, the oldest first. Only for predictions, which are made of when that was.
    pub said: Vec<Said>,
    /// Something in it is marked as from outside. Then all that is made of it has the mark, and also if this is not set but
    /// one of the memories has it.
    pub outside: bool,
}

pub trait Phase: Send + Sync {
    fn name(&self) -> PhaseName;

    /// Whether the same recipe is given the same once more in the same night, so that asking again brings nothing.
    fn is_once_a_night(&self) -> bool {
        false
    }

    /// Nothing when there is not enough to dream about, with the reason as a sentence.
    fn material(
        &self,
        recipe: &Recipe,
        night: Date,
    ) -> impl Future<Output = Result<Result<Material, String>, Error>> + Send;

    /// Checks the answer and gives what may be saved.
    fn read(&self, answer: &Value, material: &Material) -> Vec<Written>;
}

/// A [`Phase`] that can stand in a list with others.
trait AnyPhase: Send + Sync {
    fn name(&self) -> PhaseName;
    fn is_once_a_night(&self) -> bool;
    fn material<'a>(
        &'a self,
        recipe: &'a Recipe,
        night: Date,
    ) -> BoxFuture<'a, Result<Result<Material, String>, Error>>;
    fn read(&self, answer: &Value, material: &Material) -> Vec<Written>;
}

impl<P: Phase> AnyPhase for P {
    fn name(&self) -> PhaseName {
        Phase::name(self)
    }

    fn is_once_a_night(&self) -> bool {
        Phase::is_once_a_night(self)
    }

    fn material<'a>(
        &'a self,
        recipe: &'a Recipe,
        night: Date,
    ) -> BoxFuture<'a, Result<Result<Material, String>, Error>> {
        Box::pin(Phase::material(self, recipe, night))
    }

    fn read(&self, answer: &Value, material: &Material) -> Vec<Written> {
        Phase::read(self, answer, material)
    }
}

/// A phase with its prompt: the bundled one, or the file that the owner has put in its place.
#[derive(Clone)]
pub struct Registered {
    phase: Arc<dyn AnyPhase>,
    prompt: String,
}

impl Registered {
    pub fn new(phase: impl Phase + 'static, prompt: impl Into<String>) -> Self {
        Self { phase: Arc::new(phase), prompt: prompt.into() }
    }

    pub(crate) fn prompt(&self) -> (PhaseName, String) {
        (self.phase.name(), self.prompt.clone())
    }
}

/// Something that a dream has written.
#[derive(Debug, Clone, PartialEq)]
pub enum Written {
    Memory {
        text: String,
        /// The memories that it is made from.
        from: Vec<i64>,
        outside: bool,
    },
    Forecast(Form),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// The owner writes.
    Message,
    /// The owner writes something with one of the words.
    Topic,
}

/// What is expected, in a form that code can check. Saved as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Form {
    pub what: Event,
    pub words: Vec<String>,
    /// Such as `mon`.
    pub weekdays: Vec<String>,
    /// By the clock of the owner.
    pub from: Time,
    pub to: Time,
    /// The same as a sentence.
    pub text: String,
}

pub struct DreamParts {
    pub store: Store,
    pub backends: Pool,
    pub redactor: Redactor,
    pub phases: Vec<Registered>,
    /// For one night.
    pub requests: u32,
}

/// The last part of a night. It is done in steps of one request each, and can be dropped anywhere.
pub struct Dreams {
    parts: DreamParts,
}

/// What became of the next step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Went {
    /// A model has answered, whether anything came of that or not.
    Dreamt,
    /// Nobody was asked, or there was no answer. There can be more.
    Passed,
    /// There is no more in this night, with the reason if there could have been.
    Over(Option<String>),
    /// As `Over`, but another try in this night can help.
    Away(String),
}

impl Dreams {
    pub fn new(parts: DreamParts) -> Self {
        Self { parts }
    }

    /// Before a night that is done from its beginning once more. What it has asked counts all the same.
    pub(crate) async fn begin_again(&self, night: &str) -> Result<(), Error> {
        self.parts.store.dream_again(night).await
    }

    /// An error if no model is there, so that it is tried again after a pause.
    pub(crate) async fn next(&self, night: &str, now: OffsetDateTime) -> Result<Went, Error> {
        let DreamParts { store, phases, requests, .. } = &self.parts;
        let over = |why: &str| Ok(Went::Over(Some(why.to_owned())));
        if *requests == 0 {
            return over(NO_REQUESTS);
        }
        let date: Date = night.parse().map_err(|_| Error::Impossible)?;
        let so_far = store.dream_night(night).await?;
        if so_far.away >= DREAM_AWAY {
            return Ok(Went::Away(AWAY.to_owned()));
        }
        if so_far.failed >= DREAM_FAILED {
            return Ok(Went::Over(store.explain_night(night, FAILED).await?));
        }
        let left = requests.saturating_sub(so_far.requests);
        if left == 0 {
            let why = match so_far {
                _ if so_far.away > 0 => store.explain_night(night, AWAY).await?,
                _ if so_far.asked => store.explain_night(night, GIVEN_UP).await?,
                _ => so_far.why,
            };
            return Ok(Went::Over(why));
        }
        let Some(drawn) = so_far.drawn else {
            let names: Vec<PhaseName> = phases.iter().map(|registered| registered.phase.name()).collect();
            let mut recipes = store.recipes(&names, left).await?;
            let idle: Vec<_> = recipes.known.extract_if(.., |known| so_far.idle.contains(&known.recipe.id)).collect();
            if recipes.known.is_empty() && !so_far.idle.is_empty() {
                for recipe in idle.into_iter().map(|known| known.recipe) {
                    if self.is_once_a_night(recipe.phase) && store.dreams_by(recipe.id, night).await? > 0 {
                        return Ok(Went::Over(store.explain_night(night, ONCE).await?));
                    }
                }
                return Ok(Went::Over(so_far.why));
            }
            // What was asked before changes the draw, or a night that is done again would begin with the same ones.
            let seed = format!("{night} {} {}", so_far.requests, so_far.idle.len());
            let drawn = recipes.draw(date, &mut Random::seeded(&seed));
            let drawn: Vec<i64> = drawn.iter().map(|recipe| recipe.id).collect();
            if drawn.is_empty() {
                return over(NO_RECIPES);
            }
            store.draw_dreams(night, &drawn).await?;
            return Ok(Went::Passed);
        };
        let Some(id) = drawn.get(so_far.place) else { return Ok(Went::Over(so_far.why)) };
        // It can have been replaced since it was drawn.
        let in_use = store.recipe_in_use(*id).await?.and_then(|recipe| {
            let registered = phases.iter().find(|registered| registered.phase.name() == recipe.phase)?;
            Some((recipe, registered))
        });
        let Some((recipe, registered)) = in_use else {
            store.pass_dream(night).await?;
            return Ok(Went::Passed);
        };
        if registered.phase.is_once_a_night() && store.dreams_by(recipe.id, night).await? > 0 {
            store.leave_idle(night, recipe.id).await?;
            return Ok(Went::Passed);
        }
        let material = match registered.phase.material(&recipe, date).await? {
            Ok(material) => material,
            Err(why) => {
                tracing::info!(night, recipe = recipe.id, why, "there is nothing to dream about");
                let why = format!("No {}: {why}", recipe.phase.in_words());
                store.explain_night(night, &why).await?;
                store.leave_idle(night, recipe.id).await?;
                return Ok(Went::Passed);
            }
        };
        self.dream(night, &recipe, registered, &material, so_far.asked, now).await
    }

    fn is_once_a_night(&self, name: PhaseName) -> bool {
        self.parts.phases.iter().any(|Registered { phase, .. }| phase.name() == name && phase.is_once_a_night())
    }

    async fn dream(
        &self,
        night: &str,
        recipe: &Recipe,
        Registered { phase, prompt }: &Registered,
        material: &Material,
        was_asked: bool,
        now: OffsetDateTime,
    ) -> Result<Went, Error> {
        let DreamParts { store, backends, redactor, .. } = &self.parts;
        let asker = Asker { backends: Cow::Borrowed(backends), redactor, too_long: TOO_LONG };
        // The request before may have ended the server of the model, which would then cost this one in vain.
        if was_asked && let Err(error) = asker.is_there().await {
            return unless_too_often(store.miss_dream(night).await?, error);
        }
        if was_asked {
            store.explain_night(night, GIVEN_UP).await?;
        }
        store.begin_dream(night).await?;
        let of = DreamOf { night, recipe: recipe.id, material: &material.memories, outside: material.outside };
        let prompt = recipe.text(prompt);
        let asked = Question {
            system: &prompt,
            text: material.text.clone(),
            schema: &material.schema,
            max_tokens: backends.longest_answer(MAX_TOKENS),
            tried: false,
        };
        let Answer { object, backend, usage } = match asker.ask(asked).await? {
            Ok(answer) => answer,
            Err(failure) => {
                let is_away = !asker.is_about_the_text(&failure.error).await;
                let away = store.fail_dream(of, failure.backend.as_deref(), is_away, now).await?;
                tracing::warn!(night, recipe = recipe.id, error = failure.sentence, is_away, "a dream has failed");
                let gone = || unless_too_often(away, Error::Endpoint(failure.sentence));
                return if is_away { gone() } else { Ok(Went::Passed) };
            }
        };
        // There is often nothing to find, and then it is right to say so.
        let says_something = object.as_ref().is_none_or(|answer| !is_empty(answer));
        let written = object.map(|answer| phase.read(&answer, material)).unwrap_or_default();
        let (written, has_room) = self.new_ones(written, &prompt, recipe.settings.most, now).await?;
        if written.is_empty() && says_something && has_room {
            store.refuse_dream(of, &backend, usage, now).await?;
            tracing::info!(night, recipe = recipe.id, "nothing of a dream can be used");
            return Ok(Went::Dreamt);
        }
        let saved = store.save_dream(of, &backend, usage, &written, now).await?;
        tracing::info!(night, recipe = recipe.id, saved, "Kuang has dreamt");
        Ok(Went::Dreamt)
    }

    /// At most so many of these, without what can be no memory, what the prompt has as an example, and what nearly equals a
    /// memory, in whatever state that is, or an earlier one of these. Nor is anything expected twice, or soon after it was
    /// dropped. False if one was only left out because enough is expected already.
    async fn new_ones(
        &self,
        written: Vec<Written>,
        prompt: &str,
        most: u32,
        now: OffsetDateTime,
    ) -> Result<(Vec<Written>, bool), Error> {
        let mut has_all_room = true;
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let clean = |text: &str| self.parts.redactor.clean_hidden(text);
        let mut written: Vec<Written> = written.into_iter().filter_map(|of| fit(of, prompt, clean)).collect();
        let text = |written: &Written| match written {
            Written::Memory { text, .. } => Some(text.clone()),
            Written::Forecast(_) => None,
        };
        let texts: Vec<String> = written.iter().filter_map(text).collect();
        if !texts.is_empty() {
            let known = self.parts.store.known_texts().await?;
            let repeated = tokio::task::spawn_blocking(move || material::repeated(&texts, &known)).await;
            let repeated =
                repeated.map_err(|error| OcError::internal(format!("comparing a dream has failed: {error}")))?;
            let mut repeated = repeated.into_iter();
            written.retain(|written| matches!(written, Written::Forecast(_)) || repeated.next() == Some(false));
        }
        if written.iter().any(|written| matches!(written, Written::Forecast(_))) {
            let mut known = self.parts.store.known_forms(now).await?;
            let (mut open, mut weekly) = self.parts.store.undecided_forecasts().await?;
            written.retain(|written| {
                let Written::Forecast(form) = written else { return true };
                let has_room = open < FORECAST_OPEN && (!form.is_weekly() || weekly < FORECAST_WEEKLY);
                let is_known = known.iter().any(|known| known.is_near(form));
                has_all_room &= has_room || is_known;
                let is_new = has_room && !is_known;
                if is_new {
                    open += 1;
                    weekly += usize::from(form.is_weekly());
                    known.push(form.clone());
                }
                is_new
            });
        }
        written.truncate(most as usize);
        Ok((written, has_all_room))
    }
}

/// The error, after which it is tried again. Once that has happened too often in a row, the night has no more dreams.
fn unless_too_often(away: u32, error: Error) -> Result<Went, Error> {
    if away < DREAM_AWAY { Err(error) } else { Ok(Went::Away(AWAY.to_owned())) }
}

/// Whether an answer says that there is nothing. What it names beside an empty text does not count.
fn is_empty(answer: &Value) -> bool {
    match answer {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(all) => all.iter().all(is_empty),
        Value::Object(all) => all.get("text").map_or_else(|| all.values().all(is_empty), is_empty),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

/// What can be a memory, or be said in a prompt, at all.
fn fit(written: Written, prompt: &str, clean: impl Fn(&str) -> String) -> Option<Written> {
    match written {
        Written::Memory { text, from, outside } => {
            let text = valid::memory(&clean(&text)).ok()?;
            (!is_an_example(prompt, &text)).then_some(Written::Memory { text, from, outside })
        }
        Written::Forecast(form) => {
            // A word of it can be a secret.
            (clean(&form.text) == form.text).then_some(Written::Forecast(form))
        }
    }
}
