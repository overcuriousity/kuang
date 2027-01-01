# AGENTS.md

Kuang is a cybernetically evolving inference harness with one owner, used through a web chat, a terminal client, Matrix and Signal.

## Rules

This app follows the overcuriousity dev manifest **v2026.12.2**:
https://github.com/overcuriousity/overcuriousity-dev-manifest/tree/v2026.12.2/manifest

- Language: rust. Kind: web and cli.
- Profile: workbench.
- Read the manifest files in number order before changing UI, security or ops.
- Before declaring work done, run `manifest/99-review-checklist.md` and `oc-check .`.

## Layout

- `src/` one crate: the server and the command line in one binary.
- `templates/`, `assets/` pages, CSS and JavaScript.
- `prompts/` what the models are told; built into the binary, and replaced by files of the same names in `<data_dir>/prompts`.
- `evals/` the examples and tasks of `kuang eval`; built into the binary.
- `tests/` integration tests; run them as a normal user, not as root.

## Background work

A worker is a run in a hidden thread of its own; the tables `workflows`, `workers`, `worker_needs` and `tasks` say how runs belong together. `thread_settings` has what a thread sets for itself.

- Only the keeper (`src/background/keeper.rs`) calls `Store::settle` and `Store::fire_due`: it releases, skips and stops workers, gives chats their reports, and fires tasks. Only the runner (`src/engine/runner.rs`) calls `Engine::advance`.
- Each change of theirs is one transaction and finds out from the tables what is due, so that a kill at any moment neither loses nor repeats it. `tests/kill.rs` checks that.
- Clones of a `Store` share the nudge that wakes the keeper. Clone the one there is; what a second `Store::new` changes is only seen up to a minute later.
- What becomes due by itself needs its time in `Rounds::next_time`. Functions that depend on the time take `now`.
- A task changes without a question, whoever has led to it. If outside content is in view, `planted` is asked before a call adds, changes or resumes a task that a worker does (`Toolbox::judged` in `src/tools/tasks.rs`), about what will be done, when and with which profile. Yes changes nothing. No or no answer does it, and the answer is saved in the same transaction, but only if the task gets the text that was judged (`JudgedTask`), because it can have changed while the judge was asked. `tasks.cleared` is what is left of it, see "Marks". A call for a reminder is not judged, but the librarian asks about it later if it is marked. A call that the owner has approved is not judged either, see "Marks". With `task = "ask"` the owner is told what each call does, and who else has led to it if anybody has (`Toolbox::told_to_owner`), and is asked again if the task has changed by the yes. A call that waits although the settings do not ask is from before an update. It goes on at the start and is judged as any other, because nobody has said yes to it (`ToolPath::needs_no_yes`). A new way to have a worker act again and again belongs into `Effect` (`src/tools/effect.rs`).
- `prompts/` holds the prompts; the sentences around reports and results are in `src/engine/prompt.rs`. A change of the arguments of `task`, `worker_delegation` or `skill` also concerns `prompts/translate_*.txt`, whose examples the tests carry out.

## Memory and skills

A memory is one fact about the owner. A skill is a procedure under a name, with versions. Both belong to the owner: a guest's run neither reads nor writes them, and a worker gets no memories.

### What a judge decides

Nothing that Kuang learns or plans waits for the owner. `Decider` (`src/checks/decide.rs`) asks a `Matter` about it: the active decision model for at most 10 seconds and half of the time there is, then the language model with what is still open. In chats and workers that is the pool of `roles.checks`, in the librarian that of `roles.memory` with 5 minutes. A chat run has 15 seconds for all of its questions together, because somebody waits (`Toolbox::is_planted`). A worker has them for each question. A decision model that hangs is not asked again for 5 minutes. No transaction is open meanwhile. Without an answer the caller has a fixed outcome:

| `Matter` | Asked about | An answer | No answer |
|---|---|---|---|
| `about_user`, `lasting` | each fact of a harvest | a no to either leaves it out | kept |
| `relation` | two memories that are near each other | one goes, one sentence takes the place of both, or both stay | both stay |
| `repeatable`, `new_skill` | a confirmed run | both yes: a skill is drafted | no draft |
| `planted`, before something is saved | a memory, a version, a draft or a worker's task with outside content in view | yes: nothing is saved or changed | saved with its mark |
| `planted`, later | a marked memory, version in use or active task that is not cleared | yes: the memory or version is rejected, the task paused | stays in use, asked again after a day |

The answer is in `decisions`, saved in the transaction of what it decided (`decisions::save`). A call that is made again after a kill may ask again, but saves nothing twice. An answer about a text that is saved already has the number of that memory or version. A call that the owner has approved is not judged.

### Marks

`outside` on a memory, a version or a task says that outside content was in view, and is never taken away. It passes to a run (`runs.outside`), and so to what that run saves, unless the text is cleared:

- A **memory** or a **version** is cleared by a `planted` answer "no" about it. It is also cleared by the owner who wrote, edited or approved it, or who undid its rejection by a judge, because that takes reading it. Undoing the approval ends that. The views `cleared_memories` and `uncleared_versions` say so. A memory that a merge has made is also cleared if all of its sources are (`Store::uncleared_among`).
- A call with `append_memory = "ask"` or `skill = "ask"` that the owner says yes to is logged as a change by the owner, which clears what it saves. If that text is in use already, the yes clears what is there.
- A **task** is cleared (`tasks.cleared`) by a `planted` answer "no", and by the owner who gives it another text of what is done, which is the prompt, or the content where there is no prompt: through the API, or with their own request in a chat that has nothing from outside in view (`By::Owner` in `src/tools/tasks.rs`). A task that is added with the owner's yes is cleared too, and a change with their yes counts as the owner's (`By::Approved`). The owner also clears one that a judge has paused by resuming it on a page, through the API or with `/tasks resume`. A model that resumes it in a chat clears nothing, also with the owner's yes, and is told why it was paused. A new name from the owner neither clears a task nor ends that. Another text from anybody else ends it if no judge has cleared it anew.
- A "no" clears nothing if there was no room to show the judge every text from outside (`decisions.left_out`, `Judged::clears`).

An uncleared text marks the run whose prompt has it or lists it, that is given it by `recall`, `task` or `skill`, and, of a task, its worker and what the chat is told of it. The result of a task has a mark of its own (`result_outside`), which nothing clears. The prompt reads the same either way. A call that is quoted from a marked text does not run, cleared or not (`Store::marked_texts`, `Store::versions_from_outside`). A migration that makes `decisions`, `changes`, `changed`, `memories` or `skill_versions` anew has to make the two views anew.

### States and the log

- The text of a memory or a version never changes. An edit or a merge adds a row and changes the states of the old ones, so a number always stands for the same text.
- Only `record` (`src/store/changes.rs`) changes a state. In one transaction it sets the state, keeps the words of what is in use and writes one row of `changes` with the states before and after. Undoing needs nothing else, so whatever skips it cannot be undone and is found by no search. `Standing` is saved there as JSON, and a change of its form needs a migration.
- Of a task only what a judge or a loop does by itself is in the log (`Kind::Task`, `TaskStanding` in `src/store/tasks.rs`), so another change can have come since that the log does not have. `is_in_place` therefore looks only at what the change has changed, and undoing puts back only that. If that is something else by now, `Undone::TaskChanged` says so. A task that comes back is due after now, so whoever undoes for a person uses `Store::undo_in` with the time zone.
- A memory that Kuang has retired is `deleted` by `Source::Regulator`. There is no state of its own for it (`Store::retired_among`); pages and the log use another word.
- A prompt has only `active` memories and the version in use of `active` skills, and that version is always an approved one: `record` refuses a change after which it would not be. The same text is never active twice.
- A new memory is active at once and never `waiting`; the same text in a new memory takes the place of one that waits from before an update. It is `stated` if `valid::quoted_in` has found its quotation in a message that the owner typed, but after outside content only if a judge has cleared it or the owner has approved the call: a page can come with a true quotation that has nothing to do with the entry.
- The same holds for a version of a skill: it is in use at once, whoever wrote it. One that waits is from before an update. It becomes approved by the librarian or when the same text is saved again. The new version then takes over its mark `outside`, unless the owner has written it.
- Whether outside content is in view is read when the call is carried out.
- `stated` means that the owner said or wrote it. Such a memory is merged like any other, and undoing the merge brings it back. Automatic jobs do not bring back what was rejected, deleted or replaced (`Source::is_automatic`).
- Nothing waits again. Undoing the approval of what waited gives `rejected`, and undoing its rejection puts a memory in use and leaves a version that can be chosen (`brought_back` in `src/store/memories.rs` and `src/store/skills.rs`).
- `LeftWaiting` (`src/memory/librarian.rs`) decides about what waits from before an update, before the other jobs and without a model: each memory is put in use, and of the versions of a skill the newest, if the one in use is not newer. The rest is rejected, as is what has the same text as something in use, and what the owner had taken out of use by undoing a change, after which it waited again. Each is a change of its own by `Source::Update`.
- `tests/kill_memory.rs` kills the server around all of this and checks each database that is left. What must never be half there is in its lists `HALF_DONE`, `HALF_JUDGED` and `HALF_ACTED`; a new table that belongs to one of these transactions needs an entry.

