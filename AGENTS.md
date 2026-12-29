# AGENTS.md

Kuang is a personal agent for one owner, used through a web chat and a terminal client.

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
- `src/tools/consent.rs` says which changes of tasks need the owner's yes whatever the settings say. A new way to have a worker act again and again, or after `/new`, belongs there too. `worker_delegation` with `not_before` does not ask: it runs once, keeps the outside mark, ends with `/new`, and can do no more than a worker that starts at once.
- `prompts/` holds the prompts; the sentences around reports and results are in `src/engine/prompt.rs`. A change of the arguments of `task`, `worker_delegation` or `skill` also concerns `prompts/translate_*.txt`, whose examples the tests carry out.

## Memories

`append_memory` (`src/tools/memory.rs`) saves them, and the system prompt of the owner's chats has those that fit.

- What a page says must never reach a later prompt as a memory without the owner's yes. So whether outside content is in view is read when the call is carried out, and then the text of the model waits. The one exception is what `valid::quoted_in` has found in a message that the owner typed: that text is saved, and not what the model wrote beside it.
- `src/engine/known.rs` decides once per run which memories its prompt has, in at most a tenth of the context, and `Store::look_up` saves that, so a restart neither searches again nor changes the prompt. Only active ones are shown, so what the owner deletes is gone with the next request.
- `flat` in `src/tools/path.rs` shows hidden characters as codes, for whoever approves something; `readable` leaves them out, for a model.
- `recall` finds memories and earlier messages that the prompt does not have. What it gives goes through `readable`, `without_marks` and `without_headings` as in the prompt, and one marked message or memory in it marks the run. A message is cleaned of secrets before it is cut. Whoever narrows a search for messages does it in `MessageFilter` and not afterwards, because a search gives 50 at most. `Search::messages` leaves out answers that a correction has replaced; whoever shows the others says with `Store::doubted` which of them a check has doubted.
- What `recall` gives takes at most a tenth of the context of the model asked first, or 2,000 characters if that is more. A memory is never cut, so one that does not fit is left out whole.
- Workers are given none and cannot use `recall`, and guests neither read nor write any.
- Memory is on in `tests/support`: with an empty table a prompt has no memories and no request more. Only the jobs that ask a model are off.

## Pages of memories and skills

`src/service/learned.rs` is what the owner can do with both, for the pages, the API (`src/api/learned.rs`) and through that the terminal (`src/client/memory.rs`, `src/client/skills.rs`). `src/web/memories.rs`, `src/web/skills.rs` and `src/web/learned.rs` (the log and its undo) are the pages.

- What waits is shown whole, through `visible`, with the reason that holds. For a version that is `Store::why_it_waits`, which the answer of the tool uses too; a new reason to wait needs an entry in `WhyItWaits`.
- Who approves names the number of a memory, or a skill and the number of a version, and never only the skill. Because the text behind a number never changes, that is the text that was shown; if another one waits by then, nothing is approved. For a version it is also the one in use that it was compared with (`Store::approve_version_over`); if another one is in use by then, nothing is approved either. The terminal shows what waits through `quoted`.
- Memories and versions are text for the owner. Only the documentation of the version in use is rendered as Markdown.
- `Store::waiting` is the one query that each chat page makes for the navigation, so it stays small.
- When a memory that a merge has put in place goes, the others stay `replaced`. So the notice after such a change offers `Store::undo_with_merge`, which undoes both or neither. A new way to take a memory out of use is covered if it goes through the log.
- The log offers no undo that would be refused. `Store::later_changes` says for a whole page which later change is in the way, by the same rule as `Store::undo` (`is_in_place` in `src/store/changes.rs`).
- `Store::read_again` only takes a failed stretch that is the last of its thread. Reading an earlier one again would read all after it twice. The page names failed stretches for 30 days.
- With memory or skills off, the service refuses to add or edit. Deleting still works, and the pages offer only that.

## Skills

A skill is a procedure under a name, with versions whose text never changes. The tool `skill` (`src/tools/skills.rs`) saves, reads and finds them; `src/store/skills.rs` has the rest.

