# hatel

[![CI](https://github.com/junyeong-ai/hatel/actions/workflows/ci.yml/badge.svg)](https://github.com/junyeong-ai/hatel/actions/workflows/ci.yml)

> **[한국어](README.md)** | **English**

**A local telemetry ledger.** It records check results, domain events and Claude Code and Codex usage in one SQLite file and answers queries through a CLI and MCP. By default nothing leaves the machine.

```mermaid
flowchart LR
  A["check and deploy tools"] -->|"hatel emit · MCP"| L[("ledger<br/>telemetry.db")]
  B["Claude Code hooks"] -->|"hatel-hook"| L
  C["Claude Code OTLP"] --> R["receiver<br/>hatel serve"]
  D["Codex session files"] --> R
  R --> L
  L --> Q["queries<br/>report · records · MCP"]
  R -.->|"only what you pick"| T["team collector (optional)"]
```

## Quick start

```sh
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/hatel/main/scripts/install.sh | bash

hatel emit check name=lint outcome=passed duration_s:=1.25
hatel emit check name=test outcome=failed duration_s:=8.4
hatel emit check name=test outcome=passed
hatel report --kind check --format text
```

```text
check — by name, ranked by duration_s
                      name  count  duration_s
  ██████████████████  test      2  8.40 (1/2)
  ███░░░░░░░░░░░░░░░  lint      1        1.25
```

`8.40 (1/2)` is a sum over the one timed record of two. To keep practice records out of your real ledger, run `export HATEL_TESTING=1` first.

### Connect Claude Code

```sh
hatel init                          # hooks and telemetry settings: tool calls, sessions, response tokens
hatel service                       # run the receiver: request cost, retention, team delivery
claude mcp add hatel -- hatel mcp   # register the MCP tools for agents
hatel doctor                        # check the wiring
```

- Run only what you need. Request cost needs both `init` and `service`.
- `init` keeps existing hooks and organization destinations, and sends nothing more to another collector. `hatel init --dry-run` only shows what would change.
- The install script and `hatel service` are for macOS and Linux. On Windows, take the zip from [Releases](https://github.com/junyeong-ai/hatel/releases) and run the receiver yourself with `hatel serve --all`.

### Connect Codex

Add the Codex home to `~/.config/hatel/config.toml` and run `hatel service --restart`. Nothing changes in Codex.

```toml
[codex]
home = "/Users/me/.codex"
```

The receiver reads the session files Codex already writes, starting with the past ones inside the retention period. Work done while it was stopped is recorded when it starts again.

## Common queries

| What you want to know | Command |
|---|---|
| The last 30 days with session costs | `hatel report` |
| Only the current repository | `hatel report --project "$PWD"` |
| Failed checks, counted | `hatel report --kind check --filter outcome=failed` |
| Failed checks one by one, newest first | `hatel records --kind check --filter outcome=failed` |
| Request cost by model | `hatel report --kind claude.api_request --group-by model` |
| Request cost by branch | `hatel report --kind claude.api_request --relate claude.response --group-by branch --project "$PWD"` |
| Conversation tokens by model | `hatel report --kind claude.response --group-by model` |
| Codex tokens by repository | `hatel report --kind codex.response --group-by project` |
| Failed Codex tool calls | `hatel report --kind codex.tool --filter ok=0` |
| Skills Codex used | `hatel report --kind codex.skill` |
| Successful skill calls | `hatel report --kind tool --filter tool_name=Skill --filter ok=1 --group-by skill` |
| Instruction files loaded into context | `hatel report --kind memory --group-by file_path` |
| Kinds and fields you can query | `hatel kinds` |

| Option | What it does |
|---|---|
| `--window 7d` | Covers the last 7 days. The default is 30 |
| `--since`, `--until` | Fix the period with dates such as `2026-11-01`. A date is local midnight, and the `--until` instant is excluded |
| `--project "$PWD"` | Covers the repository that path is in. A linked worktree is the same repository |
| `--filter field=value` | Keeps records whose value matches exactly. Repeat it to require every match |
| `--group-by`, `--sort-by` | Choose the field to group by and the measure to rank by |
| `--relate <Kind>` | Groups by a field of another Kind that shares the same ID |
| `--top 0` | Leaves lists uncut. The default is 5. For `records` it is `--limit 0`, and the default is 20 |
| `--format json` | Prints JSON for machines. `records` is always JSON |

`--filter`, `--group-by`, `--sort-by` and `--relate` go with `--kind`.

## Reading results

| You see | It means |
|---|---|
| `0` | A measured zero |
| `—` in place of a measure | Nothing was measured |
| `—` in place of a group name | Records without the field you grouped by |
| `7 (1/3)` | A sum over the one measured record of three. JSON carries `missing_count` and `invalid_count` only when some record has no value or an unreadable one |
| `quantiles` in JSON | The p50, p90 and p99 of a duration |
| An empty answer | Not necessarily zero. Check `error`, `storage_error`, `cost_error` and `unreadable_kinds` first |
| `retained_since` later than `since` | The earlier part of the period holds no retained record |
| `incompatible` or `undefined` in `contracts` | Records left out because their definition does not fit |

<details>
<summary><b>How records are counted and chosen</b></summary>

- **An event Kind with an `identity`** counts the earliest record per ID in each group. Stored records are not deleted.
- **`--relate`** looks up the earliest record per ID among every retained record of the other Kind. Period, project and filters apply only to the records of `--kind`. A record with no match goes to the `—` group, so the total does not shrink.
- **A contract** is the schema a record was written under. A report aggregates only the records its current definition can read.

| `resolution` | The record’s contract | Aggregated |
|---|---|---|
| `selected` | The same as the current definition | Yes |
| `compatible` | Different, but the current definition can read it ([conditions](#changing-a-schema)) | Yes |
| `incompatible` | The current definition cannot read it | Counted only |
| `undefined` | No known definition | Counted only |

To query under an earlier contract, find its `schema_id` in `stored_contracts` of `hatel kinds --json`, which lists the contracts other than the current ones, and pass it as `--contract` with `--kind`.

</details>

## Claude Code usage

```mermaid
flowchart LR
  H["hooks"] --> K1["tool · session · memory and more<br/><b>what was done</b>"]
  H -->|"read session transcripts"| K2["claude.response<br/><b>tokens the conversation used</b>"]
  E["OTLP events"] --> K3["claude.api_request<br/><b>request cost in a period</b>"]
  M["OTLP metrics"] --> K4["cost section<br/><b>lifetime cost of a session</b>"]
```

> [!IMPORTANT]
> `claude.api_request`, `claude.response` and `cost` measure the same usage in different ways, so never add them together. Every cost is an estimate, not a charge.

| Name | Read with care |
|---|---|
| `claude.api_request` | Lacks requests made while the receiver was not running |
| `claude.response` | Lacks cost and side requests such as compaction and summaries. Recorded when a turn, subagent or session ends |
| `cost` section | Lifetime totals of the sessions active in the period, not what was spent in it |
| `session` | Counts starts, not sessions. A resume, fork, compaction or `/clear` adds one. Its cache-write estimate is a forecast, so never add it to another cost |
| `tool` | Duration ends when the call returns. A background command holds only the time it took to be accepted |
| `memory` | A missing record does not mean the file was absent from context |
| `claude.hook` | Times a batch of hooks run together. It cannot be split into single hooks |

<details>
<summary><b>Why cost by branch is approximate</b></summary>

- The branch is the **working directory’s branch** that Claude Code wrote on each response. It does not follow the files a request changed, and it can stay on the previous branch just after the directory changes.
- The `—` group is cost that belongs to no branch: side requests, responses without a branch, and requests of a turn that is still running.
- `branch` on `session` is the branch at the session’s start. It cannot split the session’s lifetime cost by branch.
- Responses of an isolated subagent are recorded under a `worktree-agent-<id>` branch.

</details>

<details>
<summary><b>What OTLP the receiver reads</b></summary>

- Only uncompressed HTTP/JSON. `hatel init` sets this format.
- Metrics without a `session.id` are dropped, not guessed.
- The project is the repository the hooks observed. A session whose start was not seen is identified by the browser URL in `vcs.repository.url.full`.

</details>

## Codex usage

| Name | Read with care |
|---|---|
| `codex.response` | Tokens of every response, subagents, reviews and automatic approval reviews included. `input_tokens` includes the cached part, unlike in `claude.response`. Codex writes no cost, so there is none |
| `codex.tool` | Duration and outcome of each call that ran. A command that exits nonzero is a failure, and a tool Codex gives no outcome shows `—` |
| `codex.skill` | One count for each skill a turn loaded. Reading a `SKILL.md` to edit or review it is included, and a skill without a record may still have been used |

A session run outside a Git repository has an empty project. One run in a worktree since removed goes to the repository that contained it.

## Recording your own data

Record command runs under the common Kind `check`. Define a Kind for facts that belong to your domain.

**1. Write a schema.** For example, `~/.config/hatel/schemas/team.toml`

```toml
[[kind]]
name = "team.deploy"
version = 1
group_key = "service"
measures = ["duration_s"]
redact = ["actor"]

[kind.fields]
service = { type = "string", required = true }
outcome = { type = "string", required = true }
duration_s = { type = "number", unit = "s" }
actor = { type = "string" }
```

**2. Register it in `config.toml`.** A relative path is resolved against this file.

```toml
plugins = ["schemas/team.toml"]
```

**3. Record.**

```sh
hatel emit team.deploy service=api outcome=passed duration_s:=3.2 actor=kim --receipt
hatel emit team.deploy --json '{"service":"api","outcome":"passed"}' --context '{"run_id":"run-123"}'
printf '%s\n' '[{"kind":"check","payload":{"name":"lint","outcome":"passed"}}]' | hatel emit-batch
```

| Schema key | Meaning |
|---|---|
| `fields` | The fields to store. Types are `string`, `number`, `integer`, `boolean`, `array`, `object` and `any`. An undeclared field is dropped with a warning |
| `group_key`, `measures` | The field a report groups by and the numeric fields it sums, by default |
| `redact` | Fields replaced by a hash before storage |
| `description` | What a record is and what its figures do not say. JSON answers and `hatel kinds` carry it |
| `mode`, `identity` | Whether records are events or snapshots, and the ID field of what they describe |

- `key=value` is a string and `key:=value` is a JSON value.
- The project is the Git repository of the directory the command runs in. Outside a repository it stays empty.
- A receipt means the record is stored locally, not that it was delivered anywhere.
- Values in Claude Code hook input can be recorded through bindings, without code. See the [example](plugins/example.toml).

<details>
<summary><b>Exit codes, batches and limits</b></summary>

| Exit code | `emit` | `emit-batch` |
|---|---|---|
| 0 | Stored | All stored |
| 1 | Configuration, schema or store unusable | Some items not stored |
| 2 | Input refused by validation | The call failed before any item |

- A batch returns one result per item (`stored`, `rejected`, `failed`) in input order. Resend only the items not stored.
- The limits are 8 MiB of standard input, 4096 items per batch and 256 KiB per payload. An MCP message above 16 MiB is refused with an `Invalid request` error.

</details>

### Events and snapshots

| `mode` | What a report counts | Fits |
|---|---|---|
| `event` (default) | The records in the period | Deploys, check runs |
| `snapshot` | The latest record per ID in the period | The current state of a review or rule |

```toml
[[kind]]
name = "team.review"
mode = "snapshot"
identity = "review_id"
group_key = "outcome"
measures = ["unresolved"]

[kind.fields]
review_id = { type = "string", required = true }
outcome = { type = "string" }
unresolved = { type = "integer" }
```

A snapshot picks the latest record **before** it applies filters, so an older state of a resolved review does not come back. Anything unchanged in the period is absent, so do not read the result as a full inventory.

### Changing a schema

| Change | Earlier records |
|---|---|
| Adding an optional field, removing a field, making a required field optional | Still read |
| Changing `group_key`, `measures` or `description` | Still read |
| Changing a type, unit or `redact`; adding a required field; changing a snapshot’s `identity` | Counted, not read |

Raise `version` when a field’s meaning changes. A pending delivery is cancelled once it cannot be read or carries a removed field.

## Delivering to a team

```mermaid
flowchart LR
  N["Claude Code signals"] -->|"signals"| F{"destination<br/>filter"}
  K["local records"] -->|"kinds"| F
  F -->|"signals"| M["memory queue<br/>no retries"] --> T["team collector"]
  F -->|"records"| O["ledger queue<br/>retries"] --> T
  F -.->|"filtered out or unknown"| X["not sent"]
```

```toml
[[export]]
endpoint = "https://collector.example.com"
mode = "enriched"
signals = ["metrics"]
kinds = ["check", "team.deploy"]
projects = ["/absolute/repository/path"]
# headers = { authorization = "Bearer ..." }
```

| Key | Meaning | When omitted |
|---|---|---|
| `mode` | How Claude Code signals are sent: `raw` as received, `enriched` with the project name added | Required |
| `signals` | Claude Code signals to send: `metrics`, `logs`, `traces` | `metrics`, `logs` |
| `kinds` | Local records to send | None sent |
| `projects`, `exclude_projects` | Paths or names of repositories to send or leave out | Every repository |
| `accounts` | Claude sign-in emails to send. Cannot be combined with `kinds` | Every account |

> [!WARNING]
> `signals` sends original bodies, so `redact` does not apply to them. Omitting `signals` sends both metrics and logs. To send local records alone, write `signals = []`.

- Traces (`traces`) are never stored. They are relayed to the destinations that list them and refused (HTTP 501) when none does.
- A lost acknowledgement can deliver a local record twice. Tell copies apart by `record_id` on the receiving side.
- To put hatel in front of an existing organization collector, run `hatel init --insert --mode enriched` and review the `[[export]]` it writes.

## Configuration

Hooks, CLI, MCP and the receiver all read one `config.toml`. It is at `~/.config/hatel/config.toml`, or `%APPDATA%\hatel\config.toml` on Windows.

```toml
plugins = ["schemas/team.toml"]

[storage]
# state_dir = "/data/hatel"
retention_days = 90

[storage.kinds."claude.hook"]
retention_days = 14

[codex]
home = "/Users/me/.codex"
```

| Key | What it does |
|---|---|
| `state_dir` | The directory of the ledger, `telemetry.db`. The default is `~/.local/state/hatel` (`%APPDATA%\hatel` on Windows). The value cannot start with `~` |
| `retention_days` | How many days records are kept. The default is 90, and each Kind can have its own |
| `home` | The Codex home whose sessions are recorded. None are without it. The value cannot start with `~` |

> [!WARNING]
> The receiver deletes records past their retention. A shortened `retention_days` applies when the receiver restarts, and deleted records cannot be recovered.

<details>
<summary><b>Environment variables</b></summary>

A variable applies only to the process that receives it. Set for hooks alone, it makes them use a different ledger from the receiver, so keep shared settings in `config.toml`.

| Variable | Purpose |
|---|---|
| `HATEL_CONFIG` | Selects the configuration file. Commands fail when that file is missing |
| `HATEL_PLUGINS` | Replaces the plugin list (separated by `:` on Unix, `;` on Windows) |
| `HATEL_STATE_DIR`, `HATEL_RETENTION_DAYS`, `HATEL_ROTATE_BYTES` | Replace `[storage]` values |
| `HATEL_DISABLED=1` | Turns local recording off |
| `HATEL_STRICT=1` | Refuses records with undeclared fields |
| `HATEL_TESTING=1` | Keeps state separately under `_test/` |

</details>

## Operations

| When | Do this |
|---|---|
| Data is missing | Run `hatel doctor`, or `hatel doctor --local` if you only record locally |
| You changed the configuration | `hatel service --restart` |
| You upgrade | Run the install command again. MCP calls from a Claude Code already open are answered by the new version too. New tools and options appear after `/mcp` → `hatel` → `Reconnect` |
| You want delivery states | `hatel deliveries` for local records, `hatel doctor` for Claude Code signals. Batches that were not sent are counted by reason |
| You want the receiver’s log | `~/Library/Logs/hatel/serve.log` on macOS, `journalctl --user -u hatel` on Linux |
| You back up the ledger | Use the [SQLite backup API](https://www.sqlite.org/backup.html) instead of copying the file |
| You start a new ledger | Stop the receiver with `hatel service --remove`, move `telemetry.db` aside with its `-wal` and `-shm` files, then run `hatel service`. The service starts a receiver again if you only signal it. Codex sessions within retention are recorded into the new ledger again, and cumulative session costs (`cost_*.jsonl`) stay |
| You uninstall | Run `scripts/uninstall.sh`. Collected data and configuration stay |

## Privacy and scope

- **Not stored**: built-in Kinds store no raw prompts, command output or arbitrary tool input.
- **Stored**: the ledger holds repository paths and identifiers, so treat it as sensitive. Hashing does not guarantee anonymity.
- **Access**: hatel creates its state directory owner-only. `doctor` warns when an existing one is open to other users.
- **Failure**: a hook that fails to record never blocks Claude Code.
- **Not a goal**: hatel is not a general OTLP Collector, a tracing backend, a billing ledger or a productivity scorer. It does not replace Claude Code’s [native monitoring](https://code.claude.com/docs/en/monitoring-usage) either.

## Development

| Path | Contents |
|---|---|
| `crates/core` | Schema, ledger and query library |
| `crates/hook` | The hook executable, `hatel-hook` |
| `crates/cli` | CLI, receiver and MCP server |

To install from source, run `bash scripts/install.sh --source` in a checkout. Development rules are in [CLAUDE.md](CLAUDE.md), and the agent guidance installed with hatel is in [SKILL.md](.claude/skills/hatel/SKILL.md). Report problems in [GitHub Issues](https://github.com/junyeong-ai/hatel/issues).

## License

MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