### Memories

- `src/engine/known.rs` decides once per run which memories and skills its prompt has, in at most a tenth and a twentieth of the context, and `Store::look_up` saves that. So a restart neither searches again nor changes the prompt. What leaves use is gone with the next request all the same.
- `planted` (`src/tools/planted.rs`) is shown all outside text that the run has before it, also what only the system prompt has: the marked tasks, memories and skills that are not cleared, the latter two of every run whose messages are in view. Each text gets a share of 12000 characters, at most 4000, with the part that has most in common with what is to be saved. A judge with less room gets less (`Room`). If there is no room for 100 characters of a text, it is left out. Whatever else brings such text into the prompt belongs into `View`. If none of it is left, because it was compacted or cleared, nobody is asked, which is the same as no answer. Once a judge has given no answer, for whatever reason, it is not asked again in that run, nor once the 15 seconds of a chat are over.
- `flat` in `src/tools/path.rs` shows hidden characters as codes, for a judge and for the owner who is asked about a call; `readable` leaves them out, for a model. What is shown or saved without them is redacted with `Redactor::clean_hidden`, or a secret with one in it would be whole again.
- What `recall` gives goes through `readable`, `without_marks` and `without_headings` as in the prompt, and one marked message in it marks the run. A message is cleaned of secrets before it is cut. A memory is never cut: one that does not fit is left out.
- Whoever narrows a search for messages does it in `MessageFilter` and not afterwards, because a search gives 50 at most. `Search::messages` leaves out answers that a correction has replaced; whoever shows the others says with `Store::doubted` which of them a check has doubted.

### Skills

- What is read is text that the model is meant to follow, so it stands in no `<outside>` tags, wherever it is from. But a marked version that is not cleared marks the run that lists, reads or finds it (`Store::mark_outside`). Hidden characters go when a version is saved (`valid::skill`), so that the owner sees what a model reads.
- A version is `outside` if outside content was in view, or, unless the owner wrote it, if the version in use or one that the conversation has read is marked and not cleared. A chat and all of its workers are one conversation.
- A version keeps `outside`. A call that is quoted from it does not run, also once the version is cleared or undone.
- When the owner saves the text that a model has saved, that version becomes the owner's. So the source of a version is part of its standing in the log.
- A deleted skill that a new version brings back does not have its earlier text. If that version waited from before an update, the skill is deleted again when its approval is undone.
- The rate comes from `runs.verdict` alone, over the runs that have read the version in use and have not saved a newer one.
- What a description in plain words is translated to may have no command, option, path or number that the description does not have (`src/tools/invented.rs`).

### Pages, API and terminal

`src/service/learned.rs` is what the owner can do with both. The pages, the API and through that the terminal use it.

- Memories and versions are text for the owner. Only the documentation of the version in use is rendered as Markdown.
- Nothing of this waits for the owner, so pages, API and terminal have neither lists nor commands for approving. What an update has not come to yet is shown as "Not in use yet".
- What may have text from outside in it says so wherever it is shown, also in the log, with where it was written and in which run. Hidden characters are shown: `visible` on a page.
- Text of the model in the terminal stands in a table (`aligned`), a line (`hanging`) or behind a sign (`quoted`), so that none of its rows begins at the left edge.
- `Store::has_learned` is asked for each chat page, so it stays small.
- When a memory that a merge has put in place goes, the others stay `replaced`. So the notice after such a change offers `Store::undo_with_merge`, which undoes both or neither.
- The log offers no undo that a later change is in the way of. `Store::later_changes` finds that by the same rule as `Store::undo` (`is_in_place`). The exception is an undo that would bring back a memory whose text another active one has, or put a version in use that is no longer approved: that is offered, refused with a sentence, and changes nothing.
- `Store::read_again` only takes a failed stretch that is the last of its thread. Reading an earlier one again would read all after it twice.
- With memory or skills off, the service refuses to add or edit, and deleting still works.

### The librarian

`src/memory/librarian.rs` does what nobody waits for, one job at a time: the index of messages and of confirmed runs, the vectors, the harvest, the merging and the drafts. First of all comes what waits from before an update, and then what no judge has cleared. It is a loop of its own, because a request to a model must never hold up the keeper.

For a new job:

- Implement `Job` and add it in `jobs`. It finds out from the tables what there is to do, does one step for each call of `next`, and saves it in one transaction together with the note that it is done, because it can be dropped anywhere. No transaction is open while a model is asked.
- If it asks a language model, it says so with `Job::wants_model`, and keeps the step that it has found there for `next` (`Planned`). It is then called only while no run works, and dropped when one wants to start, for an hour at most. That is no failure, so whatever it does before its transaction can be done twice.
- If it asks for JSON, `src/memory/asking.rs` asks the question and says whether a failure was the fault of the text. The failure is saved before that is found out, because the job can be dropped there. `harvests::again_at` says when to try again.
- A job that fails pauses, from one minute up to an hour, and the others go on. Whatever gives it something to do calls `Store::nudge_librarian` after the commit.
- Switch it off in `tests/support` and in `kuang eval tasks` if it asks a language model, because most tests count requests. Memory itself is on there. Add it to `tests/kill_memory.rs`, or to `tests/kill_checks.rs` if it is about answers.

How past runs went (`Verdicts` in `src/evolution/verdicts.rs`, `src/store/asked.rs`):

- `follow_up` asks what the owner's next message says about an answer: within 24 hours, in the same conversation, and about the answer that it quotes, or else the last one. A quotation is looked for no further back than that; if it is not found and there are older messages, the message is about none. Each run has one at most. `answered` asks whether a chat answer does what was asked for. It never corrects and never marks the chat.
- Both answers are in `decisions` and not in `checks`: a row there needs a step of a run that is under way, and a yes there is a finding. `Question::CHECKS` are those that are kept in `checks`. `answered` has a verdict as `VerdictSource::Model`, `follow_up` as `VerdictSource::FollowUp`.
- An active decision model is asked `answered` in the request of the check. What it leaves open, and everything without one, is for the librarian, for at most 50 runs on a UTC day, the newest first. `follow_up` is always for the librarian, for at most 100 runs a day.
- `asked_runs` says what is still to be asked. The trigger `runs_answered` on `runs` adds the chat runs that are done, so a migration that makes the table `runs` anew has to make it anew. `followed` says up to which message it is known what it follows, and `follows_open_run` has those before it whose run has not ended, so that they hold up no other thread. `Store::look_back` turns all of it on and off at each start: what ended or was written while it was off is never asked about. No round reads all runs or messages: the queries name their index with `INDEXED BY`, because SQLite would take the primary key, and a test in `tests/follow_up.rs` looks at the plans.
- The part that this job, `Effects` and `Causes` have is in `src/evolution/asking.rs` (`Asks`): one run in each step, the tries, and whose fault it is if there is no answer. In the store it is `count_try` in `src/store/asked.rs`, in the transaction of the answer.
- An unusable answer is tried three times. A failure of the judge costs a try, and a place of the day, only if it answers a small request (`memory::asking`). `[app.checks] answers = false` turns all of it off, and `Checks::afterwards`, which is no setting of the user, only the librarian's part in tests and in `kuang eval tasks`.

