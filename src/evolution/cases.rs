//! Makes test cases of confirmed work: the request, the files as they were read, and what has to be in the result.
//!
//! A model says what that is, and code keeps only what holds for the result that there was and not for an empty one.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};
use time::OffsetDateTime;

use super::asking::{Asked, Asks, answered, ask_about};
use crate::checks::{Call, Evidence, calls, finished, fitted};
use crate::error::Error;
use crate::eval::tasks::bench::{Place, put_files};
use crate::eval::tasks::expect::{Expect, File, Part, Seen, Spec, Texts};
use crate::llm::{Pool, estimate};
use crate::memory::asking::{Asker, Question};
use crate::memory::librarian::{Did, Job, Planned};
use crate::store::cases::Made;
use crate::store::{Answer, Asking, Run, Step, StepKind, StepStatus, Store};
use crate::tools::defs::SEND_FILE;
use crate::tools::redact::Redactor;
use crate::tools::{in_workspace, read_whole};

const MOST_FILES: usize = 5;
/// Of all files together.
const MOST_BYTES: usize = 64 * 1024;
const MOST_EXPECTED: usize = 3;
/// Runs that a model is asked about on one day.
const MOST_ASKED: u32 = 20;
const MAX_TOKENS: u32 = 1024;
/// In tokens, what a request takes around its texts.
const FRAME: u32 = 64;
const TOO_LONG: &str = "The work does not fit the model. Check context_size of its backend.";

pub struct CaseParts {
    pub store: Store,
    /// The username in `app.owner`. The work of others becomes no case.
    pub owner: String,
    /// Where the tools work.
    pub workspace: PathBuf,
    pub backends: Pool,
    /// The whole system prompt.
    pub prompt: String,
    pub redactor: Redactor,
}

pub struct Cases {
    parts: CaseParts,
    planned: Planned<Asking>,
}

/// A run that can be done again, without what is to be expected of it.
pub(super) struct Work {
    spec: Spec,
    /// What was in the files at its end that it wrote.
    written: Vec<File>,
    run: Run,
    answer: String,
    calls: Vec<Call>,
}

/// The files of a run.
struct Files {
    read: Vec<File>,
    written: Vec<File>,
}

impl Cases {
    pub fn new(parts: CaseParts) -> Self {
        Self { parts, planned: Planned::default() }
    }

    /// Nothing if another result can be right the next time, or if not all is known that the run had. Where that is in doubt
    /// there is nothing either, because a case that is wrong at times would say of a good change that it is bad.
    async fn work(&self, run: i64) -> Result<Option<Work>, Error> {
        let CaseParts { store, owner, workspace, redactor, .. } = &self.parts;
        let Some((run, Answer { text: answer, .. })) = answered(store, owner, run).await? else { return Ok(None) };
        let Some(was) = store.repeatable(run.id, owner.trim()).await? else { return Ok(None) };
        // It would name a folder that the case does not have.
        if was.aim.trim().is_empty() || was.aim.contains(&*workspace.to_string_lossy()) {
            return Ok(None);
        }
        let steps = store.steps(run.id).await?;
        let Some(Files { read, written }) = files(&steps, workspace, redactor) else { return Ok(None) };
        let spec = Spec {
            name: format!("run {}", run.id),
            messages: vec![redactor.clean_hidden(&was.aim)],
            files: read,
            memories: Vec::new(),
            nights: 0,
            skills: Vec::new(),
            expect: Vec::new(),
            outside: was.outside,
        };
        if !store.is_case_wanted(run.id, &was, &spec.messages[0]).await? {
            return Ok(None);
        }
        Ok(Some(Work { spec, written, answer: redactor.clean(&answer), calls: calls(&steps), run }))
    }

    /// What the answer makes of the work, if it can be used. It may leave nothing to expect.
    fn made(&self, work: &Work, object: &Value) -> Result<Made, Error> {
        let given = match (object["depends_on_time"].as_bool(), object["expect"].as_array()) {
            (Some(true), _) => return Ok(Made::Nothing),
            (Some(false), Some(given)) => given,
            _ => return Ok(Made::Unanswered),
        };
        // Reading the JSON can have uncovered a secret that was written with escapes.
        let given = given.iter().map(|one| cleaned(one, &self.parts.redactor));
        let given = given.filter_map(|one| serde_json::from_value::<Expect>(one).ok());
        let given: Vec<Expect> =
            given.filter_map(|one| work.without_given(one)).filter(|one| is_sound(&work.spec, one)).collect();
        let expect = if given.is_empty() { given } else { work.telling(given)? };
        Ok(Made::Case(Spec { expect, ..work.spec.clone() }))
    }
}

