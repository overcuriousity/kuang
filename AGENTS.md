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
- `cargo fmt --all --check`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo sqlx prepare` after changing a query; commit `.sqlx/`.
- `cargo deny check`

## Deviations

| Rule | Deviation | Why | Status |
|---|---|---|---|
| OPS-22 | The unit does not set `MemoryDenyWriteExecute`. | Programs the agent runs, such as Node, need writable and executable memory. | accepted |
| SEC-16 | `deny.toml` allows BSL-1.0 for the crate `xxhash-rust` only. | `matrix-sdk` depends on it, and the licence is permissive. | accepted |