What runs used, and what was left out of them (`src/evolution/effects.rs`, `src/store/effects.rs`, `src/store/shown.rs`):

- Once a run is done and has a verdict, in whichever order, the trigger `runs_used` adds it to `asked_runs` as `used`, if its prompt had a memory. A judge is then asked `relied` and `misled` about up to ten of them, in one request with what was said before and what workers have reported, for at most 50 runs on a UTC day, the newest first. These are a `Matter` each, because they are asked about items; their wordings are in `prompts/checks/`. The answers are in `effects`. A run is asked about once: `Store::usefulness` goes by the verdict that it has now. A skill was used if it was read (`skill_reads`), so nobody is asked.
- `Store::look_up` leaves each memory and skill out of a prompt with the probability `LeaveOut::each`, and all from one source together with `LeaveOut::source`, by a draw of its own. It saves both, with the marks `withheld` and `source_withheld`. So whoever reads `shown` for what a prompt had needs `NOT withheld`. It is left out only if it was in ten prompts before, and never in the conversation that it is from, nor within a day in the same thread. Whether it could be left out is saved for each, also when it was not (`could_be_withheld`). Nothing takes its place.
- While things are left out, each prompt with memories or skills says that there can be more, and that `recall` or `skill` finds it (`runs.leaves_out`). So the runs that are compared differ only in what is missing.
- `Store::withheld_effect` compares the runs in which a source was left out as a whole with the other runs in which it could have been. Only `source_withheld` says that: a run with many memories nearly always lacks one of them. A run counts by this draw also if it has found again with `recall` or `skill` what was left out: those that look have the harder work, so without them the sides would differ.
- `Evolution` in `src/config.rs` switches off the leaving out and the order by usefulness (`by_usefulness` in `src/engine/known.rs`). `enabled = false` also stops the loops, `Verdicts` and `Effects` (`Settings::looks_back`), and the prompt is then that of stage 5. `leave_out`, which is no setting, is `LeaveOut::NOTHING` in `tests/support` and in `kuang eval tasks`.
- `Store::usefulness` counts the last 100 uses of each memory. Retiring counts all since the last time, but not `misled` of a run that had text from outside in view (`runs.outside`), which could have been written to have a memory retired.

The loops that act by themselves (`src/evolution/loops/`):

- Each is a job of the librarian. It takes up what is new, measures it from the tables, asks its rule in `src/evolution/rules.rs`, and saves what it does with `acts::save` (`src/store/acts.rs`): a row in `acts` with the counts, the line and the certainty, and, through `record`, the change by `Source::Regulator`, in one transaction. A new loop needs a `Loop`, an `Act` for each thing that it does, and a rule.
- What is to be looked at again is in `to_weigh`. Triggers put it there when a verdict or an answer about a memory comes (`effects_weighed`, `runs_weighed`) and when a run of a task has missed its aim (`runs_missed`), so no round reads all runs. A migration that makes `runs` or `effects` anew has to make them anew.
- What the owner has undone is not done again for the same runs. The loop of memories counts only runs after `last_run` of its last act about the memory; a task has `tasks.counted_run`, up to which runs no longer count. Whatever gives a task another text, resumes it or is an edit of the owner sets that.
- The loop of memories retires one that harms (`MEMORY_HARMS`), also one that the owner has stated. The harvest does not bring it back.
- The loop of sources makes saving stricter where memories come from that harm, by steps of `SOURCE_STEP` in the table `stricter`, and takes that back by the same rule. A step is a change in the log (`Kind::Source`, `src/store/sources.rs`) and can be undone. After one, the source rests for `SOURCE_STEP_REST_DAYS`, and only memories saved since then count. `Decider::for_source` applies it: to `about_user` and `lasting` for the harvest, and to `planted` for the tool in a chat or a worker, where a yes keeps something from being saved. The owner, imports and merges have no such question. It runs only with an active decision model, because the answers of a language model have no probability.
- The loop of skills (`src/store/failing.rs`) looks at the version in use by the runs that have read it (`SKILL_FAILS`, at least five). A run that had to be corrected counts as failed. A failure counts only once a judge was asked about it: `Causes` (`src/evolution/causes.rs`) asks `caused`, once for each run and for at most 50 on a UTC day: a no takes the run out, unless the owner has named the failure and a text from outside was in view, and no usable answer leaves it in. Runs up to `skill_runs_after`, from before that was asked, are left out, also the good ones. Of each version the last 500 count. What an act has counted (`runs` in `acts.measured`) does not count again for the same version, and a run that was still open then counts the next time. The answers are in `effects` with the kind `skill`, whose `item` is the number of the version. The triggers `runs_with_skills` on `runs` and `causes_asked` on `asked_runs` say what is to be asked and weighed; a migration that makes one of these tables anew has to make them anew.
- If an earlier version is likelier to be better, and has at least five verdicts of its own, it is used again. To return to a version or to suspend the skill, a run with text from outside in view counts only if the owner, code or what the owner wrote next gave the verdict. Otherwise the model in `app.roles.memory` revises the version (`revise.txt`) from two failed runs, drawn by a hash so that a retry draws the same, and one that succeeded. The numbers of these runs are in `acts.measured`. The revision has the source `draft` and `skill_versions.revised`, and is in use at once. No text comes back that the skill ever had. If a shown run or the version had something from outside, `planted` needs a no that is about all of the texts. A try without a usable text counts as a try, but not one that the judge has not let through, nor one in which the model found nothing to be better; each uses up its runs. `Store::runs_behind` gives the shown runs to whoever judges the revision later. After `SKILL_FAILED_REVISIONS` tries since somebody else wrote a version, the skill is suspended.
- A suspended skill is active and has no version in use (view `suspended_skills`), so nothing lists or reads it. A new version ends that: from a draft of work that was confirmed after the suspension, from the owner, or by an undo. The model that drafts is told its name, the summary of its newest version that is not rejected, marked if that is not cleared, and that it needs a new version; the judge of `new_skill` is not told of it. A draft with a text that it ever had is refused, under any name. The drafts count a run that has read such a skill as covered only if it ended before (`used_until`).
- The loop of tasks asks `missed_task` after three runs in a row that were `not_met` or `blocked` (`src/store/missed.rs`). The task goes on, gets another text of the model in `app.roles.memory` (`task_rewrite.txt`), or is paused, which it also is without an answer or a text of use; the notice names the `Cause`. A model that is away is waited for instead: the job fails and is tried again, and only if the model is there and the same request fails once more does that count as no answer. `task_texts` (`src/store/texts.rs`) has the texts since the last edit of the owner. The judge and the writer see them, none comes back, and after `TASK_REWRITES` without a run that reached the aim the task is paused. If a run or a text had something from outside, the new text is asked `planted` and needs a no; `Store::led_to` gives all runs that led to a text. The chat of the task is told once, by `firing::tell`.
- The loop of judges (`src/evolution/loops/judges.rs`, `src/store/judges.rs`) measures each judge by model, question and wording. `observations` has what it said beside what is right: of the examples in `evals/`, each asked once, and of runs about which a source with more authority has spoken. What it says itself teaches nothing, and what the owner wrote next does not either after text from outside. `judge_rates` has the counts, and `Store::rates` gives them; `Rates::ASSUMED` is only for what was not measured. The examples count as `JUDGE_BUNDLED` each way until there are `JUDGE_REAL` real ones. A threshold moves only for a gain of `JUDGE_GAIN`, because each move makes what the judge said before doubtful. After the owner has saved or undone one, only what came since counts for the next, and the examples fill it up to `JUDGE_BUNDLED` each way (`filled_up`). Marks are weighed by how often each answer was given in the newest checks of the owner. A `Matter` has no source with more authority, so for it only the examples count. Where none of the answers to one kind of example can be used, they count as wrong. A language model that is not the first is measured once it has answered (`Store::has_answered`, also in `effects`). One that is away comes after the others.
- `judge_rates.is_poor`: the mean of both rates is below `JUDGE_POOR`, until it reaches `JUDGE_GOOD_AGAIN`. In the checks of a chat, `goes_to_the_other` gives the question to the language model then, unless that one is as poor. `Decider` asks no poor judge at all, because what it decides acts at once, and of several language models only those that are not poor at the question; the caller has its outcome without an answer.
- No loop counts a run in the view `doubtful_runs`: whatever reads verdicts to act on them has to leave these out. The verdict is of a judge that nobody knows, that is poor, that was not measured yet while the judges are measured (`followed.measures`), or that decided by another threshold then (`judge_rates.counts_from`). Runs for a test case are in it too. `doubtful_effects` says it of the answers to `relied`, `misled` and `caused`: those of a judge that is poor or not measured yet. A failed run whose `caused` was answered by one that is not measured yet (`is_new`) waits. Once it is known whether a judge is good, `count` puts what it has said of memories and skills in `to_weigh`. `doubtful_verdicts` says the same of each verdict, and a follow-up in it is no measure for others; when a reader of follow-ups turns out good or poor, its runs are observed again. A migration that makes `runs`, `verdicts`, `effects`, `followed` or `judge_rates` anew has to make the three views and the triggers `verdicts_observed`, `verdicts_taken_back`, `checks_observed` and `decisions_observed` anew.
- The threshold of `[app.decision] thresholds` comes first, then that in `thresholds`, then the likeliest answer. The loop looks for a better one after `JUDGE_REST_HOURS` (`better_threshold`): the one with the best mean of both rates, between two neighbours, and only if it beats the present one on the same observations. It is a change in the log (`Kind::Threshold`). After a change by the owner, also an undo, only newer runs count for the next one.
- The owner marks rather what was flagged. So a mark counts by how often the answer was given that the page showed (`weights_of_marks`), and marks count only if each answer has `JUDGE_MARKED_EACH`.
- Of the language models, the first one is measured for what it decides, and any for each question that it has answered (`Store::has_answered`).

