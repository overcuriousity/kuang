//! Whether two runs were for the same kind of work, as far as the words of their aims can tell. It is asked only where
//! there are no vectors.

use std::collections::BTreeSet;

use super::words::{is_start_of, words_at};

/// Shorter ones say little.
const FEWEST_LETTERS: usize = 4;
/// One word alone can be the whole of `Continue`, which is about anything.
const FEWEST_SHARED: usize = 2;

/// Words that a request in English or German has whatever it is about, in the form in which the index compares them.
/// Two short requests would otherwise be alike by their politeness.
const COMMON: &str = "\
    about after again also another because been before being could does done each every from give have here into just \
    know like made make many more most much must need once only other over please right same shall should show some \
    such take tell than thank thanks that their them then there these they this those through very want well were what \
    when where which while will with without would your \
    aber alle allem allen aller alles also anderen auch beim bitte brauche dabei damit danach dann danke daran darauf \
    daraus davon dazu dein deine deinen denn deren dich diese diesem diesen dieser dieses doch dort durch eben eine \
    einem einen einer eines einmal etwas gerne gibt habe haben hast hatte hier hinter ihre ihren immer jede jeden \
    jeder jedes jetzt kann kannst konnen konntest mach mache machen machst mehr mein meine meinem meinen meiner mich \
    mochte muss musst nach nein nicht nichts noch nochmal oder ohne schon sein seine seinen sich sind soll sollen \
    sollst sollte uber unser unsere unseren unter viel viele vielen vielleicht wann warum weil welche welchen welcher \
    wenn werde werden wieder will willst wird wirst wollen wurde wurden zeig zeige zwischen";

/// The words of an aim that say what it is about.
pub(super) struct Aim(BTreeSet<String>);

impl Aim {
    pub(super) fn of(text: &str) -> Self {
        let common: BTreeSet<&str> = COMMON.split_whitespace().collect();
        let chars: Vec<char> = text.chars().collect();
        let says_something = |word: &String| {
            // A number is most often what changes from run to run.
            word.chars().count() >= FEWEST_LETTERS
                && word.chars().all(|c| !c.is_numeric())
                && !common.contains(word.as_str())
        };
        Self(words_at(&chars).into_iter().map(|(_, word)| word).filter(says_something).collect())
    }

    /// Whether at least half of the words of the longer one are in the other one too, in whatever form.
    pub(super) fn is_like(&self, other: &Self) -> bool {
        let (longer, shorter) = if self.0.len() >= other.0.len() { (self, other) } else { (other, self) };
        let is_shared =
            |word: &&String| shorter.0.iter().any(|other| is_start_of(word, other) || is_start_of(other, word));
        // Two forms of one word can both be like the only one of the other aim.
        let shared = longer.0.iter().filter(is_shared).count().min(shorter.0.len());
        shared >= FEWEST_SHARED && shared * 2 >= longer.0.len()
    }
}
