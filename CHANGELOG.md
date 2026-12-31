# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

### Added

- Workers do longer work in the background, also several that wait for each other, and Kuang reports once all have ended. `[app.workers]` sets their time and number, `[app.profiles.<name>]` their tools.
- Tasks: goals, reminders, and work that a worker does once, daily, weekly, monthly or at an interval. Their times follow `app.timezone`.
- Pages for tasks and for each workflow. The chat page shows its workers and their calls that wait for approval, and marks threads with something new.
- A deleted task can be brought back at once with Undo, and for 30 days from the Tasks page.
- `kuang tasks` lists the tasks of all threads.
- Commands in a conversation: `/tasks`, `/workers`, `/set` and `/restart`. `/restart` needs the systemd service and systemd 248 or later.
- `/stop` ends the answer that is under way. `/allow 38` and `/deny 38` answer a call that waits for the owner, by its number.
- Settings for each thread: model server, language, without workers, rounds of tool calls in an answer, and calls in plain words.
- Tasks change without a question, also when a worker or a report asks for it. After text from elsewhere, a judge says first whether the text has ordered the work of a worker, and then nothing is changed. With `task = "ask"` in `[app.tools]` you are asked about every call and told what it does. If the task has changed by the time you say yes, you are asked again.
- What waits for your approval from before the update is put in use at the first start: each memory, and the newest version of each skill. What you had approved and taken back again is rejected. The log of changes names the update, and each can be undone. A change of a task that waits for your yes goes on then, unless you have set `task = "ask"`.
- Tasks written after reading text from elsewhere are marked on the Tasks page, in `/tasks` and in `kuang tasks`.
- `[app.plain_calls]` lets small models describe tasks, workers and new skills in plain words. `app.roles.translation` names the model that turns them into calls.
- The API has routes for tasks, workers, workflows, the runs and the settings of a thread.
- Checks: after an answer, a judge is asked whether it claims what did not happen, and after a worker, whether it reached its objective. The model is corrected once, and an answer that stays wrong is marked in the chat. `[app.checks]` turns them off, or with `correct = false` only the corrections, and `app.roles.checks` names another judge.
- Kuang finds out how its answers went: a judge is asked whether an answer did what you had asked for, and what your next message says about it. This happens in the background, for at most 50 answers and 100 next messages a day, and changes no answer. The page of a run and the API say what came of it and whose word it is. `[app.checks] answers = false` turns it off.
- Kuang finds out which memories help: once it is known how an answer went, a judge is asked in the background which of the memories it relied on and which misled it, for at most 50 answers a day. Memories that have helped come before others in the prompt when there is no room for all. To see whether they help at all, about one in ten memories and skills is left out of an answer by chance, once it was in ten prompts, and in about one of twenty answers all that come from the same source. Kuang is told in each answer that there can be more memories and skills than it sees, and can look them up. What you have just said is never left out.
- Kuang takes a memory out of use by itself when answers that relied on it kept going wrong, also one that you have stated. It does so only after four such answers and when it is nearly certain. The Memories page says that it was retired, and you can undo that; the same answers then do not count again. With an active decision model it also saves less from where such memories come: from finished conversations, or from chats and workers after text from elsewhere. It takes such a step at most once a week for each source, and the Memories page lets you undo it.
- When a task of a worker misses its aim three times in a row, a judge says whether it goes on, gets another text or is paused. Without a usable answer it is paused, and also when two other texts have not helped; a model that is away is waited for. A text that the task had before never comes back. The model of `app.roles.memory` writes the new text; when the task runs and its number stay. The chat of the task is told. The Tasks page lists these changes, and the pauses after text from elsewhere, and each can be undone there or with `kuang memory undo`.
- When a skill keeps failing, Kuang acts by itself. For each failed run a judge says first whether the skill was the reason. After five failures or more, and when it is nearly certain, an earlier version that did better is used again, or else the model of `app.roles.memory` revises the skill, also one that you have written; your version stays among the others. After two revisions that did not help, the skill is suspended until newly confirmed work gives it another version, or you do. Its page and `kuang skills show` say why, and each step can be undone.
- A Checks page, where you see what the judges have said and mark whether they were right. The API has `/checks` for it.
- `[app.decision]` adds a decision model, which is asked before the language model, in the checks and about what Kuang learns and plans. Its likeliest answer counts, or a measured threshold. With `active = false` it only answers beside the language model.
- Kuang measures its judges by itself. It asks a new model about the examples that come with it, at most 412 requests that give way to answers, and then learns from your ratings, marks and next messages how often each judge is right. A threshold of the decision model moves at most once a week, and only if another one would have been right more often; the Checks page lists that and lets you undo it; one under `thresholds` in `[app.decision]` wins. A judge that is wrong too often about a question loses it to the other one until it is better, and if both are, nothing that Kuang has learned is changed by their word.
- `kuang eval checks` measures the judges and proposes thresholds. `kuang eval tasks` lets a model do nineteen small tasks and counts how many it gets right, with checks and without, and with `--memory both` also with memories and skills and without.
- Tool calls that are written in the form of the Qwen coder models are read.
- Kuang remembers facts about you. The tool `append_memory` saves them, and each answer is given up to `shown` of them, chosen by your message. After text from elsewhere, a judge says first whether the text has ordered it, and then it is not saved. Without an answer it is saved with a mark, and what is written in a chat that is given it has the mark too. A chat waits 15 seconds for the judge at most in each answer. `app.roles.checks` names the judge. `[app.memory] enabled = false` turns this off.
- What was saved after text from elsewhere and has no answer of a judge yet, also from before the update, is judged in the background: memories, skills and tasks, with one request each. What the text has ordered is taken out of use, which can be undone. A task of a worker is paused, and its chat is told. A reminder stays as it is. Without an answer it is asked again after ever longer pauses. `[app.checks] learned = false` turns this off.
- The tool `recall` looks through memories and all your earlier messages, so Kuang finds again what a summary or `/new` has taken out of view. Workers and guests do not have it.
- Kuang reads finished conversations of yours in the background and saves lasting facts from them, each with your words or the conversation that it comes from. A judge leaves out what is not about you or will not last. It leaves out attachments and answers that may follow text from elsewhere. It gives way while an answer is being written, for an hour at most. After the update it reads all earlier conversations, which can take many requests to the model. `app.roles.memory` names another model for it, and `[app.memory] harvest = false` turns it off.
- Of two memories that say nearly the same, Kuang makes one in the background, if `[app.memory.embeddings]` is set and a judge says that one is enough. That is so for what you have said yourself too. Both originals are kept, and each merge can be undone. It asks the decision model and the model of `app.roles.memory`, and `[app.memory] merge = false` turns it off.
- `[app.memory.embeddings]` names an embeddings model, with which memories and skills are also found by their meaning. It is sent memories, skills, what confirmed work was for and what is searched for. Without it, or when it fails, words alone are searched.
- Kuang saves how something is done as a skill, with the tool `skill`, and reads it before it does the same again. A skill keeps all its versions, and the list in the prompt says how often work with it was confirmed. Every version is used at once, also in place of one of yours, and can be undone. After text from elsewhere, a judge says first whether the text has ordered it, as for memories, and a chat that is given a skill with the mark has the mark too. Workers with the profiles `file_worker`, `full_worker` and `orchestrator` have the tool too; if you have set the tools of a profile yourself, add `skill` there. `[app.skills] enabled = false` turns this off.
- Kuang writes skills by itself. When work with at least three tool calls was confirmed, by a check of a worker, by a judge who finds that an answer did what you had asked for, by your next message or by your `/good`, a judge says in the background whether such work can come up again and whether there is no skill for it yet. Then the model of `app.roles.memory` writes one from its steps, at most 20 a day, which is used at once. At most 100 pieces of work a day are put to the judge. Each piece of work is used once, and also those of the last 90 days before the update. What is like work that was used in the last 90 days, or was done with a skill, is left out. Work that did not seem to come up again is judged once more when it does. A skill that you have deleted and a text that you have rejected do not come back. A name or a path from this work can end up in a skill, although the model is told to leave them out. `[app.skills] draft = false` turns this off.
- A Memories page: a search through memories and earlier messages, and memories to add, edit and delete. Each says where it came from, with your words or the conversation in which it was found. The last changes can be undone there, also a merge, and say what may come from a web page, a file or a command.
- A Skills page, and one for each skill with its versions, the runs that a draft was made of, and the runs that have read it.
- `kuang memory` lists the active memories. It also searches, adds and deletes, and `kuang memory changes` and `kuang memory undo` take back what was changed. `kuang skills` lists and shows skills and puts another version in use.
- The API has routes for memories, skills, their changes and the search, and `kuang status` and the status in the API say how many memories and skills there are.
- The page of a run lists the memories and skills that it was given.
- The tool `send_file` gives you a file from the workspace, of up to 25 MB, in your own conversations. The chat page shows images and offers every other file as a download, `kuang chat` names each file and `kuang file` saves it. The API has `/files/{id}`, and a run lists its `files`. They are kept in `files` in the data directory, so include that in your backups. `send_file = "ask"` under `[app.tools]` asks you before each one.
- A check asks whether an answer claims to have sent a file that was not sent.
- `/memory` says how many memories and skills there are and whether search by meaning works, and `/rebuild-index` makes the search index again. After the update, earlier messages are indexed in the background.
- Matrix: write to Kuang from any client, with encryption, in direct chats and in the rooms that you list. Kuang signs in with an account of its own, sets up cross-signing and a backup of its keys, and accepts invitations of people in your lists. `[app.matrix]` sets it up.
- Signal, the same way, through the program `signal-cli` 0.14.9 or later, which you install yourself. `[app.signal]` sets it up.
- In both, a chat that only you can read is as good as the web. Guests and groups get the chat, web search and web pages, and nobody else gets an answer. What has arrived is not lost when the server stops, and what cannot be sent is tried again for a day.
- Verification of Kuang in Matrix by emoji. After it, Kuang answers you only in encrypted chats, and only on devices that you have signed.
- A Connections page, and `kuang connections`: how the messengers are, their chats, the verification, and what was not sent, to send again or discard. The API has `/connections`. `/status`, `kuang status` and the status in the API have a line for each messenger that is set up.
- Images from Matrix and Signal are shown to the model, if `images = true` is set for its backend. Other files are put into `inbox` in the workspace.
- A 👍 or 👎 of yours at a message of Kuang in Matrix or Signal rates its answer like `/good` and `/bad`, and taking it away takes the rating back, so that an earlier `/good` or `/bad` counts again. In Matrix it counts without encryption too, also once you have verified Kuang, so the homeserver could forge a rating, but nothing else.
- Voice messages from Matrix and Signal are transcribed by the server in `[app.transcription]`. `ffmpeg` makes a WAV of them first if it is installed.
- `check-config` warns when `signal-cli`, its account, `ffmpeg` or the homeserver is missing.
- The logo 况: in the top bar, as the icon of the browser tab and of a bookmark on the home screen, and in the terminal client.