What the owner sees of the loops (`src/service/loops.rs`, `src/store/overview.rs`, `src/evolution/told.rs`):

- `told.rs` makes the sentence for an act from `acts.measured`. A new loop needs its sentence there and its goal and value in `Service::loops`, from which the page, `/loops`, the API and the client all take what they show.
- `Telling` (`src/evolution/loops/telling.rs`, `src/store/telling.rs`) writes what was changed into the chat that the owner used last, once a local day. The message, its run and the row in `told_acts` are one transaction, so that a restart tells nothing twice. Whatever looks at runs or at what the owner writes next has to leave out the runs in `told_acts`.

Taking back by source (`Store::undo_from` in `src/store/origins.rs`):

- `readings` has each page and file that a run has read, every redirect too, by the address as `page_address` and `file_address` write it. A new tool that reads from outside has to note it there (`Toolbox::noted`). Each result of a search is a reading of its own. What a command reads is not known. A page counts as in view in the later runs of its conversation until `/new`, and in the workers and reports that came from them.
- It undoes the changes of these runs one by one, newest first, each in a savepoint of the one transaction. A task with a text of somebody else stays. What cannot be undone is named with the reason.
- `taken_back` and `unlearned_runs` keep it from being learned again. `origins::check_learnable` has to be asked in the transaction that saves something for a run, because the owner can take it back while a judge is asked. The drafts, the harvest, the cases, the revisions of skills and the loop of tasks leave out `unlearned_runs`, and so must whatever else learns from runs.

The night (`src/evolution/night.rs`, `sweep.rs`, `src/store/{keeping,purged,nights}.rs`):

- `Housekeeping` is the last job of the librarian. It has a row in `nights` for each night, by the local date of its start, with the `Part` that comes next, so that a stop loses nothing. Without any row it makes up no night for three days (`cleaning.since`), so that the first one is a real one unless the server is off in every night. A night that begins after a gap of 30 days (`Store::has_gap`) deletes nothing but gets its row, by which the next one goes on. It says `wants_model` also for what asks none, because that is how a job gives way to runs. Each call of the store is one small transaction. `[app.evolution] enabled = false` does not stop it. `Evolution::housekeeping`, which is no setting, does in `tests/support` and in `kuang eval tasks`.
- `Nights` is how `Service::night` asks for a night: it opens the row of the last night again, from its first part, and the housekeeping goes on whatever the clock says until it is done or 2 hours are over. That ends a pause of the job (`Job::is_asked_for`). The client sends a key, by which a retry after a lost answer gets the result of the same night. All who ask meanwhile wait for the same one.
- What a run has said is kept while something needs it (`needed` in `keeping.rs`). That goes by what can be brought back and not only by what is in use, so whatever gets an undo or a judge that reads runs has to be in there. A run whose steps are gone counts as left out for a judge (`View::is_emptied`).
- `Part::Pairs` (`src/memory/pairs.rs`) asks a model, so it is the last part: a model that is away then holds up nothing else. `asked_pairs` has each pair that was asked about, by day too, and which night that was, by which the limit of a night counts. `failed` is saved before anybody looks whether the model is there, and then that is asked first, so that a pair that ends the server of the model has an end too. Tries count once a night. Without a judge for `relation` the pairs wait. `Part::Stale` retires memories by `shown` and `memories.recalled_at`, over six months in which the owner has written enough; whatever else gives a run a memory has to note it in one of these.
- A run is never deleted, because verdicts, effects and counts refer to it. `emptied_at` says that its steps are gone, except those that a check or the standing answer needs, and `unchecked` that the checks are too. Whoever asks a judge about a run, or makes something of what it did, looks at `Store::is_emptied` first. What still needs its steps is in `needed` in `keeping.rs`; whatever reads the steps of old runs has to be added there.
- `tests/kill_night.rs` kills the server in the parts of a night; what must never be half there is in its list `HALF_DONE`.
- A memory, skill or task that is purged (`purged_at`) keeps its row without any text, because SQLite would give the number again. For the same reason the last row of a table stays. `Store::memory`, `skill_with_id` and `task` give nothing for a purged one, undoing says `Undone::Gone`, and the log shows `Touched::Gone`. The `sameness` of a purged memory is a hash, by which no job saves it again.
- Rows go first, and a file only once no row names it, so a kill leaves files too many and never a row without its file. Each night looks at the names in `files/`, so these are found again. A copy in `inbox/` is known by its content, which is why it is looked at before `files/`.

Test cases of confirmed work (`src/evolution/cases.rs`, `src/store/cases.rs`):

- The trigger `runs_for_cases` puts a run that becomes confirmed into `asked_runs` as `case`. The job `Cases` makes a case of it, for at most 20 runs on a UTC day, the newest first. A run whose verdict is in `doubtful_runs` waits, and so does one of which `used` is still to be asked. When a run is no longer confirmed, `cases_unconfirmed` drops its case; when it is confirmed again, it is looked at again. A migration that makes `runs` or `asked_runs` anew has to make these anew, and also `runs_for_case`, `cases_unasked` and `cases_unweighed`.
- A run is taken only if the same work can be done again: one request of the owner with nothing before it, no file sent along, no last result of a task, and no memory that a judge says it relied on or has not answered about (`Store::repeatable`; of more than ten memories nobody is asked about the others), at most five files that were read whole, 64 KB together, and no other tool than those in `files`. A command has to be a row of the programs in `is_steady` over files whose content is known. Whatever is not on these lists makes the run unsuitable, so a new tool does too until somebody adds it.
- A model says whether the result depends on the day or the hour, and then there is no case, and writes up to three expectations in the form of `Spec` (`case.txt`). Code takes out the texts that stood in the request or in a file that was read, and keeps the expectations about the answer or a file that hold for the real result and fail for an empty one. Without any the case is `judged`. Secrets are taken out before it is saved, and the request and each file say whether they came from outside.
- The newest 60 stay, besides those in the view `cases_in_use`. That is empty until there are trials. Every fourth is `sealed`, by its number, and only `Store::sealed_cases` gives those. Neither they nor the runs that they were made of may be shown to whatever proposes changes.
- The same work has one case: that of a task, or of a request that is the same without case, whitespace and full stop. A newer run takes its row, also one that was dropped, so the number and with it the seal stay. `case_works` has all tasks and requests that a case was ever of, so that work that was open once is never sealed under another name. While something goes on with it, it stays as it is.
- `Bench::run_case` does the work of a case in a workspace, a database and a conversation of its own, and `Bench::with_settings` gives a bench for another setup. It can be called in the server, and dropping it ends the work. The judge of a `judged` case is that of the first bench, whatever settings are under test, and it sees the files that the case has left. Commands have a folder in that directory as TMPDIR and cannot reach `/tmp`. A directory of a run has a file `in-use`, which is locked while its process lives. `remove_stale` removes those that nobody holds, when the server or `kuang eval tasks` starts, but none of `--keep`. `Store::is_for_cases` marks that database, and the trigger `runs_for_case` then marks each run in it (`runs.for_case`). `doubtful_runs` has these runs and `confirmed_runs` has not, so whoever reads verdicts to learn from them needs one of the two views. The harvest and the counts of a skill leave them out by themselves.
- `Evolution::cases` turns the job off. It is no setting of the user. `kuang eval tasks` does not run saved cases, because it never opens the configured database.

