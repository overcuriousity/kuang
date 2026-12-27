# Changelog

All notable changes are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions are CalVer `YYYY.M.N`.

## [Unreleased]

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
