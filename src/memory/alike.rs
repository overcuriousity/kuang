//! Which runs were for the same kind of work: those of one task, and else those whose aims are near to each other by
//! their vectors, or by their words where there are none.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use time::OffsetDateTime;

use super::search::similarity;
use super::words::{start_of, words_at};
use crate::store::drafts::{Comparable, Confirmed};

/// Of a group, the one that is drafted from and earlier ones that are like it.
const MOST_RUNS: usize = 3;
/// From here on two aims are alike by their vectors.
const SIMILAR: f32 = 0.75;

/// Shorter ones say little.
const FEWEST_LETTERS: usize = 3;
/// Of two words, one is often only what is done, and with something else.
const FEWEST_SHARED: usize = 2;
/// By how many letters two forms of a word differ at most. `report` also begins `repository`.
const LONGEST_ENDING: usize = 3;

/// Words that a request in English or German has whatever it is about, in the form in which the index compares them.
/// Two short requests would otherwise be alike by their politeness, or by asking for something at all. The parts of web
/// addresses are here for the same reason. The last ones are pairs of characters of requests to go on in Japanese and
/// Chinese.
const COMMON: &str = "\
    about after again ahead all also and another any anything are back because been before being but can carry come \
    could did didn does doesn doing don done down each else every everything find finding fix for from fine get \
    getting give go going good great had has have help her here him his how into isn its just keep kindly know let \
    like look looking made make makes making many may more most much must need new next nice not nothing now off okay \
    once one only other others our out over own perhaps please proceed right same search searching shall she should \
    show some something soon start starting step still stop stopping such sure take tell than thank thanks that the \
    their them then there these they thing things this those through too try trying two under until use very via want \
    was well were what when where which while who why will with without won work would write writing yes yet you your \
    create creating continue resume com de http https net org www \
    aber alle allem allen aller alles als also anderen auch auf aus bei beginne beim bereits bis bitte brauche \
    brauchst dabei damit danach dann danke dankeschon das dass dazu daran darauf daraus davon dein deine deinen dem \
    den denn der deren des dich die dies diese diesem diesen dieser dieses dir doch dort durch eben ein eine einem \
    einen einer eines einfach einmal erstell erstelle erstellen erstellst etwas fahr fahre finde finden findest fort \
    fortfahren fortsetzen fur ganz geh gehe gern gerne gib gibt gut habe haben hast hat hatte hatten hier hilf hin \
    hinter ich ihm ihn ihnen ihr ihre ihren immer ist jede jeden jeder jedes jetzt kann kannst kein keine keinen \
    klar konnen konntest lass los mach mache machen machst mal man mehr mein meine meinem meinen meiner mich mir mit \
    mochte muss musst nach nachste nachsten nachster nein neu neue neuen neuer neues nicht nichts noch nochmal \
    nochmals nun nur ob oder ohne okay probier probiere sag sage sagen schau schaue schon schreib schreibe schreiben \
    schritt sehr sein seine seinen sich sie sind soll sollen sollst sollte starte starten stopp stoppe stoppen such \
    suche suchen suchst super tun uber um und uns unser unsere unserem unseren unserer unter versuch versuche viel \
    viele vielen vielleicht vom von vor wann war warum was weil weiter weitere weiteren weitermachen welche welchen \
    welcher wenn wer werde werden wie wieder will willst wir wird wirst wollen worum wurde wurden zeig zeige zeigen \
    zum zur zwei zwischen \
    続け 続き 進め 願い お願 う一 一度 度お 継続 继续 繼續 请继 請繼 好的 谢谢 謝謝";

#[derive(Debug, Clone, PartialEq)]
struct Word {
    text: String,
    /// Its first four bytes. Only words that are equal in these can be alike, and most pairs are not.
    key: [u8; 4],
    letters: usize,
    /// In bytes, how much of it another form begins with, if it has any.
    start: Option<usize>,
}

impl Word {
    fn new(text: String) -> Self {
        let mut key = [0; 4];
        for (to, from) in key.iter_mut().zip(text.bytes()) {
            *to = from;
        }
        Self { key, letters: text.chars().count(), start: start_of(&text).map(|start| start.len()), text }
    }