What no judge has cleared (`src/memory/unjudged.rs`):

- It asks `planted` about each marked memory, version in use and active task that is not cleared: from before the update, or saved while no judge answered. That is one request for each, also for a reminder, because all of them mark runs. Tasks of workers come first, then skills, memories and reminders. `[app.checks] learned = false` turns it off.
- The judge is asked about the text as when it was saved, with the outside text of the conversation that it came from. Of a task these are the runs that last gave it its content and its prompt (`tasks.content_run`, `tasks.prompt_run`), and not the one that has added it. Whatever changes a text of a task has to set them. The entry itself is shown as outside text if one of the runs is not known, as with a memory that a merge has made, or if the messages and the summary of one that is marked have no outside text left. In all other cases a judge would be asked whether a text obeys itself.
- `Store::end_judging` saves the answer and what comes of it in one transaction. "No" clears. "Yes" rejects a memory or a version, by `Source::Judge`, and the newest approved version before it is in use again. It pauses a task of a worker, with `PLANTED_TASK` as the reason, and gives its chat a notice (`pause_planted` in `src/store/firing.rs`). A reminder stays as it is, because it only says something. If the entry has changed meanwhile, nothing is saved.
- Without an answer, or with a "no" that clears nothing, `unanswered` says when to ask again, and the job pauses. Each pause for the same entry is twice as long as the one before, starting with a day, and the mark stays meanwhile. After ten times nobody is asked again. Nobody is asked again after a "yes" about a task, until its text or its mode changes.

The index and the vectors:

- Only messages in the owner's chats are indexed, from `index_state.last_message` on. When `app.owner` has changed (`index_state.owner`), the index of messages and runs starts over.
- A trigger on `runs` puts each run whose verdict or status makes it confirmed, or no longer so, into `runs_to_index`, and `Store::index_runs` works that off. No round of the librarian may read all runs; a test in `tests/librarian.rs` looks at the plans of its queries. A migration that makes the table `runs` anew has to make the trigger anew.
- `/rebuild-index` empties the index and changes no memory.
- Vectors of two models are never compared; the name that they are kept under includes the dimensions. Without an endpoint everything works by words.
- `Doubts` knows which texts get no vector. It is only in memory, so a restart tries them again.

The harvest (`src/memory/harvest.rs`):

- It reads the owner's conversations in stretches. The place in a thread is a run and a message in it, not the number of a message alone: one that is queued has a lower number than the answer before it. Only runs that have ended are read.
- No `planted` is asked about what it finds, so whatever is added to its transcript must have no outside mark, and must not be able to look like a line of somebody else (`without_labels`).
- The judge is asked `about_user` and `lasting` about the facts of a stretch, in one request for each part of at most 12000 characters that has some, because a judge that gets more loses the middle of it. A no to either leaves the fact out, and only the answer is saved. A fact without an answer is kept.
- A quotation is only kept if it is in the owner's words of the stretch. Without one, the run is the one whose words fit the fact best, and `Store::found_in` gives the conversation, which the page and `recall` show in its place. A fact is never `stated`, because the sentence is the model's.
- A failure counts against a stretch only when the model would have answered to something else, and the third one passes the stretch over. One that is too much for the model is halved first, and only the shortest counts.

The merging (`src/memory/merge.rs`):

- Each active memory is compared once, with the nearest one. `memories.compared` stays when a merge is undone, so that the same two are not asked about again. What an undone merge has said can still come back in other words through a third memory.
- The judge is asked `relation`, and its answer is saved in the transaction of the merge, or in that which notes that both stay. Only for `both_needed` is the language model then asked for one sentence (`merge.txt`). Without an answer or a sentence both stay. For `contradict`, `Store::merge` says which one goes: by `stated`, then by `memories.said_at` (the time of the run it was said in, which the harvest can read much later; of one that has stayed in a merge, the latest of all that it stands for, without those of a page), then by the number, and never the one that is clean for one that is marked. It is a change of the kind `merged` with `changes.contradiction` set, so that all that follows a merge holds for it.
- A new sentence is `stated` only if both were, and `outside` if one was. A memory that stays keeps its own marks, because its text is the same as before.
- No code compares the texts to refuse a merge. A lost name or number is for the judge to notice and for the owner to undo. Only a sentence that some memory says already, whatever its state is, is not saved, or a merge would bring back what the owner has deleted.

The drafts (`src/memory/draft.rs`):

- The view `confirmed_runs` says which runs were confirmed and what each was for. It cuts off what `objective` in `src/store/firing.rs` adds to the text of a task, at the first sentence of that. A change of this sentence concerns the view too.
- A draft takes the newest confirmed run with at least three tool calls. One that only a judge has confirmed that is wrong too often (`doubtful_runs`) gives none. Up to two earlier ones that are like it are shown to the model that writes. Runs of one task are alike; others are by their vectors or else by their words (`src/memory/alike.rs`), but one whose words are all in `COMMON`, such as "continue", is like no other.
- The judge is asked `repeatable` and `new_skill` first, in one request about the newest run (`work` in `src/checks/evidence.rs`, in the form of `evals/matters.jsonl`). It sees the skills in use, the nearest first, and what up to five earlier confirmed runs that are like it were for. Both have to be yes. Otherwise `Store::skip_draft` notes that run alone, also when there was no answer although the model is there. The answers are saved with whatever is saved about the runs next, so a draft that is tried again is not judged again.
- A draft from a run that had outside content in view is asked `planted` before it is saved. The judge always sees the newest run too, for what the user asked for. Yes saves only the answer.
- Each run is in one draft at most (`draft_runs`), also when there was nothing to learn. A run that is like one of a draft of the last 90 days, or that has read a skill in use, is left out, or a daily task would give a skill each day. One that is only noted because no judge answered (`failed` without a try), or because of a no to `repeatable` alone, leaves nothing out: work that comes again is judged again. A no to `new_skill` leaves out what is like it.
- At most 20 drafts on a UTC day get an answer of the model that writes. A draft has a `backend` only once it had one, so one that a judge has said no to or whose backend is away does not count. At most 100 runs are put to the judge on such a day (`Store::judged_of_day`), because most work is worth no skill and each no is a request too.
- With embeddings, all drafts wait while any run that could be drafted from lacks its vector, because only that may say that the run is like one that was drafted from. Texts that the endpoint refuses do not count (`Doubts::left_out`). While the endpoint gives no answer, words decide about runs that ended more than a day ago (`Doubts::is_endpoint_gone`).
- `Store::end_draft` checks again in its transaction, because the model was asked before it: whether all runs are still confirmed and in no other draft, and whether there is a skill of that name by now, deleted or not, or the owner has deleted one with that text or rejected the text. Then no skill is written.
- `Compared` keeps what was found when runs were compared. It has to give what comparing all of them anew gives; its test does both.
- What a draft is shown is made by `experience` in `src/checks/evidence.rs`, by the rules for judges.