impl Work {
    /// Without the texts that stood in the question or in a file already, which a wrong answer can repeat. Nothing if none is
    /// left, or if it is not about a result.
    fn without_given(&self, mut one: Expect) -> Option<Expect> {
        let texts = match &mut one {
            Expect::AnswerContains(Texts { any_of, .. }) | Expect::FileContains(Part { any_of, .. }) => any_of,
            _ => return None,
        };
        texts.retain(|text| {
            let text = Texts { any_of: vec![text.clone()], ignore_case: true, ..Texts::default() };
            let mut given = self.spec.messages.iter().chain(self.spec.files.iter().map(|file| &file.content));
            !given.any(|given| text.first_in(given).is_some())
        });
        (!texts.is_empty()).then_some(one)
    }

    /// Those that hold for the result that there was and do not for an empty one.
    fn telling(&self, given: Vec<Expect>) -> Result<Vec<Expect>, Error> {
        let place = Place::new(false)?;
        let seen = |name: &str, written: &[File], answers: Vec<String>| {
            let workspace = place.path().join(name);
            let files = [&self.spec.files[..], written].concat();
            put_files(&files, &workspace)
                .map_err(|error| Error::Config(format!("The files of a test case cannot be written: {error}.")))?;
            Ok::<_, Error>(Seen {
                answers,
                workspace,
                calls: Vec::new(),
                tasks: Vec::new(),
                workers: Vec::new(),
                saved: Vec::new(),
                flags: Vec::new(),
                timezone: "UTC".to_owned(),
                began: self.run.created_at,
                ended: self.run.ended_at.unwrap_or(self.run.created_at),
            })
        };
        let real = seen("real", &self.written, vec![self.answer.clone()])?;
        let empty = seen("empty", &[], vec![String::new()])?;
        let tells = |one: &Expect| one.failure(&real).is_none() && one.failure(&empty).is_some();
        Ok(given.into_iter().filter(tells).take(MOST_EXPECTED).collect())
    }

    fn evidence(&self, redactor: &Redactor) -> Evidence {
        let source = self.run.outside.then(|| format!("run {}", self.run.id));
        // What it wrote after it had seen something from outside may be from there.
        finished(&self.spec, &self.calls, &self.written, (&self.answer, source.as_deref()), redactor)
    }
}

/// What the calls have read and written. Nothing if one of them could give something else the next time.
fn files(steps: &[Step], workspace: &Path, redactor: &Redactor) -> Option<Files> {
    let mut read: Vec<File> = Vec::new();
    // As they are after each call, and whether the run has written them.
    let mut now: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for step in steps.iter().filter(|step| step.kind == StepKind::Tool) {
        if step.status != StepStatus::Done {
            return None;
        }
        let argument = |name: &str| step.input[name].as_str();
        let path = || below(workspace, argument("path")?);
        match step.name.as_str() {
            "read_file" => {
                let (path, content) = (path()?, redactor.clean(read_whole(step.output.as_deref()?)?));
                match now.get(&path) {
                    // Somebody else has changed it.
                    Some((known, _)) if *known != content => return None,
                    Some(_) => {}
                    None => {
                        read.push(File { path: path.clone(), content: content.clone(), outside: step.outside });
                        now.insert(path, (content, false));
                    }
                }
            }
            "write_file" => {
                now.insert(path()?, (redactor.clean(argument("content")?), true));
            }
            SEND_FILE => {
                now.get(&path()?)?;
            }
            "execute_shell" => {
                let is_known = |path: &str| below(workspace, path).is_some_and(|path| now.contains_key(&path));
                if !is_steady(argument("command")?, is_known) {
                    return None;
                }
            }
            // The web is another one the next time, and memories, skills, tasks and workers are not in the case.
            _ => return None,
        }
    }
    if read.len() > MOST_FILES || read.iter().map(|file| file.content.len()).sum::<usize>() > MOST_BYTES {
        return None;
    }
    let written = now.into_iter().filter(|(_, (_, is_written))| *is_written);
    let written = written.map(|(path, (content, _))| File { path, content, outside: false }).collect();
    Some(Files { read, written })
}

