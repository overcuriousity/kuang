//! What happens to an answer before its run ends: whether it claims what did not happen, whether it was given before,
//! whether that of a worker reaches the objective, and the one correction that can follow.

use std::borrow::Cow;
use std::time::Instant;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::checks::{Evidence, Facts, Judgement, Judges, correction, evidence, is_alike, is_repeated, under_way};
use crate::engine::advance::{Advance, CANCELLED, Engine, EngineParts};
use crate::engine::answer::hidden;
use crate::engine::scope::Scope;
use crate::error::Error;
use crate::memory::asking;
use crate::store::{
    Asker, CheckAnswer, Conversation, Message, NewCheck, Question, Role, Run, RunKind, RunStatus, StepEnd, StepKind,
    StepStatus, TaskFilter, Usage, Verdict, final_answer,
};
use crate::tools::path::Event;

/// Said of a worker.
const NO_VERDICT: &str = "No judge gave a usable answer.";
/// What the output of a step says of an answer that was given before, beside what its checks have found.
pub(crate) const REPEATED_FINDING: &str = "repeated";
/// The same where nothing was in doubt.
const ONLY_ASKED: &str = "A judge was only asked whether the answer does what was asked for.";
/// How many answers of the thread one is compared with.
const EARLIER_ANSWERS: usize = 5;

/// Without the corrections of runs before `run` that got no answer, and what followed them. The model would take one for
/// a part of the next message of the user.
pub(super) fn without_unanswered(messages: &[Message], run: i64) -> Vec<Message> {
    let kept = |of_run: &'_ [Message]| {
        let at = of_run.iter().rposition(|m| m.correction).filter(|_| of_run[0].run_id != run);
        at.filter(|at| of_run[*at..].iter().all(|m| m.role != Role::Assistant)).unwrap_or(of_run.len())
    };
    let runs = messages.chunk_by(|one, next| one.run_id == next.run_id);
    runs.flat_map(|of_run| &of_run[..kept(of_run)]).cloned().collect()
}

impl Engine {
    /// Of a run that has answered with `message`: checks that, unless it is done or not wanted, and ends the run.
    pub(super) async fn finish(
        &self,
        run: &Run,
        scope: &Scope,
        conversation: &Conversation,
        message: i64,
        cancel: &CancellationToken,
    ) -> Result<Advance, Error> {
        let wanted = match run.kind {
            RunKind::Chat | RunKind::Notice => self.parts.checks.answers,
            RunKind::Worker => self.parts.checks.workers,
            RunKind::Nightly => false,
        };
        if wanted {
            match self.check_answer(run, scope, conversation, message, cancel).await {
                Ok(true) => return self.standing(run.id).await,
                Ok(false) => {}
                Err(Error::RunEnded) => return Err(Error::RunEnded),
                // The answer is there, and a run must not fail because of its check.
                Err(error) => tracing::error!(run = run.id, ?error, "an answer could not be checked"),
            }
        }
        self.end(run, RunStatus::Done, None).await
    }

    /// False when there is nothing to check, or no more after a cancellation.
    async fn check_answer(
        &self,
        run: &Run,
        scope: &Scope,
        conversation: &Conversation,
        message: i64,
        cancel: &CancellationToken,
    ) -> Result<bool, Error> {
        let parts = &self.parts;
        let store = &parts.store;
        if store.checked(run.id, message).await? {
            return Ok(false);
        }
        let Some(facts) = self.facts(run, scope, conversation).await? else { return Ok(false) };
        let questions = Question::open(&facts);
        // Only in a request that is made anyway or costs little. The librarian asks a language model later.
        let is_asked =
            parts.evolution.enabled && parts.judges.has_active_decision() && run.kind == RunKind::Chat && scope.owner;
        let asks = is_asked && !facts.answer.trim().is_empty() && was_asked(run, conversation);
        let beside: &[Question] = if asks { &[Question::Answered] } else { &[] };
        let may_correct = parts.checks.correct && !store.corrected(run.id).await?;
        // Nothing but a correction would follow.
        let repeated = may_correct && repeats(run, &facts, conversation);
        if questions.is_empty() && beside.is_empty() && !repeated {
            return Ok(false);
        }

        let input = json!({"message": message});
        let step = store.begin_step(run.id, StepKind::Check, StepStatus::Started, "check", None, &input).await?;
        self.send(run, Event::Checking { message });
        let began = Instant::now();
        let evidence = evidence(run, &facts, conversation, scope.worker.as_ref(), &parts.redactor);
        let judging = self.role(&parts.judging, scope);
        let judged = tokio::select! {
            biased;
            () = cancel.cancelled() => None,
            judged = parts.judges.judge_beside(&evidence, &questions, beside, &judging) => Some(judged),
        };
        let mut end = StepEnd {
            status: StepStatus::Failed,
            output: CANCELLED.to_owned(),
            backend: None,
            usage: Usage::default(),
            outside: false,
            elapsed: began.elapsed(),
        };
        let Some(Judgement { checks, usage, backend, .. }) = judged else {
            store.end_step(step.id, end, Vec::new()).await?;
            return Ok(false);
        };
        end.status = StepStatus::Done;
        // It is no reason for a correction, and nobody is told of it.
        let (answered, checks): (Vec<_>, Vec<_>) =
            checks.into_iter().partition(|check| check.question == Question::Answered);
        end.output = findings(&checks, repeated);
        if end.output.is_empty() {
            end.output = ONLY_ASKED.to_owned();
        }
        (end.usage, end.backend) = (usage, backend);

        // Read now, because the start of the step can have set it.
        let outside = store.run(run.id).await?.outside;
        // As the run will stand after this step. Beyond a limit, the correction would only make it fail, and the time
        // of a check must not give a worker an extension.
        let elapsed = u64::try_from(end.elapsed.as_millis()).unwrap_or(u64::MAX);
        let after = Run {
            tokens: run.tokens.saturating_add(u64::from(usage.input)).saturating_add(u64::from(usage.output)),
            active_ms: run.active_ms.saturating_add(elapsed),
            ..run.clone()
        };
        let has_room = self.limit_reached(&after, scope).is_none() && !Self::needs_extension(&after, scope);
        let may_correct = may_correct && has_room;
        let wrong = correction(&checks, &facts, outside, repeated).filter(|_| may_correct);
        let told = wrong.map(|wrong| hidden(&wrong));
        let flagged: Vec<Question> =
            checks.iter().filter(|check| check.answer == CheckAnswer::Yes).map(|check| check.question).collect();
        let verdict = checks.iter().find_map(|check| {
            let verdict = check.verdict()?;
            // What a judge says beside an answer that cannot be used is no reason for anything.
            let reason = if verdict == Verdict::Unknown { Some(NO_VERDICT.to_owned()) } else { check.reason.clone() };
            Some((verdict, reason))
        });
        let corrects = told.is_some();
        let checks = checks.into_iter().chain(answered).collect();
        if store.end_check(step.id, end, checks, verdict, told).await? && (corrects || !flagged.is_empty()) {
            self.send(run, Event::Checked { message, questions: flagged });
        }
        Ok(true)
    }