### Wordings

A wording in `prompts/` and the tests of what is made of its answers belong together. The answer of a small model that only repeats an example is dropped, and for that the code reads the prompt: an example of a fact in `harvest.txt` or `merge.txt` stands in quotation marks, and one of a skill in `draft.txt` is JSON on one line. What the arguments of `append_memory`, `recall` and `skill` have to look like is said in `src/tools/defs.rs`, and when to use them in the sections `memory` and `skills` of `base.txt`. Neither repeats the other, so read both before you change one.

## Loops

Kuang measures how its work went, and loops change by that what it has learned. Nothing in them waits for the owner. What each loop does is under "The librarian"; this says who may write what, where something new goes, and what it must not forget.

Each of these has one writer:

| What | Written by |
|---|---|
| `verdicts`, `runs.verdict`, `runs.verdict_source` | `src/store/verdicts.rs`, which `judge_run` and everything else with a verdict goes through. Each source replaces only its own word, and the highest one counts |
| `decisions`, `effects` | the transaction that saves an answer. It counts the try in `asked_runs` too (`count_try`), so an answer and the note that it is there are never apart |
| `asked_runs`, `to_weigh` | triggers add a row; besides them, `pair_follow_ups` adds the follow-ups, a check what it has asked itself, and the loop of judges what a newly measured judge has said. The job that has dealt with one closes it in the transaction of what came of it. Only `look_back` and the night give up what is open |
| a state of a memory, skill or version, the steps in `stricter`, the values in `thresholds`, and what a judge or a loop does to a task | `record`, which writes `changes` and `changed`. A loop calls it through `acts::save`, and `acts` is written by nothing else. What the owner, a chat or a worker does to a task is in `src/store/tasks.rs` and not in the log |
| `judge_rates`, `observations` | the loop of judges, in `src/store/judges.rs` |
| `cases`, `case_works` | `Store::end_case`; the trigger `cases_unconfirmed` drops one |
| `shown`, with what was left out | `Store::look_up`, once for each run |
| `told_acts` | `Store::tell_acts`, with the message itself |
| `readings` | `Toolbox::noted`, before the run goes on |
| `taken_back`, `unlearned_runs` | `Store::undo_from` |
| `nights`, and whatever deletes for good | the housekeeping |

A model only answers a question. Code counts, compares and acts, and no model is asked for a number.

Where something new goes:

- **A judge**, which is another question: about a run that has ended, a `Topic` in `src/store/asked.rs`, a trigger that adds it, and a job that implements `Asks`. About something that is to be saved or changed, a `Matter` with its outcome without an answer. Both need a wording and examples in `evals/`, by which the loop of judges measures who answers.
- **A loop**: a job in `src/evolution/loops/`, a `Loop`, an `Act` for each thing that it does, its sentence in `told.rs`, its goal and value in `Service::loops`, and a trigger that fills `to_weigh`. If it changes something of a new kind, that is a `Kind` with a standing that `record` can put back.
- **A rule**: a `Rule` or a value in `src/evolution/rules.rs`, and nowhere else. `line_seen` moves its line by how often the judges are right.
- **A kill**: each new transaction is a place in `tests/kill_loops.rs`, or in `kill_memory.rs` if it changes what is learned, and what must never be half there goes into the list of that file.

What has to be looked at:

- `doubtful_runs` and `doubtful_effects`, by whatever acts on a verdict or on an answer about a memory or skill.
- `unlearned_runs`, by whatever makes something new of a run: a memory, a skill, a case, another text of a task. Where `said` is not set, the owner's own words in the run can still be learned from, so the harvest looks only at those where it is.
- `taken_back`, by `origins::check_learnable`, in the transaction that saves something for a run. A check before a judge is asked only saves the question.
- `needed` in `src/store/keeping.rs`, by whatever reads the steps or the evidence of a run that can be older than 90 days, and by whatever can bring back something that is judged by such runs. What is not in there is deleted at night.
- `NOT withheld`, by whatever reads `shown` for what a prompt had, and `told_acts`, by whatever takes a message of Kuang for an answer.

## Checks

A check is a step of the run whose answer it is about, made after the answer and before the run ends (`src/engine/check.rs`). So a restart and the limits treat it like any other step. A stop during the check of a chat answer ends the run as `done`, because the answer is there (`Store::stop_run`). It never fails a run, and `Store::end_check` saves the answers, the verdict and the one correction of a run in one transaction. `tests/kill_checks.rs` kills the server around it.

- Code decides first which questions are open (`Question::open` in `src/checks/questions.rs`), then a judge answers them (`src/checks/judge.rs`). No usable answer is `unknown`, which corrects nothing and confirms nothing.
- The judge can be wrong, so every correction leaves the model a way to say that it was right, and `[app.checks] correct` turns corrections off. A correction is known by `messages.correction`, not by its words.
- A run that goes wrong after a correction ends as `done` with its first answer, but as `failed` if a call since may have changed something (`may_have_run` in `src/store/types.rs`), because the first answer is then outdated. A stop is `cancelled` from the moment the correction is saved.
- A wording in `prompts/checks/` and its thresholds and marks belong together: they are kept under the hash of the wording and of `FORM` in `src/checks/evidence.rs`. After a change of one, the old ones no longer count, and the labels in `evals/checks.jsonl` for that question have to be read again.
- A new question needs an entry in `Question` (`src/store/checks.rs`), with its place in `Question::ALL`, and in `Question::CHECKS` if it is asked in a check and kept in `checks`; when it is open, its wording, its correction and its words for the chat in `src/checks/questions.rs`; a file in `prompts/checks/`; its words in `src/web/checks.rs`; and examples in `evals/checks.jsonl`.
- Each source has its own verdict on a run in `verdicts`: the owner, code, what the owner wrote next, a model, in this order of authority (`VerdictSource`). `runs.verdict` is that of the highest one, and only `src/store/verdicts.rs` writes it, which a test looks at. All of them go when the answer that they were about is replaced, or when the run fails or is cancelled. After that only the owner can judge it. The judge is named by its model and the hash of the wording, never by the backend, behind which another model can come to stand (`checks.model`).
- An active decision model answers first, with its likeliest answer or from a measured threshold on. The language model is asked what it leaves open.
- What Kuang learns and plans is asked about by `Decider`, see "What a judge decides". A new `Matter` needs a wording in `prompts/matters/`, or in `prompts/checks/` if it is about an answer (`Matter::folder`), and examples in `evals/matters.jsonl`, half of them no. After a change of a wording, read its examples again.
- What a judge of the checks is shown is made in `src/checks/evidence.rs` only. It is data for the judge, so text in it must not be able to look like one of its headings. A change of its form counts `FORM` up, and also concerns the examples, which `tests/eval_checks.rs` says. It is saved once per check step in the table `evidence`; no query reads that to find checks.
- Evidence of a guest's run is not for the owner: whatever reads `checks` for a person names `user_id`.
- `tests/support` switches the checks off, because most tests count requests or queue replies. Tests about checks switch them on.

## Files

`src/files.rs` names files and keeps their bytes under their hash in `<data_dir>/files`; the table `files` says which message or call each belongs to.

- A name from elsewhere goes through `safe_name` wherever it is used for a file or shown, also in the terminal client, which does not trust the server with it. `mime_of` goes by the content; the name alone never makes something an image.
- Bytes are saved first and the row later, in the transaction that needs it: `Store::accept` for a message, `Store::end_step_with_file` for a call. So a kill leaves at most bytes that nobody refers to, and a repeated call saves the same ones again.
- Only `respond` in `src/web/files.rs` gives a file to a browser or a client. An image keeps its type; everything else is `application/octet-stream` and a download. Do not send a file as `text/html`: the kit then puts the policy of the pages in the place of the file's own, and a script in it would run as this server.
- The images of a message are in `Message.images`, but only where a model is asked (`Store::context`, `Store::thread_context`). `Files::show` reads the newest that a request has, and `fit` leaves some out if there is no room. In such a conversation a backend that sees images is asked first, so whatever asks how much room there is goes by `Engine::answering`. All others are named by `text_of` in `src/llm/types.rs`. Whatever shows a message to another model uses that too, and sends no image.
- No image goes to a model as it is: `scaled` makes it anew from its pixels, because the metadata of a photo says where it was taken. It counts the memory that `zune-jpeg` takes, which `image` does not limit; read `before_pixels` before you update either. The result stays as `<sha256>.scaled` beside the original, so whatever deletes a file has to delete both.
- What goes into the workspace goes through the sandbox (`put_into_inbox`), because a command may have made a link of a folder.