    fn is_like(&self, other: &Self) -> bool {
        let begins = |one: &Self, other: &Self| {
            one.start.is_some_and(|start| other.text.as_bytes().starts_with(&one.text.as_bytes()[..start]))
        };
        self.key == other.key
            && self.letters.abs_diff(other.letters) <= LONGEST_ENDING
            && (self.text == other.text || begins(self, other) || begins(other, self))
    }
}

/// What a run was for, or another short text, made ready to be compared.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Aim {
    /// All words as the index compares them.
    whole: String,
    /// The words that say what it is about, once each.
    telling: Vec<Word>,
}

impl Aim {
    pub(crate) fn of(text: &str) -> Self {
        static COMMONS: LazyLock<HashSet<&str>> = LazyLock::new(|| COMMON.split_whitespace().collect());
        let chars: Vec<char> = text.chars().collect();
        let words = words_at(&chars);
        let is_unspaced = |at: usize| super::valid::is_without_spaces(chars[at]);
        let is_hiragana = |word: &str| word.chars().all(|c| matches!(c, '\u{3041}'..='\u{309f}'));
        // Nothing says where a word ends in a script without spaces, so two characters stand for one. Hiragana alone is
        // mostly grammar.
        let pairs = words.windows(2).filter_map(|pair| {
            let [(before, one), (after, other)] = pair else { return None };
            let is_pair = before.end == after.start && is_unspaced(before.start) && is_unspaced(after.start);
            (is_pair && !(is_hiragana(one) && is_hiragana(other))).then(|| format!("{one}{other}"))
        });
        let long = words.iter().filter(|(place, word)| {
            // A number is most often what changes from run to run.
            !is_unspaced(place.start) && word.chars().count() >= FEWEST_LETTERS && !word.chars().any(char::is_numeric)
        });
        let mut telling: Vec<String> = long.map(|(_, word)| word.clone()).chain(pairs).collect();
        telling.retain(|word| !COMMONS.contains(word.as_str()));
        telling.sort_unstable();
        telling.dedup();
        let whole = words.iter().map(|(_, word)| word.as_str()).collect::<Vec<_>>().join(" ");
        Self { whole, telling: telling.into_iter().map(Word::new).collect() }
    }

    /// Whether at least half of the words of the longer one are in the other one too, in whatever form.
    fn shares_words_with(&self, other: &Self) -> bool {
        self.shared_with(other).is_some()
    }

    /// It is about nothing that could be compared.
    pub(crate) fn is_empty(&self) -> bool {
        self.telling.is_empty()
    }

    /// The words that say what it is about, once each.
    pub(crate) fn telling(&self) -> impl Iterator<Item = &str> {
        self.telling.iter().map(|word| word.text.as_str())
    }

    /// Whether any of its words is in the other one too, in whatever form.
    pub(crate) fn has_word_of(&self, other: &Self) -> bool {
        self.telling.iter().any(|word| other.telling.iter().any(|of| word.is_like(of)))
    }

    /// Which part of the words of the longer one is in the other one too. Nothing if that is less than half.
    pub(crate) fn shared_with(&self, other: &Self) -> Option<f32> {
        let (longer, shorter) = if self.telling.len() >= other.telling.len() { (self, other) } else { (other, self) };
        let (most, fewest) = (longer.telling.len(), shorter.telling.len());
        if fewest * 2 < most || most == 0 {
            return None;
        }
        let is_shared = |word: &&Word| shorter.telling.iter().any(|other| word.is_like(other));
        // Two forms of one word can both be like the only one of the other aim.
        let shared = longer.telling.iter().filter(is_shared).count().min(fewest);
        #[allow(clippy::cast_precision_loss)]
        (shared >= FEWEST_SHARED.min(most) && shared * 2 >= most).then_some(shared as f32 / most as f32)
    }
}

/// Leaves out the words that more than a part of `most` of these have: in any language, "the user" is in nearly all of what
/// is known about the user, and says nothing about what two of them have in common.
pub(crate) struct Frequent(HashMap<[u8; 4], Vec<Word>>);

