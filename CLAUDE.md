# CLAUDE.md

hatel is a local telemetry ledger with Claude Code and Codex adapters; `README.en.md` (en) and `README.md`
(ko) describe the product. An invariant is documented beside the code that holds it: module docs,
item comments and `crates/core/core.toml`. This file holds what is decided before that code is open.

## Verify

CI denies warnings, so run its gates the same way:

```sh
RUSTFLAGS="-D warnings" cargo test --workspace --locked
RUSTFLAGS="-D warnings" cargo clippy --all-targets --all-features --workspace --locked -- -D warnings
cargo fmt --all --check
cargo audit   # after a dependency update; no CI job runs it
```

- Run a development build of `hatel` against its own `HATEL_CONFIG` and `HATEL_STATE_DIR`. By
  default it opens the user's configuration and ledger, and no command deletes a record.
- `workspace.package.rust-version` is the oldest Rust a source build accepts, and `ci.yml` checks
  it. Raise it only as a deliberate compatibility change.

## Cannot be undone once released

Installed ledgers belong to users, and no test catches the first two.

- Only SQLite opens the ledger's files. Closing any other descriptor on them releases the process's
  POSIX locks while its connections are still open, and concurrent writers can then corrupt it.
- A state writer creates its directory through `config::create_state_dir`. The state holds
  repository paths and session costs, and any writer can be the first to create it.
- Egress fails closed: a batch or record whose attribution a destination's filter cannot confirm is
  not sent. Every configuration, schema and MCP argument struct carries
  `#[serde(deny_unknown_fields)]`, since a misspelled filter key would otherwise send what it was
  written to hold back.
- Pushing a `v*` tag publishes a release.

## Design

- `crates/hook` and `crates/core` take no async runtime or HTTP stack: the hook is spawned on every
  lifecycle event. The receiver, CLI and MCP server live in `crates/cli`.
- Claude Code specifics stay in `crates/core/src/claude` and `crates/cli/src/claude`, and Codex
  specifics in `crates/cli/src/codex`.
- Never fabricate a missing signal. Absent, zero, invalid and unreadable stay distinct from storage
  to output, and a gap is reported rather than filled.
- A new question is a query option, not a schema edit: every schema change leaves another contract
  in users' ledgers.
- An option or command lands in the CLI and its MCP tool through one function, and in both READMEs
  and the skill where a user needs it.
- Comments state rationale and constraints, never the history of edits.