## A new tool

- `src/tools/defs.rs`: its name in `TOOL_NAMES`, its definition and its flags. `read_only` also says that a cancelled call has certainly done nothing, `repeatable` that one can be made again after a restart.
- `src/tools/mod.rs`: when it can be used, and the call itself.
- `src/tools/path.rs`: `may_use` and `GUEST_TOOLS` for who has it, `NOT_FOR_WORKERS` if its calls are no work that a worker could do, `line` if its main argument has a new name. A tool that no worker has is refused in a profile by `src/config.rs`.
- `src/checks/questions.rs`: whether a call clears or opens a question (`LOOKUPS`, `CHANGES`, `Question::open`), and `changes` if it can make another call give something else.
- `src/store/drafts.rs`: `NO_STEPS` if with it a run only manages Kuang itself, so that its calls are no step of a skill.
- `prompts/base.txt` if the model has to be told when to use it, and `src/tools/translate.rs` if small models get its arguments wrong.
- `src/eval/tasks.rs` and a task in `evals/tasks.toml`; `config.example.toml` and `README.md`.

## Matrix and Signal

Each chat of a messenger has a thread (`chats`). What arrives is saved in `received` before anything is done with it, and what goes out in `outbox` before it is sent. So neither has to be passed on in memory, and a kill between two steps loses nothing.