impl Frequent {
    pub(crate) fn among(aims: &[Aim], most: f64) -> Self {
        let mut counts: HashMap<&str, (&Word, usize)> = HashMap::new();
        for word in aims.iter().flat_map(|aim| &aim.telling) {
            counts.entry(&word.text).or_insert((word, 0)).1 += 1;
        }
        let mut by_key: HashMap<[u8; 4], Vec<(&Word, usize)>> = HashMap::new();
        for (word, count) in counts.into_values() {
            by_key.entry(word.key).or_default().push((word, count));
        }
        #[expect(clippy::cast_precision_loss, reason = "there are only thousands")]
        let is_frequent = |count: usize| count as f64 > aims.len() as f64 * most;
        let mut frequent: HashMap<[u8; 4], Vec<Word>> = HashMap::new();
        for (key, words) in by_key {
            let of_all_forms =
                |word: &Word| words.iter().filter(|(of, _)| word.is_like(of)).map(|(_, count)| count).sum();
            let found = words.iter().filter(|(word, _)| is_frequent(of_all_forms(word)));
            frequent.entry(key).or_default().extend(found.map(|(word, _)| Word::new(word.text.clone())));
        }
        Self(frequent)
    }

    pub(crate) fn take_from(&self, aim: &mut Aim) {
        aim.telling
            .retain(|word| self.0.get(&word.key).is_none_or(|words| words.iter().all(|of| of.text != word.text)));
    }
}

/// A run that was compared with all others that were there.
struct Known {
    task: Option<i64>,
    aim: Aim,
    has_vector: bool,
    is_used: bool,
    ended_at: OffsetDateTime,
    used_until: Option<OffsetDateTime>,
    /// One that is used and that this one is like.
    used_one: Option<i64>,
}

impl Known {
    fn new(run: &Comparable) -> Self {
        let Comparable { task, has_vector, is_used, ended_at, used_until, .. } = *run;
        let aim = Aim::of(&run.confirmed.aim);
        Self { task, aim, has_vector, is_used, ended_at, used_until, used_one: None }
    }

    fn is_as_before(&self, run: &Comparable) -> bool {
        (self.has_vector, self.is_used, self.used_until) == (run.has_vector, run.is_used, run.used_until)
    }

    fn is_like(&self, vector: Option<&[f32]>, other: &Self, other_vector: Option<&[f32]>) -> bool {
        if self.task.is_some() && self.task == other.task {
            return true;
        }
        // One that is about anything is like nothing, whatever its vector says.
        if self.aim.telling.is_empty() || other.aim.telling.is_empty() {
            return false;
        }
        if self.aim.whole == other.aim.whole {
            return true;
        }
        match vector.zip(other_vector).filter(|(one, other)| one.len() == other.len()) {
            Some((one, other)) => similarity(one, other) >= SIMILAR,
            None => self.aim.shares_words_with(&other.aim),
        }
    }
}

/// Those of `others` that are like this one, in their order, but no more than `most`.
pub(super) fn like(
    one: &Comparable,
    others: Vec<Comparable>,
    vectors: &HashMap<i64, Vec<f32>>,
    most: usize,
) -> Vec<Comparable> {
    let vector = |run: &Comparable| vectors.get(&run.confirmed.run).map(Vec::as_slice);
    let known = Known::new(one);
    let is_like = |other: &Comparable| known.is_like(vector(one), &Known::new(other), vector(other));
    others.into_iter().filter(is_like).take(most).collect()
}

/// What was found when runs were compared. There can be thousands of them, and each time that something wakes the
/// librarian it is asked again. So no more is compared than says which group comes next, and nothing twice of what stays.
#[derive(Default)]
pub(super) struct Compared {
    runs: HashMap<i64, Known>,
    /// The newest run that is like none that is used, and the newest of the earlier ones that are like it.
    group: Option<Vec<i64>>,
}

impl Compared {
    /// Whether nothing has changed since [`Compared::compare`].
    pub(super) fn is_up_to_date(&self, runs: &[Comparable]) -> bool {
        self.runs.len() == runs.len()
            && runs.iter().all(|run| self.runs.get(&run.confirmed.run).is_some_and(|known| known.is_as_before(run)))
    }