    /// Asks one question about a run that has ended.
    pub(crate) async fn judge(&self, evidence: &Evidence, question: Question) -> Judgement {
        self.parts.judges.judge(evidence, &[question], &self.judging().backends).await
    }

    pub(crate) fn judges(&self) -> &Judges {
        &self.parts.judges
    }

    /// Finds out whether the judges of [`Self::judge`] are there.
    pub(crate) fn judging(&self) -> asking::Asker<'_> {
        let EngineParts { judging, base, redactor, .. } = &self.parts;
        let backends = if judging.is_empty() { base } else { judging };
        asking::Asker {
            backends: Cow::Borrowed(backends),
            redactor,
            too_long: "The evidence is too long for the judge.",
        }
    }

    async fn facts(&self, run: &Run, scope: &Scope, conversation: &Conversation) -> Result<Option<Facts>, Error> {
        let EngineParts { store, path, timezone, redactor, .. } = &self.parts;
        let tools = path.defs(scope).map(|def| def.name.clone()).collect();
        let steps = store.steps(run.id).await?;
        // A guest has none. Some can be left from a time as the owner, which are not for the judge of a guest. For a
        // worker they do not matter, because its own have all reported.
        let under_way = if scope.owner && scope.worker.is_none() {
            let workers = store.known_workers(Asker::Chat(run.thread_id)).await?;
            let tasks = store.tasks_in(run.thread_id, TaskFilter::All).await?;
            under_way(&workers, &tasks, timezone, redactor)
        } else {
            Vec::new()
        };
        Ok(Facts::new(run, tools, &steps, conversation, under_way))
    }
}

/// Whether the user has sent a message for this run. Nobody has asked for an answer to a report.
fn was_asked(run: &Run, conversation: &Conversation) -> bool {
    conversation.messages.iter().any(|m| m.run_id == run.id && m.role == Role::User && !m.hidden)
}

/// Whether the answer was given before although something else was asked. After a report nobody has asked, and the
/// reports of a daily task may well be answered alike.
fn repeats(run: &Run, facts: &Facts, conversation: &Conversation) -> bool {
    let messages = &conversation.messages;
    let asks = |message: &&Message| message.role == Role::User && !message.hidden;
    let Some(asked) = messages.iter().filter(|message| message.run_id == run.id).find(asks) else { return false };
    let before = messages.iter().rev().filter(|message| message.run_id != run.id).find(asks);
    if facts.calls.iter().any(|call| call.status == StepStatus::Done)
        || before.is_some_and(|before| is_alike(&asked.content, &before.content))
    {
        return false;
    }
    let runs = messages.chunk_by(|one, next| one.run_id == next.run_id).rev();
    let earlier =
        runs.filter(|of_run| of_run[0].run_id != run.id).filter_map(|of_run| final_answer(of_run.to_vec(), true));
    let earlier: Vec<String> = earlier.take(EARLIER_ANSWERS).map(|answer| answer.text).collect();
    is_repeated(&facts.answer, earlier.iter().map(String::as_str))
}

fn findings(checks: &[NewCheck], repeated: bool) -> String {
    let checks = checks.iter().map(|check| format!("{}: {}", check.question, check.answer));
    checks.chain(repeated.then(|| REPEATED_FINDING.to_owned())).collect::<Vec<_>>().join(", ")
}