- What is read is text that the model is meant to follow, and has no outside mark. So nothing but the version in use is ever given to a model, and that is always an approved one. `record` refuses a change after which it would not be. Hidden characters go when a version is saved (`valid::skill`), so that the owner approves what a model reads. What is shown or saved without them is redacted with `Redactor::clean_hidden`, or a secret with one in it would be whole again; that goes for memories too.
- A draft always waits. Another version that the owner has not written waits if outside content was in view, if the version in use is the owner's, or if outside content went into the version in use or into one that the conversation has read: any run of the chat thread and of its workers, for each of them. The version in use stays. What brings a deleted skill back does not bring its earlier text back while the new one waits, and the skill is deleted again if that is rejected.
- An approved version keeps `outside`. Reading it does not mark the run, but a call that is quoted from it does not run (`Store::versions_from_outside`), also once the approval is undone, and what is written after it waits and is `outside` too.
- When the owner saves the text that a model has saved, that version becomes the owner's. So the source of a version is part of its standing in the log.
- Every change of a skill or a version goes through `record`, which also keeps the words of the version in use and drops the vector of another one.
- The rate comes from `runs.verdict` alone, over the runs that have read the version in use and have not saved a newer one. A prompt has it from three verdicts on. `Store::look_up` saves the version and the rate of each line, so that a prompt stays the same while its run works; only a skill that leaves use, or whose version is taken back, is gone at once.
- What a description in plain words is translated to may have no command, option, path or number that the description does not have (`src/tools/invented.rs`).
- `src/engine/known.rs` chooses the list together with the memories, for workers too, by their objective, and in at most a twentieth of the context. Only a run that is offered `skill` has a list. Guests have none.

## The librarian

`src/memory/librarian.rs` does what nobody waits for: the index of earlier messages and of confirmed runs, the vectors, the harvest, the merging of memories and the drafts of skills. It is a loop of its own, because a request to a model must never hold up the keeper.

- Something new to do is a `Job`, added in `jobs` in the same file. It finds out from the tables what there is to do, does one step for each call of `next`, and saves it in one transaction, because it can be dropped anywhere. No transaction is open while a model is asked.
- A job that fails pauses, from one minute up to an hour, and the others go on. `Store::nudge_librarian` wakes the loop; whatever makes a memory or a skill active, ends a run or changes its verdict calls it after the commit.
- Only messages in the owner's chats are indexed, and only from `index_state.last_message` on. `/rebuild-index` empties the index and changes no memory.
- The harvest (`src/memory/harvest.rs`) reads the owner's conversations in stretches and saves the facts in one transaction with how far it has read (`Store::end_harvest`). The place in a thread is a run and a message in it, not the number of a message alone: one that is queued has a lower number than the answer before it. Only runs that have ended are read.
- What it finds is saved without the owner's yes, because nothing from outside is in what it reads. So whatever is added to its transcript must have no outside mark, and must not be able to look like a line of somebody else (`without_labels`).
- A fact is saved only with a quotation that is in the owner's words of the stretch. The memory keeps it as `quote` but is not `stated`, because the sentence is the model's. A fact that is an example of `prompts/harvest.txt` is dropped, so an example there stands in quotation marks.
- A failure is counted against a stretch only when the model would have answered to something else. A stretch that has failed is tried again after a pause and after the other threads, and a small request goes before it: once that is answered, any failure counts. One that takes too long, does not fit or is too much for a rate limit is halved first, and only the shortest counts. All of that is in `harvests`, in the row that is `trying`. The third failure passes the stretch over.
- Merging (`src/memory/merge.rs`) compares each active memory once, when it has its vector, with the one that is nearest to it, and asks a model whether both are needed. `memories.compared` stays when a merge is undone or the vectors are made anew, so the same two are not asked about again (`Store::were_merged` looks in the log too); an edited or a merged memory is a new row and is compared. So what an undone merge has said can come back in other words through a third memory. `Store::merge` checks in its transaction that both are still active, that nothing the owner has stated goes, and that no new text is made of one from outside, because the owner has approved only the text that was there. `src/memory/details.rs` checks before that that no name and no number is invented or lost, and that the merged text has hardly any other new words; otherwise both stay. A name is known by its capital letter, so one that begins a sentence is not noticed. Neither is a lost or added "not". The originals stay as `replaced` with their quotations. A memory that stays in place of another one is part of the change too, so the merge cannot be undone once that is gone. That the owner has stated it since is no obstacle.
- The view `confirmed_runs` says which runs were confirmed and what each was for. Of a run of a task that is the text of the task alone: the count and the last result that `objective` in `src/store/firing.rs` adds are cut off at their first sentence, so a change of that sentence concerns the view too. The job `runs` keeps `words_runs` equal to those of the owner (`Store::index_runs`), so a run whose verdict changes leaves the index. With `[app.skills] draft = false` no run is indexed, because nothing else looks for runs yet; switched on, all from before are.
- Drafts (`src/memory/draft.rs`) take the newest confirmed run that at least two earlier ones are like, and show a model the full steps of five at most. Runs of one task are alike; others are by their vectors or else by their words (`src/memory/alike.rs`), but one whose words are all in `COMMON`, such as "continue", is like no other. With embeddings the job waits until each run has the vector that it can get (`Doubts` knows those that get none), because only that may say that it is like one that was drafted from. It waits for at most a day after the run has ended; then words decide. Each run is in one draft at most (`draft_runs`), also when there was nothing to learn. A run that is like one of a draft of the last 90 days, or that has read a skill in use, is left out, or a daily task would ask the owner every three days. Every draft waits for the owner, because nobody has asked for it and no code can check it. `Store::end_draft` finds out in its transaction whether one of the runs has the mark or has read a skill that came from outside, and then the version is `outside`. It also reads the verdicts again, and writes nothing under the name or with the text of a skill that the owner has deleted, nor a text that the owner has rejected. A change of a verdict after that leaves the skill as it is.
- `Compared` keeps in memory what was found when runs were compared, so that only new ones, or those with a new vector, are compared with the others, in a blocking thread. It has to give what comparing all of them anew gives; its test does both.
- What a draft is shown is made by `experience` in `src/checks/evidence.rs`, by the rules for judges, but with all arguments of a call, up to 600 characters. It leaves out the calls in `NO_STEPS`, with which a run only manages Kuang itself.
- `src/memory/asking.rs` asks the question of a job and says whether a failure was the fault of the text; the failure is saved before that is found out, because the job can be dropped there. `harvests::again_at` says when it is tried again. A new job that asks for JSON uses both.
- A job that asks a language model says so with `Job::wants_model`. The librarian then calls its `next` only while no run works (`Store::is_working`), because both may share the hardware, and drops it when a run wants to start. That is no failure, and the job is asked again in the next quiet moment. After an hour it has its turn beside the runs. The job has no code for this, but whatever it does before its transaction can be done twice.
- `tests/support` and `kuang eval tasks` switch off the jobs that ask a model. `kuang eval tasks` makes the vectors of what a task brings along itself, before the first message.