### Changed

- Nothing that Kuang learns or plans waits for your approval any more, and what stands in for you is a judge. Pages, terminal and API have nothing left to approve or reject there; the removed routes answer 404. With `append_memory`, `skill` or `task` set to `"ask"` in `[app.tools]` you are asked about each call, and no judge is asked about what you say yes to. [SECURITY.md](SECURITY.md) says what a text from elsewhere can do now.
- `active` under `[app.decision]` is `true` by default. A decision model that you have set up without it decides from now on; `active = false` only compares.
- After three rounds of tool calls, an answer in the owner's threads gives the rest to a worker. `inline_rounds = 0` under `[app.workers]` keeps it as it was.
- `kuang chat` shows reports, reminders and questions while it waits at the prompt. A question there is answered with the number of the call, such as `y 38`, and so is one about an earlier message that comes up while you wait for an answer.
- If you have your own `prompts/base.txt` in the data directory, take over the sections `tasks`, `delegation`, `system events`, `memory` and `skills` from the new one, or the model does not know how to use tasks, workers, memories and skills. Kuang names those that are missing in its log when it starts.
- If you have your own `prompts/merge.txt`, `prompts/draft.txt` or `prompts/harvest.txt` in the data directory, take over the new ones. The old ones still work, but ask the model for the old form of an answer.
- A tool call that the model quotes in inline backticks, or inside a call in a form that Kuang does not read, is text and does not run.
- Answers and workers cost one more request to a model each, because of the checks. A run ends only after its check, so `kuang chat` returns later.
- The report of a worker says whether its objective was reached. If you have your own `prompts/base.txt` or `prompts/worker.txt`, take over what is new, which the log does not name. In `base.txt`, under "system events": the lines `NOT CHECKED`, `NOT CONFIRMED`, `BLOCKED` and `CANCELLED`, the exception for `[NO_ACTION]`, and the sentence about the report of a workflow. In `worker.txt`: the line about a result that does not reach the objective yet, the one about results of other workers that begin with such a line, and the section `skills`.
- A call that has ended well twice with the same result is refused the third time, and an answer that repeats an earlier one although something else was asked is corrected, unless you asked to have it again.
- If something goes wrong after a correction, the run counts as done with its first answer. If the model may have done something by then, the run has failed, and says why.
- A tool call that stands in full in a text from elsewhere does not run when the model repeats it, also if its characters are written in another way there.
- The binary is larger, because it has Matrix in it. A build with `--no-default-features` leaves it out.
- The systemd unit gives a stop 60 seconds.
- `/new` also ends the workers of the conversation before.
- The first start after the update takes a while on a large database, because it rewrites the tables of runs and messages.