    /// `runs` are all that there are, the newest first. This can take seconds when thousands of them are new.
    pub(super) fn compare(&mut self, runs: &[Comparable], vectors: &HashMap<i64, Vec<f32>>) {
        let ids: Vec<i64> = runs.iter().map(|run| run.confirmed.run).collect();
        let mut known: Vec<Known> = Vec::with_capacity(runs.len());
        let mut same = HashSet::new();
        for run in runs {
            // The vectors can have changed since `runs` were read.
            let run = &Comparable { has_vector: vectors.contains_key(&run.confirmed.run), ..run.clone() };
            let before = self.runs.remove(&run.confirmed.run).filter(|known| known.is_as_before(run));
            if before.is_some() {
                same.insert(run.confirmed.run);
            }
            known.push(before.unwrap_or_else(|| Known::new(run)));
        }
        for known in &mut known {
            known.used_one = known.used_one.filter(|used| same.contains(used));
        }
        let vectors: Vec<Option<&[f32]>> = ids.iter().map(|id| vectors.get(id).map(Vec::as_slice)).collect();
        let are_alike =
            |known: &[Known], one: usize, other: usize| known[one].is_like(vectors[one], &known[other], vectors[other]);
        let (used, free): (Vec<usize>, Vec<usize>) = (0..runs.len()).partition(|at| runs[*at].is_used);
        let is_like_a_used_one = |known: &mut Vec<Known>, one: usize| {
            if known[one].used_one.is_none() {
                let found = used.iter().find(|other| {
                    known[**other].used_until.is_none_or(|until| known[one].ended_at <= until)
                        && are_alike(known, one, **other)
                });
                known[one].used_one = found.map(|other| ids[*other]);
            }
            known[one].used_one.is_some()
        };

        self.group = None;
        if let Some(place) = free.iter().position(|one| !is_like_a_used_one(&mut known, *one)) {
            let newest = free[place];
            let mut group = vec![ids[newest]];
            for &other in &free[place + 1..] {
                if group.len() == MOST_RUNS {
                    break;
                }
                if are_alike(&known, newest, other) && !is_like_a_used_one(&mut known, other) {
                    group.push(ids[other]);
                }
            }
            self.group = Some(group);
        }
        self.runs = ids.into_iter().zip(known).collect();
    }

    /// The newest run that is like none that is used, and the newest of the earlier ones that are like it.
    pub(super) fn group(&self, runs: &[Comparable]) -> Option<Vec<Confirmed>> {
        let group = self.group.as_ref()?;
        let is_wanted = |run: &&Comparable| group.contains(&run.confirmed.run);
        Some(runs.iter().filter(is_wanted).map(|run| run.confirmed.clone()).collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::cmp::Reverse;
    use std::time::{Duration, Instant};

    use super::*;

    /// Always the same numbers.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % sides
        }
    }

    #[test]
    fn the_vectors_that_were_read_say_who_has_one() {
        let run = |run: i64, aim: &str, has_vector| Comparable {
            confirmed: Confirmed { run, aim: aim.to_owned() },
            task: None,
            ended_at: OffsetDateTime::UNIX_EPOCH,
            has_vector,
            is_used: false,
            used_until: None,
        };
        let runs = |has_vector| {
            let aims = [(3, "Water the tomatoes"), (2, "Prune the roses"), (1, "Feed the giraffes")];
            aims.map(|(id, aim)| run(id, aim, has_vector))
        };
        let vectors: HashMap<i64, Vec<f32>> = (1..=3).map(|run| (run, vec![1.0, 0.0])).collect();
        // They were made between the query for the runs and that for the vectors, or dropped.
        for (vectors, has_vector) in [(vectors, true), (HashMap::new(), false)] {
            let mut compared = Compared::default();
            compared.compare(&runs(!has_vector), &vectors);
            assert!(compared.is_up_to_date(&runs(has_vector)));
            assert!(!compared.is_up_to_date(&runs(!has_vector)));
            assert_eq!(compared.group(&runs(has_vector)).unwrap().len(), if has_vector { 3 } else { 1 });
        }
    }

