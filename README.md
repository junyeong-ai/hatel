# hatel

[![CI](https://github.com/junyeong-ai/hatel/actions/workflows/ci.yml/badge.svg)](https://github.com/junyeong-ai/hatel/actions/workflows/ci.yml)

> **한국어** | **[English](README.en.md)**

**로컬 텔레메트리 원장입니다.** 검사 결과, 도메인 이벤트, Claude Code와 Codex 사용량을 SQLite 파일 하나에 기록하고 CLI와 MCP로 조회합니다. 기본 설정에서는 아무것도 외부로 보내지 않습니다.

```mermaid
flowchart LR
  A["검사·배포 도구"] -->|"hatel emit · MCP"| L[("원장<br/>telemetry.db")]
  B["Claude Code 훅"] -->|"hatel-hook"| L
  C["Claude Code OTLP"] --> R["수신기<br/>hatel serve"]
  D["Codex 세션 파일"] --> R
  R --> L
  L --> Q["조회<br/>report · records · MCP"]
  R -.->|"고른 것만"| T["팀 수집기 (선택)"]
```

## 빠른 시작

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

`8.40 (1/2)`은 기록 2개 중 시간을 잰 1개의 합계입니다. 연습 기록을 실제 원장과 나누려면 먼저 `export HATEL_TESTING=1`을 실행합니다.

### Claude Code 연결

```sh
hatel init                          # 훅과 텔레메트리 설정: 도구 호출, 세션, 응답 토큰
hatel service                       # 수신기 실행: 요청 비용, 보존 기간 정리, 팀 전달
claude mcp add hatel -- hatel mcp   # 에이전트가 쓸 MCP 도구 등록
hatel doctor                        # 연결 확인
```

- 필요한 것만 실행해도 됩니다. 요청 비용은 `init`과 `service`를 모두 실행해야 모입니다.
- `init`은 기존 훅과 조직 목적지를 바꾸지 않고, 다른 수집기로 가는 데이터를 늘리지 않습니다. `hatel init --dry-run`은 무엇이 바뀌는지만 보여 줍니다.
- 설치 스크립트와 `hatel service`는 macOS와 Linux용입니다. Windows에서는 [릴리스](https://github.com/junyeong-ai/hatel/releases)의 zip 파일을 받고, 수신기는 `hatel serve --all`로 직접 실행합니다.

### Codex 연결

`~/.config/hatel/config.toml`에 Codex 홈을 적고 `hatel service --restart`를 실행합니다. Codex 설정은 바꾸지 않습니다.

```toml
[codex]
home = "/Users/me/.codex"
```

수신기는 Codex가 이미 쓰고 있는 세션 파일을 읽으며, 보존 기간 안의 지난 세션부터 기록합니다. 수신기가 멈춰 있던 동안의 작업은 다시 시작할 때 기록합니다.

## 자주 쓰는 조회

| 알고 싶은 것 | 명령 |
|---|---|
| 최근 30일 요약과 세션 비용 | `hatel report` |
| 현재 저장소만 | `hatel report --project "$PWD"` |
| 실패한 검사 집계 | `hatel report --kind check --filter outcome=failed` |
| 실패한 검사를 하나씩, 최근 순으로 | `hatel records --kind check --filter outcome=failed` |
| 모델별 요청 비용 | `hatel report --kind claude.api_request --group-by model` |
| 브랜치별 요청 비용 | `hatel report --kind claude.api_request --relate claude.response --group-by branch --project "$PWD"` |
| 모델별 대화 토큰 | `hatel report --kind claude.response --group-by model` |
| 저장소별 Codex 토큰 | `hatel report --kind codex.response --group-by project` |
| 실패한 Codex 도구 호출 | `hatel report --kind codex.tool --filter ok=0` |
| Codex가 쓴 스킬 | `hatel report --kind codex.skill` |
| 성공한 스킬 호출 | `hatel report --kind tool --filter tool_name=Skill --filter ok=1 --group-by skill` |
| 컨텍스트에 로드된 지침 파일 | `hatel report --kind memory --group-by file_path` |
| 조회할 수 있는 Kind와 필드 | `hatel kinds` |

| 옵션 | 동작 |
|---|---|
| `--window 7d` | 최근 7일만 봅니다. 기본은 30일입니다 |
| `--since`, `--until` | `2026-11-01` 같은 날짜로 기간을 고정합니다. 날짜는 로컬 자정이고 `--until` 시각은 빠집니다 |
| `--project "$PWD"` | 그 경로가 속한 저장소만 봅니다. linked worktree도 같은 저장소입니다 |
| `--filter field=value` | 값이 정확히 같은 기록만 봅니다. 여러 번 쓰면 모두 만족해야 합니다 |
| `--group-by`, `--sort-by` | 묶을 필드와 순위를 매길 측정값을 정합니다 |
| `--relate <Kind>` | 같은 ID를 가진 다른 Kind의 필드로 묶습니다 |
| `--top 0` | 목록을 자르지 않습니다. 기본은 5개입니다. `records`에서는 `--limit 0`이고 기본은 20개입니다 |
| `--format json` | 기계가 읽을 JSON을 출력합니다. `records`는 항상 JSON입니다 |

`--filter`, `--group-by`, `--sort-by`, `--relate`는 `--kind`와 함께 씁니다.

## 결과 읽는 법

| 표시 | 뜻 |
|---|---|
| `0` | 실제로 측정된 0입니다 |
| 측정값 자리의 `—` | 측정값이 없습니다 |
| 그룹 이름 자리의 `—` | 묶은 필드가 없는 기록입니다 |
| `7 (1/3)` | 기록 3개 중 측정된 1개의 합계입니다. JSON에서는 값이 없거나 읽을 수 없는 기록이 있을 때만 `missing_count`, `invalid_count`가 나옵니다 |
| JSON의 `quantiles` | 소요 시간의 p50, p90, p99입니다 |
| 빈 결과 | 0이라는 뜻이 아닙니다. `error`, `storage_error`, `cost_error`, `unreadable_kinds`를 먼저 확인합니다 |
| `since`보다 늦은 `retained_since` | 기간 앞부분에는 남아 있는 기록이 없습니다 |
| `contracts`의 `incompatible`, `undefined` | 정의가 맞지 않아 집계에서 뺀 기록 수입니다 |

<details>
<summary><b>기록을 세고 고르는 규칙</b></summary>

- **`identity`가 있는 이벤트 Kind**는 그룹마다 ID별로 가장 이른 기록 하나를 셉니다. 저장된 기록을 지우지는 않습니다.
- **`--relate`**는 상대 Kind에 보존된 기록 전체에서 ID마다 가장 이른 기록을 찾습니다. 기간, 프로젝트, 필터는 `--kind`의 기록에만 적용합니다. 상대 기록이 없으면 `—` 그룹에 넣으므로 합계는 줄지 않습니다.
- **계약**은 기록할 때의 스키마입니다. 보고서는 현재 정의로 읽을 수 있는 기록만 집계합니다.

| `resolution` | 기록의 계약 | 집계 |
|---|---|---|
| `selected` | 현재 정의와 같음 | 포함 |
| `compatible` | 다르지만 현재 정의로 읽을 수 있음 ([조건](#스키마를-바꿀-때)) | 포함 |
| `incompatible` | 현재 정의로 읽을 수 없음 | 건수만 |
| `undefined` | 정의를 알 수 없음 | 건수만 |

예전 계약으로 조회하려면 현재와 다른 계약을 모은 `hatel kinds --json`의 `stored_contracts`에서 `schema_id`를 찾아 `--kind`와 함께 `--contract`로 지정합니다.

</details>

## Claude Code 사용량

```mermaid
flowchart LR
  H["훅"] --> K1["tool · session · memory 등<br/><b>무엇을 했나</b>"]
  H -->|"세션 기록을 읽음"| K2["claude.response<br/><b>대화가 쓴 토큰</b>"]
  E["OTLP 이벤트"] --> K3["claude.api_request<br/><b>기간 안의 요청 비용</b>"]
  M["OTLP 지표"] --> K4["cost 섹션<br/><b>세션의 누적 비용</b>"]
```

> [!IMPORTANT]
> `claude.api_request`, `claude.response`, `cost`는 같은 사용량을 다르게 잰 값이므로 서로 더하지 않습니다. 비용은 모두 추정치이며 청구액이 아닙니다.

| 이름 | 주의할 점 |
|---|---|
| `claude.api_request` | 수신기가 돌지 않던 동안의 요청은 없습니다 |
| `claude.response` | 압축·요약 같은 부수 요청과 비용이 없습니다. 턴, 서브에이전트, 세션이 끝날 때 기록합니다 |
| `cost` 섹션 | 기간 안에 활동한 세션의 전체 누적값입니다. 기간 안에 쓴 비용이 아닙니다 |
| `session` | 세션 수가 아니라 시작 횟수입니다. 재개, 분기, 압축, `/clear` 때도 하나씩 늘어납니다. 캐시 쓰기 예상 비용은 예측이므로 다른 비용에 더하지 않습니다 |
| `tool` | 소요 시간은 호출이 반환될 때까지입니다. 백그라운드 명령은 접수하는 데 걸린 시간만 담습니다 |
| `memory` | 기록이 없다고 그 파일이 컨텍스트에 없었던 것은 아닙니다 |
| `claude.hook` | 함께 실행된 훅 묶음의 시간입니다. 훅 하나의 시간으로 나눌 수 없습니다 |

<details>
<summary><b>브랜치별 비용이 근사치인 이유</b></summary>

- 브랜치는 Claude Code가 응답마다 적은 **작업 디렉터리의 브랜치**입니다. 요청이 바꾼 파일을 따르지 않으며, 디렉터리를 옮긴 직후에는 이전 브랜치가 남기도 합니다.
- `—` 그룹은 어느 브랜치에도 속하지 않은 비용입니다. 부수 요청, 브랜치가 없는 응답, 아직 끝나지 않은 턴의 요청이 여기에 모입니다.
- `session`의 `branch`는 세션을 시작할 때의 브랜치입니다. 세션의 누적 비용을 브랜치별로 나누지 못합니다.
- 격리된 서브에이전트의 응답은 `worktree-agent-<id>` 브랜치로 기록됩니다.

</details>

<details>
<summary><b>수신기가 읽는 OTLP</b></summary>

- 압축하지 않은 HTTP/JSON만 읽습니다. `hatel init`이 이 형식으로 설정합니다.
- `session.id`가 없는 지표는 추측하지 않고 버립니다.
- 프로젝트는 훅이 관찰한 저장소로 정합니다. 시작을 보지 못한 세션은 `vcs.repository.url.full`의 브라우저 URL로 식별합니다.

</details>

## Codex 사용량

| 이름 | 주의할 점 |
|---|---|
| `codex.response` | 서브에이전트, 리뷰, 자동 승인 심사를 포함한 모든 응답의 토큰입니다. `claude.response`와 달리 `input_tokens`에 캐시된 부분이 들어 있습니다. Codex가 비용을 적지 않으므로 비용은 없습니다 |
| `codex.tool` | 실행된 호출마다 소요 시간과 결과를 담습니다. 0이 아닌 코드로 끝난 명령은 실패이고, Codex가 결과를 적지 않는 도구는 `—`로 표시합니다 |
| `codex.skill` | 턴이 불러온 스킬마다 한 번 셉니다. 스킬을 고치거나 리뷰하려고 `SKILL.md`를 읽은 것도 들어가며, 기록이 없다고 그 스킬을 쓰지 않은 것은 아닙니다 |

Git 저장소 밖에서 실행한 세션은 프로젝트가 비어 있습니다. 지금은 지워진 worktree에서 실행한 세션은 그 worktree가 들어 있던 저장소로 기록합니다.

## 내 데이터 기록하기

명령 실행 결과는 공통 Kind인 `check`로 기록합니다. 도메인 고유의 사실은 Kind를 직접 정의합니다.

**1. 스키마를 작성합니다.** 예: `~/.config/hatel/schemas/team.toml`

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

**2. `config.toml`에 등록합니다.** 상대 경로는 이 파일을 기준으로 찾습니다.

```toml
plugins = ["schemas/team.toml"]
```

**3. 기록합니다.**

```sh
hatel emit team.deploy service=api outcome=passed duration_s:=3.2 actor=kim --receipt
hatel emit team.deploy --json '{"service":"api","outcome":"passed"}' --context '{"run_id":"run-123"}'
printf '%s\n' '[{"kind":"check","payload":{"name":"lint","outcome":"passed"}}]' | hatel emit-batch
```

| 스키마 키 | 뜻 |
|---|---|
| `fields` | 저장할 필드입니다. 타입은 `string`, `number`, `integer`, `boolean`, `array`, `object`, `any`입니다. 선언하지 않은 필드는 경고하고 버립니다 |
| `group_key`, `measures` | 보고서가 기본으로 묶는 필드와 합산하는 숫자 필드입니다 |
| `redact` | 저장하기 전에 해시로 바꾸는 필드입니다 |
| `description` | 기록이 무엇이고 그 수치가 무엇을 말하지 않는지 적습니다. JSON 응답과 `hatel kinds`에 함께 나옵니다 |
| `mode`, `identity` | 이벤트인지 스냅샷인지와, 기록이 가리키는 대상의 ID 필드입니다 |

- `key=value`는 문자열이고 `key:=value`는 JSON 값입니다.
- 프로젝트는 명령을 실행한 디렉터리의 Git 저장소입니다. 저장소 밖이면 비워 둡니다.
- 영수증은 로컬에 저장됐다는 뜻입니다. 외부로 전달됐다는 뜻은 아닙니다.
- Claude Code 훅의 입력값은 코드 없이 바인딩으로 기록할 수 있습니다. [예제](plugins/example.toml)를 참고합니다.

<details>
<summary><b>종료 코드, 배치, 한도</b></summary>

| 종료 코드 | `emit` | `emit-batch` |
|---|---|---|
| 0 | 저장됨 | 모두 저장됨 |
| 1 | 설정·스키마·저장소를 쓸 수 없음 | 일부 항목이 저장되지 않음 |
| 2 | 입력이 검증에서 거절됨 | 항목을 처리하기 전에 호출이 실패함 |

- 배치는 항목별 결과(`stored`, `rejected`, `failed`)를 입력 순서대로 돌려줍니다. 저장되지 않은 항목만 다시 보냅니다.
- 한도는 표준 입력 8MiB, 배치 4096개, 페이로드 하나에 256KiB입니다. 16MiB를 넘는 MCP 메시지는 `Invalid request` 오류로 거절됩니다.

</details>

### 이벤트와 스냅샷

| `mode` | 보고서가 세는 것 | 알맞은 사실 |
|---|---|---|
| `event` (기본) | 기간 안의 기록 | 배포, 검사 실행 |
| `snapshot` | ID마다 기간 안의 최신 기록 하나 | 리뷰나 규칙의 현재 상태 |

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

스냅샷은 최신 기록을 고른 **뒤에** 필터를 적용하므로, 해결된 리뷰의 예전 상태가 다시 나타나지 않습니다. 기간 안에 바뀌지 않은 대상은 결과에 없으므로 전체 목록으로 쓰지 않습니다.

### 스키마를 바꿀 때

| 변경 | 이전 기록 |
|---|---|
| 선택 필드 추가, 필드 제거, 필수 필드를 선택으로 변경 | 계속 읽습니다 |
| `group_key`, `measures`, `description` 변경 | 계속 읽습니다 |
| 타입·단위·`redact` 변경, 필수 필드 추가, 스냅샷의 `identity` 변경 | 읽지 않고 건수만 셉니다 |

필드의 의미가 바뀌면 `version`을 올립니다. 읽을 수 없게 됐거나 제거한 필드를 담은 전달 대기 기록은 취소됩니다.

## 팀으로 전달

```mermaid
flowchart LR
  N["Claude Code 신호"] -->|"signals"| F{"목적지<br/>필터"}
  K["로컬 기록"] -->|"kinds"| F
  F -->|"신호"| M["메모리 대기열<br/>재시도 없음"] --> T["팀 수집기"]
  F -->|"기록"| O["원장 대기열<br/>재시도"] --> T
  F -.->|"다르거나 알 수 없음"| X["보내지 않음"]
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

| 키 | 뜻 | 생략하면 |
|---|---|---|
| `mode` | Claude Code 신호를 보내는 방식입니다. `raw`는 받은 그대로, `enriched`는 프로젝트 이름을 더해 보냅니다 | 생략할 수 없음 |
| `signals` | 보낼 Claude Code 신호: `metrics`, `logs`, `traces`. 로컬 기록만 보내려면 `[]`로 적습니다 | 생략할 수 없음 |
| `kinds` | 보낼 로컬 기록 | 보내지 않음 |
| `projects`, `exclude_projects` | 보내거나 제외할 저장소의 경로나 이름 | 모든 저장소 |
| `accounts` | 보낼 Claude 로그인 이메일. `kinds`와 함께 쓸 수 없습니다 | 모든 계정 |

> [!WARNING]
> `signals`는 원문을 보내므로 `redact`가 적용되지 않습니다.

- 추적(`traces`)은 저장하지 않습니다. 고른 목적지로 중계하며, 그런 목적지가 없으면 거부합니다(HTTP 501).
- 로컬 기록은 응답이 유실되면 중복 전달될 수 있습니다. 수신 쪽에서 `record_id`로 구분합니다.
- 기존 조직 수집기 앞에 넣으려면 `hatel init --insert --mode enriched`를 실행하고, 생성된 `[[export]]`를 검토합니다.

## 설정

훅, CLI, MCP, 수신기가 모두 `config.toml` 하나를 읽습니다. 위치는 `~/.config/hatel/config.toml`이고 Windows에서는 `%APPDATA%\hatel\config.toml`입니다.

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

| 키 | 동작 |
|---|---|
| `state_dir` | 원장 `telemetry.db`를 두는 디렉터리입니다. 기본은 `~/.local/state/hatel`(Windows는 `%APPDATA%\hatel`)입니다. 값은 `~`로 시작할 수 없습니다 |
| `retention_days` | 기록을 보존하는 일수입니다. 기본은 90일이고 Kind마다 따로 정할 수 있습니다 |
| `home` | 세션을 기록할 Codex 홈입니다. 적지 않으면 기록하지 않습니다. 값은 `~`로 시작할 수 없습니다 |

> [!WARNING]
> 수신기는 보존 기간이 지난 기록을 지웁니다. 줄인 `retention_days`는 수신기를 재시작할 때 적용되며, 지운 기록은 되돌릴 수 없습니다.

<details>
<summary><b>환경 변수</b></summary>

변수는 그 변수를 받은 프로세스에만 적용됩니다. 훅에만 주면 수신기와 다른 원장을 쓰게 되므로, 공통 설정은 `config.toml`에 둡니다.

| 변수 | 용도 |
|---|---|
| `HATEL_CONFIG` | 설정 파일 선택. 그 파일이 없으면 명령이 실패합니다 |
| `HATEL_PLUGINS` | 플러그인 목록 대체 (Unix는 `:`, Windows는 `;`로 구분) |
| `HATEL_STATE_DIR`, `HATEL_RETENTION_DAYS`, `HATEL_ROTATE_BYTES` | `[storage]` 값 대체 |
| `HATEL_DISABLED=1` | 로컬 기록 끄기 |
| `HATEL_STRICT=1` | 선언하지 않은 필드가 있으면 거절 |
| `HATEL_TESTING=1` | 상태를 `_test/` 아래에 따로 두기 |

</details>

## 운영

| 상황 | 할 일 |
|---|---|
| 데이터가 보이지 않을 때 | `hatel doctor`를 실행합니다. 로컬 기록만 쓴다면 `hatel doctor --local`을 실행합니다 |
| 설정을 바꿨을 때 | `hatel service --restart` |
| 업그레이드할 때 | 설치 명령을 다시 실행합니다. 열려 있는 Claude Code의 MCP 호출도 새 버전이 답합니다. 새로 생긴 도구나 옵션은 `/mcp` → `hatel` → `Reconnect` 뒤에 보입니다 |
| 전달 상태를 볼 때 | 로컬 기록은 `hatel deliveries`, Claude Code 신호는 `hatel doctor`. 보내지 않은 묶음은 이유별로 셉니다 |
| 수신기 로그를 볼 때 | macOS는 `~/Library/Logs/hatel/serve.log`, Linux는 `journalctl --user -u hatel` |
| 원장을 백업할 때 | 파일을 복사하지 않고 `sqlite3 -cmd '.timeout 10000' telemetry.db "VACUUM INTO '<새 파일>'"`을 실행합니다. `.backup`은 기록이 들어올 때마다 처음부터 다시 시작합니다 |
| 새 원장으로 시작할 때 | `hatel service --remove`로 수신기를 멈추고 `telemetry.db`를 `-wal`, `-shm` 파일과 함께 옮긴 뒤 `hatel service`를 실행합니다. 종료 신호만 보내면 서비스가 수신기를 다시 띄웁니다. 보존 기간 안의 Codex 세션은 새 원장에 다시 기록되고, 세션 누적 비용(`cost_*.jsonl`)은 그대로 남습니다 |
| 제거할 때 | `scripts/uninstall.sh`를 실행합니다. 수집한 데이터와 설정은 남습니다 |

## 개인정보와 범위

- **저장하지 않는 것**: 기본 Kind는 프롬프트 원문, 명령 출력, 임의의 도구 입력을 저장하지 않습니다.
- **저장하는 것**: 저장소 경로와 식별자가 들어가므로 원장을 민감한 데이터로 다룹니다. 해시는 익명화를 보장하지 않습니다.
- **접근 권한**: 상태 디렉터리는 소유자만 열 수 있게 만듭니다. 이미 있던 디렉터리가 다른 사용자에게 열려 있으면 `doctor`가 경고합니다.
- **실패 처리**: 훅이 기록에 실패해도 Claude Code 작업을 막지 않습니다.
- **하지 않는 일**: 범용 OTLP Collector, 추적 백엔드, 청구 원장, 생산성 평가 도구가 아닙니다. Claude Code의 [기본 모니터링](https://code.claude.com/docs/en/monitoring-usage)도 대신하지 않습니다.

## 개발

| 경로 | 내용 |
|---|---|
| `crates/core` | 스키마, 원장, 조회 라이브러리 |
| `crates/hook` | 훅 실행 파일 `hatel-hook` |
| `crates/cli` | CLI, 수신기, MCP 서버 |

소스에서 설치하려면 체크아웃에서 `bash scripts/install.sh --source`를 실행합니다. 개발 규칙은 [CLAUDE.md](CLAUDE.md), 함께 설치되는 에이전트 지침은 [SKILL.md](.claude/skills/hatel/SKILL.md)에 있습니다. 문제는 [GitHub Issues](https://github.com/junyeong-ai/hatel/issues)에 남깁니다.

## License

MIT OR Apache-2.0. See [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE).