## [2026.12.0] - 2026-12-27

### Added

- Server with sign-in, account page with API tokens, `check-config`, `user add` and `user set-password`.
- Sandbox for commands and file access. Its settings are under `[app.sandbox]`, and `check-config` checks them.
- Tools for commands, files, web search and web pages. Search is off until `[app.search]` is set, and private networks are refused unless `[app.fetch]` lists them, and always for guests.
- Messages of one thread are answered in order, and different threads at the same time. A stopped server goes on with them at its next start.
- Long conversations are summarised before they no longer fit the model. The original messages are kept in the database.
- Commands in a conversation: `/new`, `/compact`, `/status`, `/good`, `/bad` and `/commands`.
- Only the owner's conversations can use commands and files. Other users can search the web and read web pages.
- A second server on the same data directory does not start.
- With `auto_provision` on, the server does not start before the account named in `app.owner` exists.
- A JSON API under `/api/v1` for API tokens and sessions, described at `/api/v1/openapi.json`. It takes 120 requests a minute from one address, and a user may have 16 event streams open.
- Web chat: threads, replies as they are written, approval of calls, a page for each run with its steps, and a status line. Reading and sending also work without JavaScript.
- Terminal client in the same binary: `kuang login`, `kuang logout`, `kuang chat` and `kuang status`. It needs no configuration file, only an API token from the account page.
- Installer for systemd: first install, update and rollback, also without network. It asks for the owner and the model server, and keeps the key as a credential.
- `kuang user` names the data directory it changed, and refuses to start a second database beside that of the service.
- Commands and the file tools are offered only where the kernel can confine them.