    /// What [`Compared`] finds, without leaving anything out.
    fn compared_with_all(runs: &[Comparable], vectors: &HashMap<i64, Vec<f32>>) -> Option<Vec<Confirmed>> {
        let alike = |one: &Comparable, other: &Comparable| {
            let vector = |run: &Comparable| vectors.get(&run.confirmed.run).map(Vec::as_slice);
            Known::new(one).is_like(vector(one), &Known::new(other), vector(other))
        };
        let is_free = |one: &&Comparable| !one.is_used && !runs.iter().any(|other| other.is_used && alike(one, other));
        let mut free = runs.iter().filter(is_free);
        let newest = free.next()?;
        let earlier = free.filter(|other| alike(newest, other)).take(MOST_RUNS - 1);
        Some(std::iter::once(newest).chain(earlier).map(|run| run.confirmed.clone()).collect())
    }

    #[test]
    fn comparing_only_what_is_new_finds_what_comparing_all_finds() {
        const AIMS: [&str; 7] = [
            "Water the tomatoes",
            "Water the tomatoes and roses",
            "Prune the roses and water them",
            "Prune the roses",
            "Continue",
            "Feed the giraffes",
            "Feed the giraffes and prune the roses",
        ];
        let mut dice = Dice(7);
        let (mut alone, mut together) = (0, 0);
        for _ in 0..200 {
            let mut compared = Compared::default();
            let mut runs: Vec<Comparable> = Vec::new();
            let mut vectors: HashMap<i64, Vec<f32>> = HashMap::new();
            for _ in 0..40 {
                for _ in 0..=dice.roll(2) {
                    let run = i64::try_from(dice.roll(16)).unwrap();
                    let at = runs.iter().position(|known| known.confirmed.run == run);
                    match (at, dice.roll(3)) {
                        (Some(at), 0) => {
                            runs.remove(at);
                            vectors.remove(&run);
                        }
                        (Some(at), 1) => runs[at].is_used = !runs[at].is_used,
                        (Some(at), _) => {
                            runs[at].has_vector = !runs[at].has_vector;
                            let vector = [vec![1.0, 0.0], vec![0.0, 1.0], vec![0.6, 0.8]];
                            vectors.remove(&run);
                            if runs[at].has_vector {
                                vectors.insert(run, vector[usize::try_from(run % 3).unwrap()].clone());
                            }
                        }
                        (None, _) => {
                            // The same run is always for the same.
                            let aim = AIMS[usize::try_from(run % 7).unwrap()].to_owned();
                            let task = (run % 5 == 0).then_some(1);
                            let confirmed = Confirmed { run, aim };
                            runs.push(Comparable {
                                confirmed,
                                task,
                                ended_at: OffsetDateTime::UNIX_EPOCH,
                                has_vector: false,
                                is_used: false,
                                used_until: None,
                            });
                        }
                    }
                }
                runs.sort_by_key(|run| Reverse(run.confirmed.run));
                if !compared.is_up_to_date(&runs) {
                    compared.compare(&runs, &vectors);
                }
                assert!(compared.is_up_to_date(&runs));
                let group = compared.group(&runs);
                assert_eq!(group, compared_with_all(&runs, &vectors));
                match group.map_or(0, |group| group.len()) {
                    0 => {}
                    1 => alone += 1,
                    _ => together += 1,
                }
            }
        }
        assert!(alone > 1000 && together > 1000, "{alone} and {together}");
    }

    #[test]
    fn the_runs_of_90_days_are_compared_in_seconds() {
        // No two are alike, so none of them ends the search for one that is like it.
        let letters = |mut number: usize| {
            let mut word = String::new();
            for _ in 0..5 {
                word.push(char::from(b'a' + u8::try_from(number % 26).unwrap()));
                number /= 26;
            }
            word
        };
        let run = |at: usize| Comparable {
            confirmed: Confirmed {
                run: i64::try_from(18_000 - at).unwrap(),
                aim: (0..6).map(|word| letters(at * 6 + word)).collect::<Vec<_>>().join(" "),
            },
            task: None,
            ended_at: OffsetDateTime::UNIX_EPOCH,
            has_vector: false,
            is_used: at % 100 == 99,
            used_until: None,
        };
        let runs: Vec<Comparable> = (0..18_000).map(run).collect();
        let started = Instant::now();
        let mut compared = Compared::default();
        compared.compare(&runs, &HashMap::new());
        assert_eq!(compared.group(&runs).unwrap().len(), 1);
        assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    }
}