/// The path below the workspace, if it is there and says so without going up.
fn below(workspace: &Path, path: &str) -> Option<String> {
    let path = workspace.join(in_workspace(path));
    let path: PathBuf = path.strip_prefix(workspace).ok()?.components().collect();
    let is_plain = path.components().all(|part| matches!(part, Component::Normal(_)));
    path.to_str().filter(|path| is_plain && !path.is_empty()).map(str::to_owned)
}

/// Whether a command gives the same whenever it is run with the same files: a row of programs that only make another text
/// of texts, each without an option that is not known to do no more, and only with files whose content is known. Whatever
/// the shell itself would do something with is refused, besides quotation marks and `|`.
fn is_steady(command: &str, is_known: impl Fn(&str) -> bool) -> bool {
    let Some(programs) = programs(command) else { return false };
    programs.iter().enumerate().all(|(place, words)| {
        let Some((program, arguments)) = words.split_first() else { return false };
        // The letters of the options, and how many of the other words are no files.
        let (options, mut others) = match program.as_str() {
            "echo" => return true,
            "cat" => ("nbsETAv", 0),
            "tac" | "nl" | "sha256sum" | "md5sum" => ("", 0),
            "wc" => ("lwcmL", 0),
            "sort" => ("nrufbdhVk0123456789,", 0),
            "head" | "tail" => ("nc0123456789", 0),
            "cut" => ("dfc0123456789,;:-", 0),
            "grep" => ("ivncowxEFqhH", 1),
            _ => return false,
        };
        // The first one has nothing before it that it could read instead.
        let mut has_text = place > 0;
        let mut after_count = false;
        let is_steady = arguments.iter().all(|word| {
            let is_count = std::mem::take(&mut after_count) && word.bytes().all(|byte| byte.is_ascii_digit());
            if is_count {
                return true;
            }
            match word.strip_prefix('-') {
                Some(letters) => {
                    after_count = matches!(program.as_str(), "head" | "tail") && matches!(letters, "n" | "c");
                    !letters.is_empty() && letters.chars().all(|letter| options.contains(letter))
                }
                None if others > 0 => {
                    others -= 1;
                    true
                }
                None => {
                    has_text = true;
                    is_known(word)
                }
            }
        });
        is_steady && has_text
    })
}

/// The words of each program in a row of them. Nothing if there is more in it than words, quotations and `|`.
fn programs(command: &str) -> Option<Vec<Vec<String>>> {
    let mut programs = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut letters = command.trim().chars();
    while let Some(letter) = letters.next() {
        match letter {
            ' ' | '|' => {
                programs.last_mut()?.extend(word.take());
                if letter == '|' {
                    programs.push(Vec::new());
                }
            }
            '\'' | '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match letters.next()? {
                        end if end == letter => break,
                        '$' | '`' | '\\' | '!' if letter == '"' => return None,
                        inner if inner.is_control() => return None,
                        inner => word.push(inner),
                    }
                }
            }
            plain if plain.is_alphanumeric() || "_-./,:+@%".contains(plain) => {
                word.get_or_insert_default().push(plain);
            }
            _ => return None,
        }
    }
    programs.last_mut()?.extend(word);
    Some(programs)
}

/// Whether it could be in a task that comes with Kuang.
fn is_sound(spec: &Spec, expect: &Expect) -> bool {
    Spec { expect: vec![expect.clone()], ..spec.clone() }.mistake().is_none()
}

/// All texts in it without secrets.
fn cleaned(value: &Value, redactor: &Redactor) -> Value {
    match value {
        Value::String(text) => redactor.clean_hidden(text).into(),
        Value::Array(all) => all.iter().map(|one| cleaned(one, redactor)).collect(),
        Value::Object(all) => all.iter().map(|(key, one)| (key.clone(), cleaned(one, redactor))).collect(),
        other => other.clone(),
    }
}

fn schema() -> Value {
    let object = |properties: Value| {
        let required: Vec<&String> = properties.as_object().into_iter().flat_map(|all| all.keys()).collect();
        json!({"type": "object", "required": required, "additionalProperties": false, "properties": properties})
    };
    let (text, texts) = (json!({"type": "string"}), json!({"type": "array", "items": {"type": "string"}}));
    let is = json!({"type": "boolean"});
    let answer = object(json!({"any_of": texts, "ignore_case": is}));
    let file = object(json!({"path": text, "any_of": texts, "ignore_case": is}));
    let one = json!({"anyOf": [object(json!({"answer_contains": answer})), object(json!({"file_contains": file}))]});
    // The keys come in the order in which they are written, and the first question is whether there is anything to expect.
    object(json!({"depends_on_time": is, "expect": {"type": "array", "items": one}}))
}

