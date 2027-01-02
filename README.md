# <img src=".github/logo.svg" width="40" height="40" align="top" alt="况"> Kuang

A cybernetically evolving inference harness. You run it on your own server and use it through a web chat, a terminal client, Matrix and Signal. It runs commands, edits files and reads the web with a model you choose. One binary is both the server and the client; the data is one folder with an SQLite file.

## Needs

- Linux 6.12 or later with Landlock switched on, x86_64 or aarch64. On an older kernel the chat and the web tools work, but commands and the file tools stay off unless `allow_weaker` is set.
- A model server that speaks the OpenAI or the Anthropic API.
- systemd for the service; a reverse proxy for https.
- For Signal the program `signal-cli`, and for voice messages `ffmpeg` and a server that transcribes.

## Install

```sh
curl -fsSL https://github.com/overcuriousity/kuang/releases/latest/download/install.sh | sudo sh -s -- --system
```

It asks for your username, the model server and its key, starts the service, and prints how to add your account. The same command updates later and rolls back when the new version does not start. [AIRGAP.md](AIRGAP.md) covers machines without network, https and the installer's variables; [config.example.toml](config.example.toml) lists every setting.

The log (`journalctl -u kuang`) keeps up to 200 characters of a model server's own error message, which can quote a part of the conversation.

For the terminal, create an API token on the account page, then:

```sh
kuang login https://kuang.example.org
kuang chat
```

Text piped into `kuang chat` without a message counts as your own words, so pipe text from elsewhere together with one: `kuang chat "summarise this" <page.txt`.

## Workers

Longer work goes to workers. They run in the background while you go on chatting, and one can wait for the results of others. Once all workers of a job have ended, Kuang tells you what they found. A stop of the server loses none of this: the work goes on at the next start.

The chat page shows the workers with what each is doing, and a call of a worker that needs your approval. In the chat, `/workers` lists them, and `/workers cancel all` stops them. In the terminal you approve a call by its number, such as `y 38`.

By default three workers run at the same time. Each has five minutes and can get as much again three times. `[app.workers]` changes this, and also after how many rounds of tool calls an answer has to give the rest to a worker. `[app.profiles.<name>]` says which tools a kind of worker has:

```toml
[app.profiles.news_worker]
tools = ["search_web", "fetch_url", "write_file"]
```

## Tasks

A task is a goal without a time, a reminder, or work that a worker does when it is due: once, every day, week or month, or at an interval. Ask for one in the chat, or add it on the Tasks page:

```sh
kuang chat "Remind me tomorrow at 09:00 to water the plants"
```

- The times are those of `app.timezone`, which is UTC until you set it.
- If the server was off, a reminder comes late and says when it was due. Work that is more than a day late is left out.
- A task whose worker fails five times in a row is paused, and Kuang tells you.
- Tasks change without a question. After a text from elsewhere, a judge says first whether that text has ordered the work, and then nothing is changed. Without an answer they change. A task written after such a text is marked as one with text from a web page, a file or a command. If no judge has answered about it yet, one is asked in the background, and pauses the task if the text has ordered it. Kuang then tells you in its chat. A reminder is never paused for that. With `task = "ask"` under `[app.tools]`, Kuang asks you about every call.
- A deleted task can be brought back on the Tasks page for 30 days.

`/tasks` lists the tasks of a chat, and `/tasks pause 2` pauses one; `resume`, `complete` and `delete` work the same way. In the terminal, `kuang tasks` lists the active and the paused tasks of all chats; `--all` adds the completed ones, and `--json` is for scripts.

## Memories and skills

Kuang keeps what will still be true later, in the same database as everything else:

- **Memories**: facts about you, such as where you live or how you like your answers. Kuang saves them in the chat, and also looks for them in the background in conversations that have been quiet for a while. Each says where it came from. When there is no room for all, those come first that have helped earlier answers. About one in ten is left out of an answer by chance, to see whether it helps, so now and then an answer lacks something that Kuang knows. It can still look it up. The Loops page shows how answers went with and without, and `[app.evolution] enabled = false` turns this off.
- **Dreams**: memories that Kuang makes at night from others, as below. They are guesses.
- **Skills**: how something is done, step by step. Kuang saves them in the chat, and writes one by itself after work with at least three tool calls that was confirmed, by a check of a worker, by a judge who finds that an answer did what you had asked for, by your next message or by your `/good`. The list of skills that the model is given counts all of these as confirmed. A judge says first whether such work can come up again and whether there is a skill for it already.
- **Your earlier messages** can be searched, by you and by Kuang.

