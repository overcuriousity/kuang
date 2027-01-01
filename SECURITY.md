# Security

Report vulnerabilities privately through GitHub: **Security → Report a vulnerability** on this repository. Do not open public issues for security problems.

Supported: the latest release.

## What a text that Kuang reads can do

Kuang saves memories, skills and tasks without asking you. So a web page, a file or the output of a command can lead to one that lasts: a memory that every later chat is given, a skill that Kuang follows, or a task whose worker acts again and again.

- **What stands against it**: a model is asked whether the text has ordered what is to be saved, and then it is not saved. That model can err, and a text can be written to deceive it. A chat waits 15 seconds for it at most, for all that is saved in one answer. If it has not answered by then, or no text from outside is left in view to show it, what is to be saved is saved with a mark.
- **It is asked again in the background** about each memory, skill and active task that has the mark and no answer yet, also those from before the update. If it says yes then, a memory or a skill is taken out of use, which only the log says. A task of a worker is paused, and Kuang tells you so in the chat of the task. A reminder stays as it is, with its mark. Until there is an answer all of them stay in use. Without one, it is asked again after a day, then after two, four and so on, ten times at most.
- **It does not see everything then**: of the texts that Kuang had read, some or all may be gone. If a conversation had several and one is left, the model can say no without having seen the one that gave the order, and its no counts. If none is left, it has only the entry itself to go by. `learned = false` under `[app.checks]` turns the questions in the background off.
- **An error of it lasts**: once it has said no about a memory, a skill or a task, chats that are given that no longer count as having read a text from elsewhere, and what they save is not judged because of it. The same holds for what you approve, edit or bring back after such a yes, and for a task once you give it another text of what is to be done. So read all of it when you do. A new name of a task alone does not count.
- **How to see it**: the pages Memories, Skills and Tasks mark what was written after such a text, and link the run that added it. The log of changes on the first two does so too.
- **How to take it back**: Undo in that log, or `kuang memory undo`. Delete a task, or change it. If the model was wrong to reject something, Undo brings it back, and a paused task can be resumed on the page Tasks or with `/tasks resume`. If Kuang resumes it in a chat because you ask it to, the task keeps its mark. What was done with it meanwhile stays done.
- **How to be asked first**:

  ```toml
  [app.tools]
  append_memory = "ask"
  skill = "ask"  # also before one is read
  task = "ask"
  ```

  This is about calls in chats and of workers, which then wait for you. No model judges what you say yes to. Kuang also writes skills by itself, from confirmed work that can have read such a text: `draft = false` under `[app.skills]` turns that off. When it looks for facts in earlier conversations, it leaves out pages, attachments and answers that may follow them.

## What the messengers protect, and what not

- **Who counts as you**: in Matrix, whoever can sign in to an account in `app.matrix.owners`; in Signal, whoever has the phone or a linked device of a person in `app.signal.owners`. They can do all that you can do in a chat, approvals included.
- **Before you have verified Kuang in Matrix**, every device of your account is answered. The administrator of the homeserver could add one.
- **After that**, a message of yours is answered only if it comes, encrypted, from a device that you have signed, and none at all if the keys of your account or of Kuang have changed. In rooms without encryption you are not answered any more, because whoever has your password or runs the homeserver can write as you there. This holds for each address in `app.matrix.owners` by itself, so verify Kuang from all of them. Guests are not verified.
- **Your 👍 and 👎 in Matrix** are the exception: they count without encryption too, also after the verification, because clients do not encrypt reactions. So whoever runs the homeserver could forge a rating of an answer, or take one away, and nothing more. Ratings decide from which work Kuang writes skills.
- **Answers** in Matrix are encrypted to all devices of everybody in the room, also to those that you have not signed.
- **Who is in a room** is asked for before each message is sent. Whoever joins in the moment between can read that one message. Others in a room can read what is written there and send files, but only people in your lists are answered, and only with what a guest may do.
- **In Signal**, the key of a person is trusted when it is first seen. If it changes later, nothing is sent there until you confirm it, unless `trust_new_identities = "always"`. With that, whoever takes over a number in `app.signal.owners` is you.
- **Strangers** get no answer and start nothing, but `signal-cli` sends a delivery receipt to everybody, so they learn that the number is in use. Kuang declines their invitations in Matrix, which shows that it runs. `signal-cli` also downloads the files that they send, which Kuang deletes again.
- **A forwarded text** looks to Kuang like one that you have typed, because neither Signal nor Element marks it. The same holds for a voice message that is forwarded in Signal: what is said in it counts as your words. Do not forward to Kuang what you would not write to it.
- **On the server**, the keys and the session are in `matrix` and `signal` in the data directory, readable only by its user and not by commands. `signal-cli` runs outside of the sandbox, so keep it where commands cannot write. Without those of Matrix, Kuang makes new ones, and you have to verify it again. Messages and files are not encrypted there, and neither are backups.
