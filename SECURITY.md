# Security

Report vulnerabilities privately through GitHub: **Security → Report a vulnerability** on this repository. Do not open public issues for security problems.

Supported: the latest release.

## What the messengers protect, and what not

- **Who counts as you**: in Matrix, whoever can sign in to an account in `app.matrix.owners`; in Signal, whoever has the phone or a linked device of a person in `app.signal.owners`. They can do all that you can do in a chat, approvals included.
- **Before you have verified Kuang in Matrix**, every device of your account is answered. The administrator of the homeserver could add one.
- **After that**, a message of yours is answered only if it comes, encrypted, from a device that you have signed, and none at all if the keys of your account or of Kuang have changed. In rooms without encryption you are not answered any more, because whoever has your password or runs the homeserver can write as you there. This holds for each address in `app.matrix.owners` by itself, so verify Kuang from all of them. Guests are not verified.
- **Answers** in Matrix are encrypted to all devices of everybody in the room, also to those that you have not signed.
- **Who is in a room** is asked for before each message is sent. Whoever joins in the moment between can read that one message. Others in a room can read what is written there and send files, but only people in your lists are answered, and only with what a guest may do.
- **In Signal**, the key of a person is trusted when it is first seen. If it changes later, nothing is sent there until you confirm it, unless `trust_new_identities = "always"`. With that, whoever takes over a number in `app.signal.owners` is you.
- **Strangers** get no answer and start nothing, but `signal-cli` sends a delivery receipt to everybody, so they learn that the number is in use. Kuang declines their invitations in Matrix, which shows that it runs. `signal-cli` also downloads the files that they send, which Kuang deletes again.
- **A forwarded text** looks to Kuang like one that you have typed, because neither Signal nor Element marks it. The same holds for a voice message that is forwarded in Signal: what is said in it counts as your words. Do not forward to Kuang what you would not write to it.
- **On the server**, the keys and the session are in `matrix` and `signal` in the data directory, readable only by its user and not by commands. `signal-cli` runs outside of the sandbox, so keep it where commands cannot write. Without those of Matrix, Kuang makes new ones, and you have to verify it again. Messages and files are not encrypted there, and neither are backups.