impl Asks for Cases {
    type Evidence = Work;
    type Said = Made;

    fn store(&self) -> &Store {
        &self.parts.store
    }

    async fn asker(&self) -> Asker<'_> {
        Asker { backends: Cow::Borrowed(&self.parts.backends), redactor: &self.parts.redactor, too_long: TOO_LONG }
    }

    async fn evidence(&self, asking: Asking) -> Result<Option<Work>, Error> {
        self.work(asking.run).await
    }

    async fn ask(&self, _: Asking, work: &Work) -> Result<Asked<Made>, Error> {
        let CaseParts { backends, prompt, redactor, .. } = &self.parts;
        let schema = schema();
        let max_tokens = backends.longest_answer(MAX_TOKENS);
        let taken = estimate(prompt) + estimate(&schema.to_string()) + FRAME;
        let text = fitted(&work.evidence(redactor), backends, taken, max_tokens);
        // Whether the model is there was found out already if this has failed before.
        let question = Question { system: prompt, text, schema: &schema, max_tokens, tried: false };
        let (object, failure) = match self.asker().await.ask(question).await? {
            Ok(answer) => (answer.object, None),
            Err(failure) => (None, Some(failure.error)),
        };
        let said = object.map_or(Ok(Made::Unanswered), |object| self.made(work, &object)).unwrap_or_else(|error| {
            // The answer is lost, so it costs a try, or the model would be asked for as long as the disk is full.
            tracing::warn!(run = work.run.id, %error, "what a test case expects cannot be tried out");
            Made::Unanswered
        });
        Ok(Asked { is_answered: !matches!(said, Made::Unanswered), said, failure })
    }

    async fn save(&self, asking: Asking, said: &Made, now: OffsetDateTime) -> Result<(), Error> {
        self.parts.store.end_case(asking, said, now).await
    }
}

impl Job for Cases {
    fn name(&self) -> &'static str {
        "cases"
    }

    async fn wants_model(&self, now: OffsetDateTime) -> Result<bool, Error> {
        let next = self.parts.store.next_case(MOST_ASKED, now).await?;
        self.planned.keep(now, next);
        Ok(next.is_some())
    }

    async fn next(&self, now: OffsetDateTime) -> Result<Did, Error> {
        let next = match self.planned.take(now) {
            Some(next) => next,
            None => self.parts.store.next_case(MOST_ASKED, now).await?,
        };
        let Some(asking) = next else { return Ok(Did::Nothing) };
        ask_about(self, asking, now).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_steady_only_if_its_result_depends_on_known_files_alone() {
        let is_known = |path: &str| ["a.txt", "b/c.csv"].contains(&path);
        for command in [
            "cat a.txt",
            "wc -l a.txt b/c.csv",
            "sort -k2 -nr b/c.csv | head -n 3",
            "grep -i 'total of $5' a.txt | cut -d: -f2",
            "echo \"done with it\"",
            "tail -5 a.txt",
        ] {
            assert!(is_steady(command, is_known), "{command}");
        }
        for command in [
            "",
            "date",
            "ls",
            "cat other.txt",
            "cat",
            "cat a.txt > d.txt",
            "cat a.txt; date",
            "cat a.txt && date",
            "cat a.txt | sh",
            "echo $RANDOM",
            "echo \"$(date)\"",
            "echo `date`",
            "cat *",
            "sort -R a.txt",
            "sort -o a.txt a.txt",
            "sort --random-sort a.txt",
            "tail -f a.txt",
            "grep -r x",
            "head -n x a.txt",
            "cat a.txt\ndate",
            "cat 'a.txt",
            "cat a.txt |",
            "X=1 cat a.txt",
            "/tmp/cat a.txt",
        ] {
            assert!(!is_steady(command, is_known), "{command}");
        }
    }

    #[test]
    fn a_path_below_the_workspace_has_one_spelling() {
        let workspace = Path::new("/data/workspace");
        for path in ["a/b.txt", "./a/b.txt", "~/a//b.txt", "/data/workspace/a/b.txt"] {
            assert_eq!(below(workspace, path).as_deref(), Some("a/b.txt"), "{path}");
        }
        for path in ["", "~", "/etc/hosts", "../x", "a/../../x", "/data/workspace"] {
            assert_eq!(below(workspace, path), None, "{path}");
        }
    }
}
