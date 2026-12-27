# Kuang

A personal agent for one owner, on your own server. You use it through a web chat and a terminal client, and it runs commands, edits files and reads the web with a model you choose. One binary is both the server and the client; the data is one SQLite file.

## Needs

- Linux 6.12 or later with Landlock switched on, x86_64 or aarch64. On an older kernel the chat and the web tools work, but commands and the file tools stay off unless `allow_weaker` is set.
- A model server that speaks the OpenAI or the Anthropic API.
- systemd for the service; a reverse proxy for https.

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