## Checks

A check is a step of the run whose answer it is about, made after the answer and before the run ends (`src/engine/check.rs`). So a restart and the limits treat it like any other step. A stop during the check of a chat answer ends the run as `done`, because the answer is there (`Store::stop_run`). It never fails a run, and `Store::end_check` saves the answers, the verdict and the one correction of a run in one transaction. `tests/kill_checks.rs` kills the server around it.

- Code decides first which questions are open (`Question::open` in `src/checks/questions.rs`), then a judge answers them (`src/checks/judge.rs`). No usable answer is `unknown`, which corrects nothing and confirms nothing.
- The judge can be wrong, so every correction leaves the model a way to say that it was right, and `[app.checks] correct` turns corrections off. A correction is known by `messages.correction`, not by its words.
- A run that goes wrong after a correction ends as `done` with its first answer, but as `failed` if a call since may have changed something (`may_have_run` in `src/store/types.rs`), because the first answer is then outdated. A stop is `cancelled` from the moment the correction is saved.
- A wording in `prompts/checks/` and its thresholds and marks belong together: they are kept under the hash of the wording and of `FORM` in `src/checks/evidence.rs`. After a change of one, the old ones no longer count, and the labels in `evals/checks.jsonl` for that question have to be read again.
- A new question needs an entry in `Question` (`src/store/checks.rs`), with its place in `Question::ALL`; when it is open, its wording, its correction and its words for the chat in `src/checks/questions.rs`; a file in `prompts/checks/`; its words in `src/web/checks.rs`; and examples in `evals/checks.jsonl`.
- What a judge is shown is made in `src/checks/evidence.rs` only. It is data for the judge, so text in it must not be able to look like one of its headings. A change of its form counts `FORM` up, and also concerns the examples, which `tests/eval_checks.rs` says. It is saved once per check step in the table `evidence`; no query reads that to find checks.
- Evidence of a guest's run is not for the owner: whatever reads `checks` for a person names `user_id`.
- `tests/support` switches the checks off, because most tests count requests or queue replies. Tests about checks switch them on.

## Commands

- `cargo test`
- `node --test 'assets/*.test.mjs'`
- `cargo fmt --all --check`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo sqlx prepare` after changing a query; commit `.sqlx/`.
- `cargo deny check`

## Deviations

| Rule | Deviation | Why | Status |
|---|---|---|---|
| INT-01 | Tasks deleted more than 30 days ago are no longer listed, but stay in the database. | Purging them comes with the nightly work of stage 6. | planned |
| LAY-01 | The chat has a thread list and one column. Stage 1 has no rail, search, facets or inspector. | Nothing here would fill them yet. | planned |
| OPS-22 | The unit does not set `MemoryDenyWriteExecute`. | Programs the agent runs, such as Node, need writable and executable memory. | accepted |
| SEC-16 | `deny.toml` allows BSL-1.0 for the crate `xxhash-rust` only. | `matrix-sdk` depends on it, and only the optional feature `matrix` compiles it. The owner allowed it; the licence is permissive. | planned |
| SEC-20 | The OIDC client in `oc-kit` v2026.12.2 follows `HTTPS_PROXY` from the environment. Every client of this repo is built with `no_proxy()`. | The client is built inside the kit, so the fix belongs there. | planned |
| STK-10 | `jsonschema` stays at 0.20. | Later releases depend on `borrow-or-share`, whose licence MIT-0 is not on the list of SEC-16. | accepted |
