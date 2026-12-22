# CLAUDE.md

hatel is a local telemetry ledger with Claude Code and Codex adapters. An invariant is documented
beside the code that holds it: module docs, item comments and `crates/core/core.toml`. This file
holds what is decided before that code is open.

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

Installed ledgers belong to users, and no test catches new code that breaks the first two.

- Only SQLite opens the ledger's files. Closing any other descriptor on them releases the process's
  POSIX locks while its connections are still open, and concurrent writers can then corrupt it.
- A state writer creates its directory through `config::create_state_dir`. The state holds
  repository paths and session costs, and any writer can be the first to create it.
- Egress fails closed: a batch or record whose attribution a destination's filter cannot confirm is
  not sent. Every configuration, schema and MCP argument struct carries
  `#[serde(deny_unknown_fields)]`, since a misspelled filter key would otherwise send what it was
  written to hold back.
- Pushing a `v*` tag publishes a release. Tag a commit only after its CI run passed: a local run
  covers one platform.

## Design

- `crates/hook` and `crates/core` take no async runtime or HTTP stack: the hook is spawned on every
  lifecycle event.
- Code that knows one agent's formats stays in that agent's module.
- Never fabricate a missing signal. Absent, zero, invalid and unreadable stay distinct from storage
  to output, and a gap is reported rather than filled.
- A new question is a query option, not a schema edit: every change to a Kind's fields leaves
  another contract in users' ledgers.
- An option or command lands in the CLI and its MCP tool through one function, and in both READMEs
  and the skill where a user needs it. What a reader must know to use a Kind's figures goes in its
  `description`, which every answer carries: a document reaches only those who open it.
