---
name: hatel
description: Records and queries local telemetry with hatel, including custom domain Kinds, check executions, state snapshots, Claude Code cost and token usage, Codex token usage, tool calls and skill use, instruction loads, duration percentiles, individual records over fixed before/after periods, storage diagnosis, disk usage and retention, and selective downstream delivery including Claude Code traces. Use when configuring hatel, investigating missing measurements, or reporting recorded usage and outcomes.
allowed-tools: Bash(hatel report *) Bash(hatel records *) Bash(hatel kinds *) Bash(hatel doctor *) Bash(hatel deliveries *)
---

# Hatel

`hatel <command> --help` and `hatel kinds --json` state the installed contract. This file holds what
they do not: what cannot be undone, how to read an answer, and where a setting belongs.

## Cannot be undone

- No command deletes a record. Exercise a schema, producer or integration with its own
  `HATEL_CONFIG` and `HATEL_STATE_DIR`, never in the user's store, and never run `hatel-hook` by
  hand: Claude Code runs it.
- A shorter `retention_days` deletes older records once the receiver restarts. Say what it will
  delete before restarting.
- Back up a live ledger with `sqlite3 -cmd '.timeout 10000' telemetry.db "VACUUM INTO '<file>'"`, never
  by copying its files: `.backup` starts over whenever a record arrives. To start a new one, stop
  the receiver with `hatel service --remove`, since the service starts a killed one again, move
  `telemetry.db` aside with its `-wal` and `-shm` files, then run `hatel service`.
- A destination's `signals` sends Claude Code's native bodies as they are: `redact` does not apply
  to them. Show the user the `signals`, `kinds` and project or account filter before adding or
  inserting an `[[export]]`.
- Records hold repository paths and identifiers, and a hashed field is a pseudonym, not anonymous.
  Do not paste raw records into an external service.

## Read an answer

Check `error`, `storage_error`, `cost_error`, `unreadable_kinds` and the excluded `contracts` before
the totals, and report what they exclude. An empty answer does not establish zero activity:
`retained_since` later than `since` means the period's earlier part holds no retained record,
whether it was quiet, uncollected or pruned.

```sh
hatel report --kind check --filter outcome=failed --group-by name --top 0
hatel report --kind claude.api_request --window 7d --group-by model --format json
hatel report --kind claude.api_request --relate claude.response --project "$PWD" --group-by branch --format json
hatel report --kind memory --group-by file_path --since 2026-11-01 --until 2026-11-15 --format json
hatel records --kind check --filter outcome=failed --limit 0
```

- Each Kind's `description`, in every JSON answer, says what a record is and what its figures do not
  say. Read it before adding or comparing figures, and pass on the limits that bear on the answer.
- Read `sum` with `valid_count`, and with `missing_count` and `invalid_count`, which appear only when
  a record lacks the value or holds an unreadable one. `—` is unmeasured, `0` is a
  measured zero, and `7 (1/3)` sums one measured record of three.
- The `cost` section is lifetime session totals selected by last activity, not what was spent in the
  period; `claude.api_request` is the period's. Both are estimates, not invoices.
- Scope branch questions with `--project`, since names repeat across repositories. Under `--relate`,
  the `null` group is what no branch is known for: report it beside the branches.
- A snapshot Kind reports each entity's latest state within the period. Entities unchanged in the
  period are absent, so it is not an inventory.
- Derive no idle time, saved time or ROI from these numbers.

## Record a signal

Use the `check` Kind for command executions; add a namespaced Kind only for facts it cannot hold.

```sh
hatel emit check name=lint suite=quality outcome=passed duration_s:=1.25 --receipt
```

- Run in the repository the fact is about: `metadata.project` comes from the working directory.
- Keep one writer for each fact; a second one can count it twice.
- Record what the producer observed. Keep timeout, spawn error and signal distinct, leave an
  unmeasured field out, and never infer an outcome from output text, a tool name or elapsed time.
- A batch is not atomic. Resend only the items not `stored`; resending the batch duplicates the
  rest.
- A receipt confirms local storage, not downstream delivery.

A Kind is a TOML schema listed under `plugins` in `config.toml`. Add to that list and keep its other
entries; `HATEL_PLUGINS` replaces the whole list for one process, so never set it in an integration.

```toml
[[kind]]
name = "team.deploy"
version = 1
description = "One record per deploy attempt, a rolled back one included."
fields = { service = { type = "string", required = true }, outcome = { type = "string", required = true }, duration_s = { type = "number", unit = "s" } }
group_key = "service"
measures = ["duration_s"]
```

Say in `description` what a record is and how its figures could mislead: every answer carries it, and
rewording it changes no contract. List fields that identify a person under `redact`: they are hashed before storage. For state, add
`mode = "snapshot"` and an `identity` naming a required string field. Changing a field's type, unit
or redaction, requiring a new field, or changing a snapshot's identity leaves earlier records
counted but unread. When meaning changes, raise `version`.

## Configure and diagnose

- `hatel doctor --local --json` names the configuration file and, as `database`, the ledger in use;
  `hatel doctor --json` adds the Claude Code wiring. A nonzero full diagnosis means the wiring is
  incomplete, not that local recording is broken. A script matches a finding by its `code` and
  `status`, never by its message, which is reworded.
- Put shared settings in `config.toml`. An environment variable reaches one process and splits
  writers from readers.
- A running receiver keeps the build and configuration it started with: after a configuration change
  or an upgrade, run `hatel service --restart`. Do not restart a live service only to test. An MCP
  server open across an upgrade answers with the installed build, but lists the tools and options
  it started with until `/mcp` → `hatel` → `Reconnect`.
- `hatel init --dry-run` shows what wiring would change. Where telemetry already goes to another
  collector, `init` leaves the stream alone and `--insert` puts hatel in front of it.
- Codex sessions are recorded once `config.toml` names the Codex home; `hatel doctor` prints the
  lines. Ask before adding them: the receiver then records past sessions inside the retention period
  too.
- A destination takes local records only for the `kinds` it lists:

  ```toml
  [[export]]
  endpoint = "https://collector.example.com"
  mode = "raw"
  signals = ["metrics"]
  kinds = ["check"]
  ```

- Claude Code strips `OTEL_*` from child processes, so this shell does not show where a session
  sends its telemetry. `doctor` names sessions whose native telemetry never arrived; `/status` in a
  session names the managed settings that outrank local ones.
- When a team collector receives nothing, `doctor` counts what each destination's filters withheld:
  another project, another Claude account, or a session whose hooks did not run, as under
  `claude --safe-mode`.
- Receiver log: `~/Library/Logs/hatel/serve.log` on macOS, `journalctl --user -u hatel` on Linux.