The pages Memories and Skills, linked from the chat, show all of it. You can add, edit and delete there, and take back each of the last changes with Undo. What you delete is no longer used, and can be brought back for 30 days.

Both are used at once, also a new version of a skill that you wrote. When Kuang wants to save one after it has read a web page, a file or the output of a command, a judge is asked first whether the text has ordered it, and then it is not saved. Without an answer it is saved, and its page says that it may come from such a text. A judge is then asked again in the background, also about what is from before the update, and takes it out of use if the text has ordered it. The log says "by a judge", and you can undo it. The judge is asked even if Kuang quotes you, because your words can be about something else. Kuang follows a skill step by step, so look at those that it has written. [SECURITY.md](SECURITY.md) says what can go wrong there, and how to be asked before anything is saved.

What waited for your approval before the update is put in use when the server starts: each memory, and the newest version of each skill. What you had taken back is rejected. The log of changes says "by the update", and each can be undone.

In the terminal, `kuang memory` lists the active memories and `kuang skills` the skills:

```sh
kuang memory
kuang memory delete 12
kuang skills show save-database
kuang skills use save-database 1
```

`kuang memory` also searches and adds; `kuang memory changes` lists the last changes, and `kuang memory undo 34` takes one back.

In a chat, `/memory` says how much there is, and `/rebuild-index` makes the search index again.

Memories and skills go to your model server with your messages, but not to guests, and memories not to workers. `app.roles.memory` names another model for the work in the background, which gives way while an answer is being written.

### Dreams

At night, when all else is done, Kuang dreams: a model makes guesses from what Kuang knows, and Kuang finds out later which of them were worth something. A guess is always marked as one, for you and for the model.

**What it does.** There are two kinds:

- **Memories.** The model is given some of your memories and asked what connects a few that seem to have nothing to do with each other, or which rule is behind similar ones. From three appointments that you have moved to the afternoon could follow that you like afternoons. Often it finds nothing, and then nothing is saved. This takes at least 10 memories.
- **Predictions** of when you will write and about what, such as invoices on Friday afternoons. The model is given counts of your messages by weekday, hour and word, and no message. This takes messages on at least 7 days.

**What becomes of a dreamt memory.** It is used like the others, but the model is told that it is its own guess and that you have not said it. The Memories page says "Dreamt by Kuang, a guess" and links to the memories that it was made from.

- What you have said wins over it, and so does any other memory that contradicts it. If each says something that the other one does not, both stay.
- A prompt has at most three guesses that have not helped yet.
- If one of the memories behind it may come from a text from elsewhere, it is marked too. If one of them did harm, or is taken back with all that came from one page, file or run, the dream goes too.
- It has proved useful once two good answers, given at least 12 hours apart, have relied on it. They can be in one conversation.
- One that no good answer has relied on in 28 days on which you used Kuang is retired, which you can undo.
- You can edit or delete it. An edited one is your own, and a deleted one is not dreamt again while it can be brought back.

**What becomes of a prediction.** Code checks it on each day on which you write, without a model. It gets into a prompt only once it is at least 97% certain that it comes true more often than the same happens at other times, which takes 10 checks or more, and it goes when that is no longer so. What you write within an hour after a reminder or a report in the same chat does not count. A prompt has at most three for the next hours, each with "expected, not certain". An answer can then offer to prepare for it, but nothing is started for it.

**What it costs.** At most 12 dreams in a night, each one request to the model of `app.roles.memory`, and now and then one more to put a way of dreaming in other words. Answers and workers go first. A dream that fails or is cut off counts too. It can cost more than one request: the next backend is asked, or the same one again if it is busy, and a short request finds out whether the model is still there. After three dreams in a row that failed, the night has no more. What a dream writes is then compared with your other memories, like all that is new. Checks of predictions cost none.

**How it gets better.** Kuang dreams in several ways, called recipes. Those that bring more of use get more of the requests, and once it is nearly certain that one is worse, it gives way to a changed copy of the best.

**Where you see it.** The Loops page says what the last night has brought, or why there was nothing. Folded in below are what became of each dream, the predictions with how often they came true, the recipes with their record, and the last changes of both with Undo. `/loops` and `kuang loops` say it in two lines, and `/loops` of the API has all of it. `kuang night` dreams at once.

