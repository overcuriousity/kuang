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
- `tests/` integration tests; run them as a normal user, not as root.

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
