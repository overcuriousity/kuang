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
- `tests/` integration tests; run them as a normal user, not as root.

## Background work

A worker is a run in a hidden thread of its own; the tables `workflows`, `workers`, `worker_needs` and `tasks` say how runs belong together. `thread_settings` has what a thread sets for itself.

- Only the keeper (`src/background/keeper.rs`) calls `Store::settle` and `Store::fire_due`: it releases, skips and stops workers, gives chats their reports, and fires tasks. Only the runner (`src/engine/runner.rs`) calls `Engine::advance`.
- Each change of theirs is one transaction and finds out from the tables what is due, so that a kill at any moment neither loses nor repeats it. `tests/kill.rs` checks that.
- Clones of a `Store` share the nudge that wakes the keeper. Clone the one there is; what a second `Store::new` changes is only seen up to a minute later.
- What becomes due by itself needs its time in `Rounds::next_time`. Functions that depend on the time take `now`.
- `src/tools/consent.rs` says which changes of tasks need the owner's yes whatever the settings say. A new way to have a worker act again and again, or after `/new`, belongs there too. `worker_delegation` with `not_before` does not ask: it runs once, keeps the outside mark, ends with `/new`, and can do no more than a worker that starts at once.
- `prompts/` holds the prompts; the sentences around reports and results are in `src/engine/prompt.rs`. A change of the arguments of `task` or `worker_delegation` also concerns `prompts/translate_*.txt`, whose examples the tests carry out.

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