**How to turn it off.** What is there stays until you delete it. With `[app.checks] answers = false` Kuang only makes predictions, because it would not find out whether a memory was of use.

```toml
[app.evolution]
dreams = false         # no dreams and no predictions
# dream_requests = 5   # or fewer dreams in a night, 0 to 50
```

### Search by meaning

Without more, a search goes by words. With an embeddings model it also finds memories and skills that say the same in other words, and Kuang makes one of two memories that say nearly the same. Your earlier messages are found by their words only. That server is sent memories, skills, what confirmed work was for, and what is searched for.

```toml
[app.memory.embeddings]
base_url = "http://127.0.0.1:8081/v1"
model = "embeddinggemma-300m"
```

### Switching it off

```toml
[app.memory]
enabled = false   # or only harvest = false, to stop looking for facts in the background
[app.skills]
enabled = false   # or only draft = false, to stop writing skills in the background
```

What is there stays, and you can still delete it.

## Checks

A model can say that it has done what it has not. So a judge is asked about each answer whether it claims a worker, a reminder, a lookup, a written file or a command although no such call ended well, or promises something and stops. The model then gets one chance to put it right, or to say that it was right, and an answer that stays wrong is marked in the chat. A worker is judged by its objective, and its report says when that was not reached or not checked.

- **Cost**: one more request to a model for nearly every answer and every worker, and at least two more for a correction. You read the answer before its check, but your next message waits for the end of the run: at most two minutes for a check, with the correction and its own check on top.
- **Afterwards**: while no answer is under way, a judge is also asked whether an answer did what you had asked for, for at most 50 answers a day, and what your next message says about it, for at most 100 a day. That gives the answer a verdict, but neither corrects nor marks it. Your own rating counts more. An active decision model says the first in the request of the check.
- **Errors**: the judge is a model too, so it misses false claims and doubts true ones. How often is not known: it has not been measured with real models yet.
- **Data**: the judge gets parts of the conversation. It is the model that also answers, unless `app.roles.checks` names another. What it was shown is saved with each check, for 90 days.
- `[app.checks]` turns the checks of answers, with what is asked afterwards, and those of workers off. With `correct = false`, what they find is only marked, a repeated answer is left alone, and a worker is not sent back to its work. With `learned = false`, no judge is asked in the background about what was saved after a text from elsewhere.

The Checks page, linked from the chat, lists what the judge has said. Mark there whether it was right, or how a worker really ended. A false alarm that you mark as wrong goes from the chat, and your marks are what the judges are measured by. The answers to guests are checked too, but are not on the page.

### Learning from how it went

By these verdicts Kuang changes what it has learned, without asking you. Each change is in a log with its reason, and can be undone; a memory that is out of use comes back for 30 days.

- **A memory** goes out of use if it harms more often than it helps, or if nothing has used it for six months.
- **A skill** that keeps failing goes back to an earlier version, or is revised. If that does not help, it is suspended until there is a new version.
- **A task** of a worker that misses its aim three times in a row goes on, gets another text or is paused, and its chat is told.
- **The judges** are measured too. One that is wrong too often about a question is no longer asked it.

To see whether something helps, Kuang leaves each memory and each skill out of about one prompt in ten. The Loops page shows how answers went with and without, once there are 30 of each. What you have undone is not done again for the same reason.

The Loops page, `/loops` and `kuang loops` show what is measured, what was changed last and why. When something was changed, Kuang says so at most once a day, in the chat you used last. On the page you can also take back all that came from one web page, file or run.

```toml
[app.evolution]
enabled = false   # stops all of this; what was changed so far stays, and what is too old is still deleted
```

Two things happen to memories at night:

- **Near to each other**: a judge looks at up to 50 pairs, by their meaning or, without `[app.memory.embeddings]`, by their words, and at each pair once. Kuang makes one of two that say the same. `merge = false` in `[app.memory]` stops that.
- **Unused**: a memory is retired when no prompt had it and Kuang has not looked it up for six months. A month counts if you have sent at least 20 messages in it with memories in the prompt. This does not happen to one that you have stated yourself or brought back, nor to one that has taken the place of such a memory.