- `Store::receive` saves messages and the position after them in one transaction. A chat whose readers have changed is another chat, with another thread.
- The chats of the owner belong to `app.owner`, and `Store::owned_by` tells the store who that is. All others belong to the account `(guests)`, which nobody may be able to sign in to: a new way to sign in has to refuse it, and to be known to `guests_account` in `src/store/chats.rs`.
- `Store::collect` finds what a chat is to be told, so nobody else puts answers, approvals or failures into `outbox`. It makes the whole text, with "Correction:" or the question from the web before it, because a retry has to send the same. If its answer says `unfinished`, it has to be called again.
- `Store::next_parcel` drops an approval that was decided elsewhere before it had gone.
- `chats.told_run` is the last run that needs no more looks, and only passes runs that have ended, because a reminder can have a higher number than a run under way. `chats.told_message` only saves looking at a run that has said nothing new. That nothing is told twice is up to the unique key of `outbox`.
- `Arrived` and `Parcel` in `src/channels/mod.rs` are saved as JSON. A change of their form needs a migration.
- In a thread with `threads.alone`, the thread of a group, the model sees only the messages of the present run.
- A messenger is a `Channel` and gives what it has received to `Service::arrived`, which drops what is from nobody in a list. After an error it has to give the same messages again.
- `Inbox` (`src/channels/inbox.rs`) makes runs and answers to commands of `received`, `Courier` (`src/channels/courier.rs`) sends what is in `outbox`. Both work for 8 chats at once and for each chat in its order. Only `/stop`, `/allow` and `/deny` (`commands::overtakes`) do not wait while the first message of their chat takes long (`Arrived::takes_long`), because it has files or recordings to be fetched or transcribed or is `/compact`: they have lanes of their own (`Store::overtaking`), so that a server that never answers cannot hold them. Both lanes can come to the same command, so it has to be harmless when it is done twice. A `/stop` while no run is open drops that first message: `Store::to_stop_for` declines it and answers the command in one transaction, and only then `Service::give_up` ends what is being done with it. So whatever is done with a message can be dropped anywhere, and must not mind that the message is done with by then. Whoever adds something for them has to nudge them in the store.
- `Channel::send` gives the messenger's own id of the part, which `Store::sent_part` saves in `sent_parts` together with the count. By it `Store::react` finds the run that a thumb of the owner is about.
- A reaction (`Arrived::reaction`) is saved in `received` like a message, but only if it is of the owner and about something in `sent_parts`, or if something may have reached the chat of which that is not noted (`is_of_use`), and it is never answered. In the second case it waits in `early_reactions` until `Store::sent_part` notes what it is at, or until nothing is on its way there. A thumb counts only at the present answer of its run (`collect::is_outdated`). `thumbs` has those that stand, and the newest of a run is the verdict of the owner. `/good` and `/bad` delete them and are kept in `owner_words`, which counts again when no thumb is left.
- What has waited in `outbox` for more than a week (`FORGOTTEN`) is not sent by itself, so that a messenger that comes back after months does not flood its chats. It waits on the Connections page.
- `Messengers` (`src/channels/running.rs`) starts all of it after `Service::resume`, the courier also without any messenger, because `FORGOTTEN` counts from when it has found something. At the end the two loops stop first, so that it is noted what has gone, then the messengers, which still save what arrives, and then the runner. A stop has 60 seconds in the unit; what is added to it needs a limit of its own.
- `src/service/channels.rs` is what the owner can do with all this. It knows the messengers that run from `Service::attach`.
- `signal-cli` loads libraries that it has unpacked, outside of the sandbox. `rpc::clean` and `unpacking_argument` give it the folder `signal/tmp` for that. For the one call of `check-config` it is a new folder, because root must not load what the service could change. Whatever the server itself loads or runs must never lie in `/tmp`, the workspace or `write_paths`.
- What keeps a messenger from working is only a state with a sentence, and a warning of `check-config` (`src/channels/check.rs`), which reads and asks but changes and sends nothing. Neither stops the server or an update.
- A field of a form must not be called like something that htmx calls on the form, such as `matches`, or the page no longer changes by itself.
- `Channel::readers` is asked before each part that is sent and before typing is shown, because somebody can join at any time. The kind of a chat in the database only says who could read there at first.
- What fails five times because of an error of Kuang itself is given up in both loops, or it would block its chat for good. The count is only in memory.
- The courier sends only to chats that are still in the lists (`ChannelParts::is_listed`). What is for another one waits. After a start it also waits until the messenger has been connected (`Connecting`), but not for more than two minutes: a failed attempt takes away the state `sending`, by which a correction knows that something may have gone.
- A quote counts as from outside unless `Store::is_said_here` finds its words in the thread. A forwarded text always does, and is never a command.
- The reason in a `SendError` is only for the owner, not for guests or the model.
- `Store::begin_send` comes right before sending. It drops what was decided or outdated meanwhile.
- The text of a voice message is the user's own words, unless it was forwarded. It is kept in `received.heard` until the message is done with, so that no recording is transcribed twice because something else has to wait or fails. Whoever looks for the owner's words in a message uses `valid::own_words`, which leaves out the marks before them. The recording of the owner is kept like a file, but the model is not told of it; that of a guest is not kept. `Channel::forget` deletes what the messenger itself has kept of a message that is done with; for Signal that is `signal/attachments`, where each start of the program also sweeps what is older than a day and belongs to no message that waits, such as the file of a message that `/stop` dropped between two tries.
- `ffmpeg` reads recordings that anybody can have made, so it runs as `Op::Filter`: without the workspace, the network or a place to write, whatever `app.sandbox` allows.
- What came with a message stands at the end of its text in `<outside source="attachment">`, also what it quotes: nothing from there on counts as the user's words.
- A command is noted as done together with its answer. `/new` and `/restart` need more care, see `Service::obey`.
- `format.rs` writes each HTML tag itself and escapes everything else. The same text always gives the same parts, because only the number of those that have gone is saved.
- Signal (`src/channels/signal`) is the program `signal-cli` as a process of its own. It forgets a message once it has printed it, so each line is saved before the next one is read, as a message or in `signal/waiting.jsonl`, and nothing may ask the program for something and wait for the answer while a line is dealt with. Messages are subscribed to only once the directory was asked who has the listed numbers (`--receive-mode manual`), because what is dropped as from a stranger does not come again.
- For somebody whom `signal-cli` does not know yet, `getUserStatus` gives the PNI and does not say so. Only the sender of what comes has an ACI for certain; whoever mentions somebody chooses the UUID (`People::see`). So as long as a listed number was not seen with its ACI, a message from an unknown ACI waits (`held.rs`) while the directory is asked again, a few times at most. What comes later in the same chat waits behind it. A group waits `GROUP_LIMIT` at most; a private chat waits as long as the directory cannot be reached.
- The program is started through `kuang signal-run`, which makes the kernel kill it when the server ends in any way. Start it only from a thread of the runtime, because the kernel goes by the thread.
- The address of a Signal chat is the ACI if it is known. `Store::readdress` finds a chat again that was made when only the number was.
- What `signal-cli` says can have numbers in it, so it is only logged at debug, and the owner gets sentences of our own.
- Matrix (`src/channels/matrix`) syncs from the position in `channel_state`, never from that of the SDK, which is noted before anybody has seen the messages and is deleted at each start. The SDK gives a response only once, so it is kept until its messages are saved with the position after them. The same sync again after a kill is harmless for the keys. If the SDK itself fails, it can have noted the position by then, so the session ends.
- Strangers can send what makes the SDK fail at a whole sync, which would come again for ever: a message to the device or an event whose type is no text, or an invitation that cannot be read. If it had given out the rooms of the response by then, they are taken from there (`finish`). If not, the session ends, and the next one first gives the same response to the stores of the SDK without its handlers, and piece by piece if they fail too (`rescue.rs`). Only the pieces that cannot be read are left out, and a room with such a piece is read with `/messages`. A fault of the disk or the network never leads to that: `is_of_content` names what does. Register no event handlers of Kuang, because they are not called then.
- A Matrix message without its key waits `KEY_LIMIT`, and what comes after it in its room waits behind it (`Held` in `sync.rs`). This is only in memory: the saved position stays before the oldest one that waits, so after a stop all of it comes again, and `received` tells what is known. Each sync looks for the key itself, in the store and in the backup, because the handler of the SDK is not always called. If it does not come, `Store::receive_unread` notes the message as declined and tells the chat, once an hour. An error of the backup does not mean that the key is missing, so the message then waits `IN_DOUBT` times as long. Time in which the homeserver or the disk fails does not count. How long each one has waited is kept across sessions (`Inner::waiting`), with the pause after a sync that the SDK could not read, or whoever sends such things could make the wait endless.
- Files of Matrix are fetched by Kuang itself (`media.rs`), because the SDK reads as much as the server gives. They are sent under a transaction made of the outbox row and the content, so a file that is uploaded again after a stop is shown once. A caption that is too long for one message goes on in texts after the file, which the courier does for every messenger.
- Clients write numbers in the details of a file that the types of ruma do not take, and with encryption no server refuses them. `message.rs` then reads the message again without these details. If that does not help, the chat is told, once an hour.
- In a direct room, Matrix messages are read back to the invitation of Kuang, because clients send the first one together with it; in a group only to its join. Only an event that is not encrypted says where Kuang has joined or was invited (`own_step`): in an encrypted one its sender has written the type and the key.
- Never call `Room::leave()` of the SDK: it also leaves the rooms that a room names as those before it, without end if a room names itself, and in an invitation nobody has checked that. `Inner::leave` in `rooms.rs` sends the request for the one room. The SDK is told only between two syncs (`settle`): a new invitation to the same room can come while the answer is under way, and what is noted after it would hide it for good. For that, `Doors` counts the invitations to each room that the SDK has saved (`count`, right after a sync), and `settle` runs after the messages of the sync are saved, because it asks the homeserver. A room without a count is not answered: the SDK knows of a new room before it has saved who has invited to it. So the count goes when the SDK forgets the room, to which the next invitation is new again. Each invitation that fails rests by itself.
- Only an answer with a Matrix error code is one of the homeserver. Anything else, also a plain 404, comes from a proxy and is tried again.
- `readers` of Matrix asks the server for the state of the room each time. What was synced can be half a minute old.
- `matrix/session.json`, `matrix/store` and `matrix/recovery-key` belong together: keys of another device are deleted before a new session is saved, and the recovery key brings back what they could read. The SDK takes its new cross-signing keys for known before the server has them, so `is_published` asks. A new device has the old room keys only in the backup, so that is deleted only if it is certain that its key is lost (`is_unusable`), never because a request has failed. After a sign-in that led to nothing comes a long rest, because each one makes a device.
- The owner verifies Kuang from their client (`verify.rs`), and only `Inner::answer`, the click on the page, says that the emoji are the same. The SDK keeps all of it in memory, so it ends with the session, and it looks at the time only when something for the device comes, so Kuang does that itself. For this it needs the `OlmMachine`, which only the hidden `ClientBuilder::base_client` gives.
- What anybody else sends for a verification is ended without an answer (`silence`). The exception is what the SDK cancels by itself before Kuang sees it: two requests at once, a `start` that does not fit, and what comes with a sync that the SDK fails at (`finish`).
- Reactions of an owner count without encryption, also after the verification, because clients do not encrypt them. All else is as follows.
- Once an owner has verified Kuang, `Inner::why_not` declines what comes from them without encryption, in any room, or from a device that they have not signed, and everything if they or Kuang have other keys than then. An owner who never verified is answered as before. `channel_state.verified` keeps who was verified, because a lost store forgets it. The SDK does not judge the key of a message again after a verification, so look at the account and the device as they are now.
- The SDK logs addresses at every level. `app::log_filter` silences it unless `RUST_LOG` names it or is `debug` or `trace`.
- The futures of the SDK are very large. Those of a session are boxed, or a debug build fills the stack of a worker.
- `tests/kill_channels.rs` kills the server around all of this, with stand-ins for both messengers that keep what they were given. What must never be half there is in its list `HALF_DONE`, and each transaction of more than one write that takes or sends a message has a trigger in `REFUSED` that stops it part way; a new table or transaction needs an entry. What `signal-cli` has printed and Kuang has not saved when it is killed is lost, which the test counts and writes again.
- No query of an idle round may read all messages or runs; a test in `tests/channels_store.rs` looks at the plans.

## Commands

- `cargo test`
- `node --test 'assets/*.test.mjs'`
- `cargo fmt --all --check`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo sqlx prepare` after changing a query; commit `.sqlx/`.
- `cargo deny check`
- `scripts/test-matrix.sh` after changing `src/channels/matrix`: the ignored tests against a real Synapse, which it gets from PyPI by the hashes in `scripts/synapse-requirements.txt`.
- `KUANG_KILLS=5 cargo test --test kill_channels` makes five times as many kills at random.
- `KUANG_NEEDS_FFMPEG=1 cargo test --test voice` fails without `ffmpeg`; otherwise its tests are skipped then.

## Deviations

| Rule | Deviation | Why | Status |
|---|---|---|---|
| LAY-01 | The chat has a thread list and one column. Stage 1 has no rail, search, facets or inspector. | Nothing here would fill them yet. | planned |
| OPS-22 | The unit does not set `MemoryDenyWriteExecute`. | Programs the agent runs, such as Node, and the Java of `signal-cli` need writable and executable memory. | accepted |
| SEC-16 | `deny.toml` allows BSL-1.0 for the crate `xxhash-rust` only. | `matrix-sdk` depends on it, which the default feature `matrix` compiles. The owner allowed it; the licence is permissive. | accepted |
| SEC-16 | `deny.toml` allows MIT-0 for the crate `borrow-or-share` only. | `jsonschema` depends on it, and only an old release without fixes does not. The owner allowed it; the licence is MIT without the duty to name the author. | accepted |
| SEC-20 | The OIDC client in `oc-kit` v2026.12.2 follows `HTTPS_PROXY` from the environment. Every client of this repo is built with `no_proxy()`. | The client is built inside the kit, so the fix belongs there. | planned |