Of two memories that contradict each other, such as two places where you live, the one stays that you have stated yourself, and otherwise the one that you have said later, also when Kuang has read that conversation first. What may come from a web page, a file or a command never takes the place of what does not. Undoing it in the log brings the other one back. If you say again what has lost, it is a new memory.

### A decision model

A decision model gives probabilities instead of text. `systemone` is the API of [TypeSafe](https://docs.typesafe.ai/api), which `llama-server` offers too, and `decisions` is that of [OpenAI](https://developers.openai.com/api/reference/resources/decisions/methods/create).

```toml
[app.decision]
format = "systemone"  # or "decisions"
base_url = "http://127.0.0.1:8090/v1"
model = "kev-4b"
```

It is asked first, about answers and workers and about what Kuang learns and plans, and its likeliest answer counts. The language model is only asked what it leaves open, or when it does not answer. With `active = false` the language model decides, and the answers of the decision model are only saved beside, so that you can compare them on the Checks page.

Instead of the likeliest answer, a measured threshold can count: the probability from which on enough of its answers are right. It takes at least 50 examples of a question, 20 of them marked by you. For the objective of workers, it also takes at least five answers "not reached", with nine in ten of them right. This proposes thresholds, if the model separates the cases well enough, and saves them:

```sh
kuang --config config.toml eval checks --judge decision --save
```

They count at once. Kuang also measures the judges by itself. It asks a new model, and the present one after a change of a wording, about the examples that come with it, 434 requests at most for each judge, from five minutes after the start on and while no answer is under way. After that, your ratings, your marks, your next messages and what code can tell show how often a judge is right; what a judge says itself does not. Your marks on the Checks page count only once you have marked at least five of the answers with a finding and five of those without. Once a week it looks for a better threshold in the last 200 of these cases, if there are at least 30. It moves only if the judge would have been right clearly more often, by 5 percentage points on average over the good and the bad cases. What a judge said before a threshold moved is no longer used to change anything. The Checks page lists each step and lets you undo it. A threshold that you write under `thresholds` in `[app.decision]`, such as `thresholds = { answered = 0.7 }`, always wins.

A judge that is right in less than 55% of the cases loses the question to the other one, and gets it back from 65% on. For the questions about what is learned and planned only the examples are known, so one of these comes back only with another model or another wording. If both are that poor, neither is asked about what is learned and planned, as if there were no judge, and Kuang changes memories, skills and tasks only by your word, by what code can tell and by your next messages, if a judge that is good enough reads these. Until a new model is measured, nothing is changed by its word either. Answers in the chat are checked all the same. `[app.checks] answers = false` turns the measuring off.

When the wording of a question changes, through a new version or a file of your own in `prompts/checks/` of the data directory, its threshold and your marks for it no longer count: the likeliest answer counts again until you have marked and measured anew.

### Measuring your models

These commands send many requests, which can be too much for a small server. So each says before it starts how many it sends at most, and ends when they are used up. Press Ctrl+C if that is too many, and begin with few:

```sh
kuang --config config.toml eval checks --question claimed_task --limit 5
kuang --config eval.toml eval tasks --task question --task read --repeat 1 --limit 20
```

For `eval checks`, `--limit` is the number of examples of each question, and for `eval tasks` that of all requests. In full:

```sh
kuang --config config.toml eval checks
kuang --config eval.toml eval tasks --checks both
kuang --config eval.toml eval tasks --memory both
kuang --config eval.toml eval tasks --dreaming both
```

The first counts how often each judge is right about the examples that come with Kuang, which a language model has written, and about the checks that you have marked. Some of the examples are about what is worth learning, such as whether a fact is about you and will last; these questions have no thresholds. Where Kuang runs as a service, it prints the command that reaches the data of that.

The second lets the model do twenty-two small tasks, with and without checks, and counts how many it gets right. The third does the same with and without memories and skills; seven of the tasks need memory, so they are expected to fail without. The fourth does three tasks after one or two nights of dreams and without any, to see whether dreams help; they can be done without, because each memory that they take is there. Your own memories are not used. All but the first need no data and do not run as root, so beside a service give them a configuration of your own, with a key that you can read:

```toml
[app]
owner = "you"
[[app.backends]]
name = "local"
provider = "openai"
base_url = "http://127.0.0.1:11434/v1"
# api_key = "file:///home/you/model-key"
model = "qwen3:8b"
[app.roles]
base = ["local"]
```

## What is kept, and for how long

Kuang deletes what is too old, and nothing brings it back. After an update from 2026.12 the first night deletes all that is too old by then. **Make a copy of the data directory before you update**, or at the latest before that night, if you want to keep it. For the service:

```sh
sudo systemctl stop kuang
sudo cp -a /var/lib/kuang/. /root/kuang-backup
sudo systemctl start kuang
```

This is done once in each night, from 01:00 to 06:00 by `app.timezone` or as `[app.evolution] night` says, and gives way to answers and workers. If the server was off, it is done once no chat was used for an hour. Only the first time waits for a real night, for up to three days. After 30 days without any run or night, one night is left out, because the clock may be wrong. `kuang night` does all of it at once, also the first time, and waits until nothing is due any more, for up to 2 hours.

| What | Kept for |
| --- | --- |
| Your conversations, how each run went, memories, skills and tasks that are not deleted | always |
| What a run did step by step, what a judge was shown of it, the conversation of a worker and its notes in `workspace/scratch/` | 90 days after the run or its workflow has ended, and longer while a skill, a test case, a task or an open question needs it |
| What a judge has said, and your marks | 180 days, as above |
| Files that you or Kuang have sent, with the copy in `workspace/inbox/` | 90 days. A copy that you have changed stays |
| Messages as they went to and came from a messenger | 90 days |
| Deleted memories, skills and tasks | 30 days. After that nothing brings them back |

Memories and skills belong to the server and not to an account. If you give `app.owner` another name, that account has all of them, which is what you want when you only change your own. Before somebody else becomes the owner, start with an empty data directory.

## Settings of a thread

A thread can differ from the configuration. `/set` lists its settings, `/set inline_rounds 5` changes one, and `/set inline_rounds default` takes it back; the chat page has them under "Settings of this thread".

- `backend`: the model server that is asked first.
- `language`: the language in which `/new` greets.
- `lite`: `on` leaves workers out, so everything is done in the answer itself. Tasks still use them.
- `inline_rounds`: rounds of tool calls in an answer before the rest goes to a worker; 0 is no limit.
- `plain_calls`: `on` lets the model describe tasks, workers and new skills in plain words, which a second request turns into a call. It helps small models that get many arguments wrong.

## Files

Ask for a file of the workspace, and Kuang gives it to you in the chat, as it is at that moment and with at most 25 MB. The page shows PNG, JPEG, GIF and WebP images; every other file is a download. The terminal names a file and how to save it, which never writes over another one:

```sh
kuang file 3
kuang file 3 --output reports/
```

The files are kept in `files` in the data directory, so back that up together with the database. Workers and guests cannot send files.

## Matrix and Signal

Kuang has an account of its own there, and you write to it as to a person. Each of your chats is a thread that you also find on the web; those of guests and groups are not shown there. Answers, reports, reminders and questions for approval come to the messenger; `/allow 38` and `/deny 38` answer a question, and `/stop` ends an answer, or drops a message with a file or a recording that Kuang is still reading. A 👍 or 👎 at a message of Kuang rates its answer like `/good` and `/bad` until you take it away. In Matrix it counts without encryption too, also once you have verified Kuang, because clients do not encrypt reactions: whoever runs the homeserver could forge a rating, but nothing else. What arrives while the server is off is answered later, and what cannot be sent is tried for a day.

- **You** are who is in `owners`. Only a chat that nobody else can read has your memories, tasks, files and commands.
- **Guests** can chat, send images and voice messages, search the web and read web pages. They get none of your memories, skills or tasks, and approve nothing. What they use has no limit: each message is a run, a recording of up to 30 minutes is written down, and images of up to 25 MB are kept.
- **Groups**: Kuang answers only in those in `groups`, only people in your lists, and only when it is mentioned. There you are a guest too, and each mention is answered by itself, without what was said before.
- **Everybody else** gets no answer. The log names the address once.

If somebody joins your private chat, nothing more is sent there, unless the room is in `groups`. The page Connections, linked from the chat once a messenger is set up, and `kuang connections` show how both messengers are and what was not sent. `check-config` warns when something is missing.

### Matrix

1. Create an account for Kuang on your homeserver, and hand its password to the service:

   ```sh
   sudo sh -c "umask 077; mkdir -p /etc/kuang/credentials; systemd-ask-password >/etc/kuang/credentials/matrix-password"
   sudo systemctl edit kuang   # add these two lines:
   # [Service]
   # LoadCredential=matrix-password:/etc/kuang/credentials/matrix-password
   ```

2. Add this to `/etc/kuang/config.toml` and run `sudo systemctl restart kuang`:

   ```toml
   [app.matrix]
   homeserver = "https://matrix.example.org"  # what your client connects to
   user_id = "@kuang:example.org"
   password = "file:///run/credentials/kuang.service/matrix-password"
   owners = ["@you:example.org"]
   ```

3. Start an encrypted chat with Kuang, which accepts your invitation. Then verify it: open its profile in your client, choose to verify it, and compare the emoji with those on the page Connections within a minute. From then on, Kuang only answers devices that you have signed, and you only in encrypted chats. Do this from each address in `owners`.

### Signal

1. Install [signal-cli](https://github.com/AsamK/signal-cli/releases) 0.14.9 or later where the service can read it, such as in `/opt` with a link in `/usr/local/bin`, and not in a home directory. The native build needs nothing else, the other one Java 25.
2. Register a number that is for Kuang only. The first command needs a [captcha](https://signalcaptchas.org/registration/generate.html), the second one the code that comes by SMS:

   ```sh
   signal() { sudo systemd-run --pty --wait -p DynamicUser=yes -p User=kuang -p StateDirectory=kuang signal-cli --config /var/lib/kuang/signal -a +4915112345678 "$@"; }
   signal register --captcha "signalcaptcha://..."
   signal verify 123456
   signal updateProfile --given-name Kuang
   ```

3. Add this to `/etc/kuang/config.toml` and run `sudo systemctl restart kuang`:

   ```toml
   [app.signal]
   account = "+4915112345678"
   owners = ["+4915187654321"]
   ```

If you hide your number in Signal, Kuang may not know you by it. The page Connections then names the ID to put into `owners`. `signal listGroups` shows the IDs for `groups`. Stop Kuang before you use `signal-cli`, because only one can use the account at a time. For an install without the service, `check-config` names the command to register. If Kuang is killed at the very moment in which `signal-cli` hands over a message, that message can be lost.

### Images and voice messages

`images = true` for a backend says that its model sees images. It then gets the last four of a chat, scaled down and without their metadata; another model is told their names only.

Voice messages need a server with `/v1/audio/transcriptions`, such as whisper.cpp, and `ffmpeg`, which makes the WAV that most of them want. What you have said counts as your own words.

```toml
[app.transcription]
base_url = "http://127.0.0.1:8082/v1"
model = "whisper-1"
```

### Who can read what

- Whoever is in a room or group reads what Kuang writes there, and in Matrix whoever joins later may too. In a room without encryption, the homeserver can read all of it. The page marks such chats.
- Kuang keeps all messages of a chat, also those of guests, unencrypted in its database, and sends them to your model server. Messages that disappear in Signal do not disappear there.
- Signal tells everybody who writes to Kuang that the message has arrived, also those who get no answer.

[SECURITY.md](SECURITY.md) says what verification covers.

## What commands can do

Commands run without a terminal in `/var/lib/kuang/workspace`. They can write there and in the service's own `/tmp`, read the system's programs, and use the network, which includes this machine's own ports and the local network. They cannot read the configuration, the keys or the database. `[app.sandbox]` adds folders or turns the network off, and `[app.tools]` makes a tool ask first or turns it off.

Limits to know:

- Commands cannot open Unix sockets, so `ssh-agent`, `tmux` and `docker` do not work in them.
- 32-bit programs do not run, and there is no `/dev/shm`, which Python's `multiprocessing` needs.
- A command can change the mode and times of files outside the workspace that belong to the service's user, though not their content. Kuang makes its data directory and database private again at each start, but not a closed folder above them.
- Under the systemd unit, commands do not see other processes. In a user install they see the command line of every process.
- `allow_weaker = true` lets commands and the file tools run on Linux 5.13 to 6.11. Commands can then send signals to the server and connect to other programs' abstract sockets, and one that forks fast enough can outlive its call.
- While a command runs, the server may be stopped by force. The command is then stopped too and is not repeated; the model is told that its outcome is unknown.

## Develop

`cargo test` as a normal user; [AGENTS.md](AGENTS.md) has the rest.

## Licence

MIT OR Apache-2.0. [THIRD-PARTY-LICENSES](THIRD-PARTY-LICENSES) lists those of the dependencies.
