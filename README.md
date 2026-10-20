# hatel

[![CI](https://github.com/junyeong-ai/hatel/actions/workflows/ci.yml/badge.svg)](https://github.com/junyeong-ai/hatel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#라이선스)

> **[English](README.en.md)** | **한국어**

**Claude Code가 쓴 토큰·비용·시간을 내 노트북에서 본다.** 토큰·비용·활성 시간·도구 사용을 **프로젝트·세션·서브에이전트별로** 모읍니다 — 띄워둘 대시보드도, 가입할 SaaS도 없이. 기본적으로 데이터는 당신의 머신을 떠나지 않습니다.

```md
| tool_name | count | duration_ms | ok |
|---|---:|---:|---:|
| Bash | 4 | 5,730 | 3 |

| project | sessions | tokens | cost_usd | active_time_s | lines |
|---|---:|---:|---:|---:|---:|
| acme-api | 2 | 346,453 | 2.56 | 1,896.90 | 460 |
| acme-web | 1 | 53,201 | 0.41 | 401.70 | 76 |
```

---

## 왜 hatel인가?

- **🧩 두 신호를 하나로** — Claude Code가 내보내는 **네이티브 OpenTelemetry**(토큰·비용)와 **라이프사이클 훅**(프로젝트·프롬프트·서브에이전트)을 `session.id`로 조인. OTel 숫자엔 "어느 프로젝트"가 없는데, hatel이 그걸 채웁니다.
- **📦 제로 인프라** — 작은 바이너리 둘(수신기 + 훅)이 전부인 로컬 OTLP 수집기. 도커도, 대시보드도, 외부 의존도 없음.
- **🔒 프라이버시 우선** — 프롬프트는 *길이만*, 도구는 *이름만* 저장(`Skill` 호출은 불러온 스킬 이름까지. 본문과 그 밖의 인자는 저장 안 함). 기본적으로 전부 로컬에만.
- **🧱 확장 가능** — TOML 한 장으로 커스텀 지표 추가(코드·재컴파일 없음). CI·배포·게이트 결과도 `emit` 한 줄로 기록.
- **🔌 사내 컬렉터 앞에 끼우기** — 기존 OTLP 컬렉터를 그대로 두고, hatel이 앞에 앉아 프로젝트 라벨을 주입해 전달.

---

## 작동 원리 (60초)

Claude Code는 **이미** 두 가지를 흘려보냅니다. hatel은 그 둘을 한 곳에서 합칠 뿐입니다:

```mermaid
flowchart LR
  subgraph CC["Claude Code"]
    M["① 네이티브 OpenTelemetry<br/>토큰 · 비용 · 활성시간 · 코드 라인"]
    H["② 라이프사이클 훅<br/>프로젝트(cwd) · 세션 시작 · 프롬프트<br/>도구 · 서브에이전트 · 명령 · 메모리"]
  end
  M -->|"OTLP/HTTP (push)"| R["hatel<br/>수신기"]
  H -->|"이벤트마다"| K["hatel-hook"]
  K --> IDX[("Kind 원장 +<br/>세션 인덱스")]
  R -->|"session.id 로 조인"| IDX
  R --> OUT["라이브 뷰 · 리포트"]
  R -.->|"선택: enriched 전달"| CORP["사내 컬렉터"]
```

| | 무엇을 주나 | 왜 필요한가 |
|---|---|---|
| **① 네이티브 OTel** (push) | 토큰·비용·활성시간·라인, 서브에이전트 귀속(`agent.name`) | 정확한 숫자. 단, 와이어에 **프로젝트가 없음** |
| **② 훅** (event) | 프로젝트(`cwd`), 세션 시작과 재개 비용, 프롬프트 크기, 메모리 로드, 도구 호출, 서브에이전트, 압축 | "어느 프로젝트·무슨 일"의 맥락 |

> **핵심**: ①의 숫자엔 프로젝트 라벨이 없습니다. hatel이 ②의 세션→프로젝트 매핑을 `session.id`로 조인해 **프로젝트별 귀속**을 만듭니다. 그래서 `acme-api`가 토큰을 얼마 썼는지가 한 줄로 나옵니다.

두 개의 작은 바이너리가 이 일을 합니다:

| 바이너리 | 역할 |
|---|---|
| `hatel-hook` | `settings.json` 훅에 연결. stdin으로 이벤트 하나를 읽어 매핑·기록 후 종료. async 런타임 없음. |
| `hatel` | 수신기(`serve`), 리포트, `init`, `service`, `doctor`, `kinds`, `emit`, MCP 서버(`mcp`). |

---

## 빠른 시작

```sh
# 1) 설치 — 프리빌트 바이너리(수신기+훅)와 스킬. Rust 불필요
curl -fsSL https://raw.githubusercontent.com/junyeong-ai/hatel/main/scripts/install.sh | bash

# 2) Claude Code에 연결 — settings.json에 텔레메트리 env + 훅을 멱등 병합
hatel init
hatel doctor            # 연결이 제대로 됐는지 검증 (초록 ✓ 확인)

# 3) 수신기 실행 — 항상 켜두려면 `hatel service` (아래 참고)
hatel serve --all

# 4) Claude Code를 평소처럼 쓴 뒤, 리포트 보기
hatel report --window 30d
```

> 💡 설치하면서 바로 연결하려면 `... | bash -s -- --wire` — 서비스·MCP 등록까지 한 번에 하려면 `--wire --service --mcp`. 특정 버전 고정은 `HATEL_VERSION=<version>`. 나중에 제거는 `scripts/uninstall.sh`(모은 데이터와 `config.toml`은 그대로 남음).

> ⚠️ **비용·토큰은 수신기가 켜져 있을 때만** 잡힙니다(네이티브 OTel은 push 전용). 끄고 켜는 걸 잊지 않으려면 `hatel service`로 백그라운드 상시 실행하세요([항상 켜두기](#항상-켜두기-무중단-수집)).

---

## 실제로 무엇을 보나

세 명이 `acme-api`·`acme-web`를 작업한 뒤 `hatel report --window 30d` 결과입니다(예시):

```md
# hatel — rolling 30d

## prompt — by session_id, ranked by count

| session_id | count |
|---|---:|
| a1b2c3d4 | 2 |
| e5f6a7b8 | 1 |

## session — by source, ranked by estimated_cache_write_usd

| source | count | estimated_cache_write_usd | context_tokens |
|---|---:|---:|---:|
| resume | 12 | 5.04 | 487,220 |
| fork | 2 | 0.71 | 71,026 |
| startup | 4 | 0 | 0 |

## subagent — by agent, ranked by count

| agent | count |
|---|---:|
| Explore | 2 |
| code-reviewer | 1 |

## tool — by tool_name, ranked by duration_ms

| tool_name | count | duration_ms | ok |
|---|---:|---:|---:|
| Bash | 4 | 5,730 | 3 |
| Edit | 4 | 1,360 | 4 |
| Grep | 1 | 760 | 1 |
| Read | 2 | 215 | 2 |

## cost — by project, ranked by cost_usd

| project | sessions | tokens | cost_usd | active_time_s | lines |
|---|---:|---:|---:|---:|---:|
| acme-api | 2 | 346,453 | 2.56 | 1,896.90 | 460 |
| acme-web | 1 | 53,201 | 0.41 | 401.70 | 76 |
```

**읽는 법:**

- 모든 섹션은 자신의 축을 밝힙니다 — **`by <차원>, ranked by <측정값>`**. 그 섹션이 답하는 질문이며, 양쪽 다 `--group-by` / `--sort-by`로 바꿀 수 있습니다.
- **`tool`** 섹션은 도구별 호출 수·총 소요 ms·성공 수입니다. `Bash | 4 | 5,730 | 3` = Bash를 4번 호출, 합 5.73초(평균 ~1.4초), 4번 중 3번 성공 → **평균 지연과 성공률**이 한 행에서 나옵니다. `--group-by agent_id`는 위임된 호출을 갈라 보여주고(값이 없는 행이 메인 에이전트입니다), `--group-by prompt_id`는 한 요청이 유발한 작업량을 묶습니다.
- **`session`** 섹션은 컨텍스트를 세운 시점을 셉니다 — `startup` 외에 `resume`·`fork`·`clear`·`compact`가 모두 기존 대화에서 `SessionStart`를 다시 일으키므로, 한 세션이 여러 번 집계됩니다. `resume`·`fork`의 측정값은 다음 요청에서 컨텍스트를 캐시에 쓸 때의 **추정 비용**입니다(Claude Code 2.1.251 이상). 실제 지출과 다르므로 OTel 비용에 더하지 않습니다. `cache_likely_expired`는 예상 캐시 만료 여부입니다.
- **`cost`** 섹션은 네이티브 OTel 스냅샷을 프로젝트별로 롤업합니다. `--format json`은 세션별 원본 행을 그대로 유지하므로, 자체 기록과 조인할 수 있습니다.
- **`memory`** 섹션은 어떤 지침 파일이 컨텍스트에 들어왔는지를 저장소 안 경로(저장소 밖이면 홈 아래는 `~/…`, 나머지는 절대 경로)로 보여줍니다. 두 저장소의 같은 경로는 `--project`나 `--group-by project`를 더하기 전까지 한 행으로 합쳐집니다. 컨텍스트를 다시 세우면(`session_start`, `compact`) 모든 파일이 다시 알려지고, @-import된 파일은 `parent_file_path`를 가진 `include`로 알려집니다. 파일 접근이 일으킨 로드는 그 파일(`trigger_file_path`)을 싣고, 컨텍스트가 이미 가진 파일은 건너뛰므로 로드 기록이 없다고 파일이 없었던 것은 아닙니다. `prompt_id`는 로드가 일어난 시점에 마지막으로 제출된 프롬프트입니다.
- **`command`** 섹션은 명시적으로 호출한 슬래시 명령과 스킬입니다. 모델이 스스로 불러온 스킬은 확장을 일으키지 않으므로 여기 없고, `--kind tool --filter tool_name=Skill --group-by skill`이 그 이름을 보여주며, 실패한 호출도 함께 셉니다.
- **`prompt`·`subagent`**는 **훅**에서 — 세션당 프롬프트 수와 에이전트별 실행 수입니다. 서브에이전트는 턴이 끝날 때마다 종료 이벤트를 내므로, `subagent`는 행마다 서로 다른 `agent_id`를 세며, ID 없는 기록은 각각 셉니다. `agent`는 이벤트의 `agent_type`이며, 평범한 서브에이전트는 선언된 유형, 팀메이트는 붙여준 이름입니다. `(empty)`는 빈 문자열(`key: ""`), `—`는 필드 누락(`key: null`)이며, 어느 쪽도 에이전트 유형이나 도구 사용 여부의 증거가 아닙니다. Claude Code의 내부 에이전트(prompt suggestion, `/btw` 부수 질문)도 `SubagentStop`을 내고, 그때 `agent_type`은 세션의 에이전트 이름이거나 빈 문자열입니다([hooks](https://code.claude.com/docs/en/hooks.md)). `hatel report --kind subagent --filter agent=`는 빈 문자열 행만 셉니다. 이름 있는 행에도 내부 에이전트가 섞일 수 있으므로, 라벨만으로 띄운 서브에이전트 수를 분리할 수는 없습니다.

> 윈도우에 기록이 없는 Kind는 표 대신 그 사실을 적고, 기록이 아예 없는 Kind도 같은 방식으로 나열됩니다(위에서는 줄였습니다). 아직 아무 데이터도 없다면 수신기를 켜고 Claude Code를 한 번 돌리면 채워집니다([문제 해결](#문제-해결) 참고).

### 라이브 뷰 — `hatel serve`

수신기를 켜두면 세션별·**서브에이전트별** 실시간 롤업이 갱신됩니다:

```text
$ hatel serve --all
hatel receiver on http://127.0.0.1:4318 (all projects) — point OTEL_EXPORTER_OTLP_ENDPOINT here; Ctrl-C to stop

=== hatel (live) ===
session  project                 tokens     cost$ active_s  lines prompts skills decisions
a1b2c3d4 acme-api                248913    1.8423   1284.6    342       2      0         5
  └ Explore                        142035    1.0512
  └ main                           106878    0.7911
e5f6a7b8 acme-api                 97540    0.7218    612.3    118       1      0         3
```

> 들여쓴 `└` 행은 **에이전트 이름·요청 범주별 토큰·비용**입니다. `agent.name`이 있으면 그 이름을, 없으면 `main` 같은 `query_source`를 씁니다(아래 `by_agent` 설명 참고).

### 머신 판독용 JSON — `--format json`

대시보드·스크립트·AI 에이전트가 그대로 파싱:

```sh
hatel report --window 30d --kind tool --top 1 --format json
```

```json
{
  "cost": [],
  "filters": [],
  "kinds": [
    {
      "group_by": "tool_name",
      "groups": [
        {
          "count": 4,
          "key": "Bash",
          "sums": [
            {
              "name": "duration_ms",
              "sum": 5730.0
            },
            {
              "name": "ok",
              "sum": 3.0
            }
          ]
        }
      ],
      "identity": "tool_use_id",
      "kind": "tool",
      "project_scope": "unrestricted",
      "retained_since": "2026-09-27T01:00:27.289564Z",
      "sort_by": "duration_ms"
    }
  ],
  "project": null,
  "top_n": 1,
  "unreadable_kinds": null,
  "window": "30d"
}
```

> 비용은 Claude Code의 추정치이며 실제 청구액과 다를 수 있습니다. 비용 스냅샷의 `--window`는 마지막 수신 시각으로 세션을 고릅니다. 선택된 세션의 누적 비용이며 그 기간에 발생한 지출만을 계산한 값은 아닙니다.

> 키는 알파벳 순으로 직렬화됩니다. 위는 `--top 1`로 `Bash` 그룹만 남겼고, 기본값(상위 5)이면 `Edit·Grep·Read`가 같은 형태로 이어집니다. 그 차원의 값을 아예 싣지 않은 기록의 그룹은 `key`가 `null`입니다(텍스트·마크다운 뷰의 `—` 행). 필드가 없는 것과 어떤 값이 있는 것을 글자가 아니라 모양으로 구분할 수 있습니다. `retained_since`는 그 Kind에서 아직 보관 중인 가장 오래된 기록의 시각입니다(`--project`를 주면 그 프로젝트의 기록 중에서 고르고, 남은 기록이 없으면 `null`). 보존 기간이 저장소를 뒤에서부터 잘라 내므로, 그보다 앞서 시작하는 구간은 전부 측정된 것이 아니며 읽는 쪽은 그 빈 앞부분을 침묵으로 읽지 말고 그렇게 말해야 합니다. `unreadable_kinds`가 `null`이 아니면 **로드된 스키마가 선언하지 않는 Kind가 원장에 있다**는 뜻입니다 — 이 집계는 수집된 것보다 적게 답한 것이고, 이름과 고칠 위치가 거기 실려 옵니다([커스텀 지표](#커스텀-지표-플러그인) 참조).

전체 리포트(`--kind` 없이)의 `cost` 행에는 합계와 함께 세 가지 분해가 직렬화됩니다 — `tokens_by_type`(`input`/`output`/`cacheRead`/`cacheCreation` — 캐시 적중 회계), `by_model`(모델별 토큰·비용), `by_agent`(에이전트 이름·요청 범주별 토큰·비용). `tokens_by_type`과 `by_model`에서 해당 속성이 없는 시리즈는 `(unattributed)`에 기록됩니다. `by_agent`의 라벨은 `agent.name`이고, 그 속성이 없으면 요청을 낸 범주인 `query_source`(`main`·`subagent`·`auxiliary`)입니다. 둘 다 없을 때만 `(unattributed)`입니다. Claude Code는 이름 있는 서브에이전트 유형이 낸 요청이 아니면 `agent.name`을 붙이지 않으며, `auxiliary`에 어떤 요청이 드는지는 문서에 없습니다([monitoring-usage](https://code.claude.com/docs/en/monitoring-usage.md)). 분해가 도입되기 전에 기록된 세션은 빈 객체(`{}`)로 나옵니다(기록되지 않았다는 사실 그대로). upstream이 `agent.name`을 `custom`으로 가리면 여러 커스텀 에이전트 유형의 비용이 한 버킷에 합쳐질 수 있습니다.

### MCP 서버 — `hatel mcp`

AI 에이전트에게는 stdout 파싱 대신 **타입 있는 MCP 도구**가 있습니다 — `report`·`kinds`·`doctor`·`emit`을 stdio MCP 서버로 노출하며, 읽기 도구 셋은 해당 CLI JSON 출력(`--format json`/`--json`)과 동일한 JSON을, `emit`은 기록 결과(드롭된 필드 경고 포함)를 텍스트로 반환합니다:

```sh
claude mcp add hatel -- hatel mcp
```

---

## 명령어

| 명령 | 용도 |
|---|---|
| `serve [--port 4318] [--all] [--project N] [--wait]` | OTLP/HTTP 수신기 + 세션별 라이브 롤업(서브에이전트가 돌면 토큰·비용 분해 포함). `--wait`는 다른 프로세스가 포트나 저장소의 락을 쥐고 있으면 끝나지 않고 풀릴 때까지 기다림(서비스가 이렇게 실행). |
| `report [--window 30d] [--format md\|text\|json] [--project N] [--kind K] [--top K] [--group-by F] [--sort-by M] [--filter f=v]` | 롤링 윈도우 집계 — 그룹별 레코드 수와 각 Kind `measures`의 합, 그리고 비용 스냅샷. |
| `init [--scope user\|project\|local] [--print] [--remove] [--insert [--mode raw\|enriched]]` | `settings.json`에 텔레메트리 env + 훅을 연결/해제 — 멱등·비파괴·원자적. |
| `service [--restart] [--remove] [--print]` | 수신기를 launchd/systemd 사용자 서비스로 설치·재시작·제거(`serve --all --wait` 실행, 무중단 수집). |
| `doctor [--json]` | 연결을 검증하고 정책 공백을 정직하게 보고 — `--json`은 같은 findings를 기계 판독용으로. |
| `kinds [--json]` | 등록된 Kind(코어+플러그인) 목록 — 그리고 원장에 있으나 어떤 스키마도 선언하지 않는 Kind. |
| `emit <kind> [key=value...] [--json OBJ]` | 등록된 Kind에 도메인 신호 하나 기록 — 커스텀 지표의 프로그래밍 경로. |
| `mcp` | `report`·`kinds`·`doctor`·`emit`을 타입 있는 MCP 도구로 노출하는 stdio 서버(에이전트용). |

### `report` — 롤링 윈도우 집계

```sh
hatel report --window 30d                          # 전체(기본 markdown) — 위 예시
hatel report --window 7d  --format text            # 터미널용 텍스트
hatel report --window 30d --project acme-api       # 한 프로젝트만
hatel report --window 30d --kind tool              # 한 Kind만(비용 섹션 생략)
hatel report --window 30d --kind tool --top 0      # 그룹 전체(기본 상위 5)
hatel report --window 30d --kind tool --filter tool_name=Bash   # 필드 일치만
hatel report --window 30d --kind ci_check --group-by date       # 다른 차원으로 묶기
hatel report --window 30d --kind ci_check --sort-by failures    # 다른 측정값으로 순위
hatel report --window 30d --format json            # 대시보드/스크립트용
```

`--project acme-api` 예시 출력:

```text
$ hatel report --window 30d --project acme-api --format text
=== hatel — rolling 30d — project acme-api ===

command — by command_name, ranked by count
  (no records in this window)

compaction — by session_id, ranked by count
  (no records in this window)

memory — by file_path, ranked by count
  (no records in this window)

prompt — by session_id, ranked by count
                      session_id  count
  ██████████████████  a1b2c3d4        2
  █████████░░░░░░░░░  e5f6a7b8        1

session — by source, ranked by estimated_cache_write_usd
  (no records in this window)

subagent — by agent, ranked by count
                      agent          count
  ██████████████████  Explore            2
  █████████░░░░░░░░░  code-reviewer      1

tool — by tool_name, ranked by duration_ms
                      tool_name  count  duration_ms  ok
  ██████████████████  Bash           4        5,730   3
  ███░░░░░░░░░░░░░░░  Edit           3        1,020   3
  ██░░░░░░░░░░░░░░░░  Grep           1          760   1
  ░░░░░░░░░░░░░░░░░░  Read           1          110   1

cost — by project, ranked by cost_usd
                      project   sessions   tokens  cost_usd  active_time_s  lines
  ██████████████████  acme-api         2  346,453      2.56       1,896.90    460
```

> `--filter field=value`는 `--kind`와 함께 쓰며 반복 가능(모두 일치해야 함). redact 필드는 *원래 값*으로 조회됩니다(저장된 해시와 동일하게 해싱해 매칭 — 원본은 디스크에 닿지 않음).

`project`를 기록하지 않는 Kind는 프로젝트 스코프로 선택할 수 없으며, 빈 표 대신 그 사실을 적습니다 — "이 스코프 밖"은 "아무 일도 없었음"이 아닙니다.

프로젝트는 체크아웃이 아니라 저장소입니다: linked worktree에서 한 작업은 그 저장소에 귀속되므로, 스펙 브랜치의 사용량이 브랜치 이름의 프로젝트가 아니라 원래 프로젝트 합계로 들어갑니다. 저장소 밖의 작업에는 프로젝트가 아예 없습니다 — 디렉터리는 프로젝트가 발견된 장소일 뿐 프로젝트 자체가 아니므로, 그런 세션은 실행된 디렉터리 이름의 프로젝트가 아니라 프로젝트 라벨 없이 기록됩니다.

### `serve` — 수신기 + 라이브 뷰

```sh
hatel serve            # 현재 프로젝트만 (cwd로 판단)
hatel serve --all      # 이 컬렉터를 공유하는 모든 프로젝트
hatel serve --project acme-api   # 특정 프로젝트(라벨)만
```

수신기는 **단일-writer 데몬**입니다: state 디렉터리에 advisory 락을 잡아 같은 디렉터리의 두 번째 수신기는 즉시 물러나고, `--wait`로 실행한 것은 락이 풀릴 때까지 기다립니다(비용 스냅샷의 writer는 정확히 하나). `GET /healthz`는 실행 중인 빌드와 그 수신기가 읽은 설정 파일, 쓰는 저장소를 답합니다(`{"config":"/home/you/.config/hatel/config.toml","service":"hatel","storage":{"retention_days":90,"sink":"jsonl","state_dir":"/home/you/.local/state/hatel"},"version":"0.21.0"}`) — `doctor`가 자기 빌드·설정 파일·저장소와 견주는 값입니다. 항상 `200`을 답합니다 — 상태는 "본문을 *수신*했음"을 뜻하지 이 빌드가 디코드했는지가 아니라서, 로컬 뷰가 못 읽는 raw 본문도 전달이 성공하고 OTLP 클라이언트는 재시도하지 않습니다(재시도는 delta 카운트를 부풀림).

### `init` — Claude Code에 연결

```sh
hatel init                 # ~/.claude/settings.json (모든 프로젝트)
hatel init --scope local   # .claude/settings.local.json (이 레포, 개발자별)
hatel init --print         # 쓰지 않고 블록만 출력(managed/org 설정용)
hatel init --remove        # 깔끔히 해제(네이티브 텔레메트리 env는 남김)
```

`init`은 **로드된 Kind가 소비하는 이벤트만** 연결합니다(세션→프로젝트 인덱스를 위해 `SessionStart`는 항상). 어떤 Kind도 바인딩하지 않는 이벤트는 연결되지 않으므로, 훅이 기록 없이 실행되는 일이 없습니다. 배선은 `async`라 도구 호출이 기록을 기다리지 않습니다 — 수집 공백은 `hatel doctor`가 알려주는 자리입니다.

네이티브 텔레메트리는 시작 셸 환경, 사용자 `~/.claude/settings.json`의 `env` 또는 관리 설정에 구성합니다. Claude Code 2.1.282 이상은 project/local 설정의 exporter 활성화·목적지 변수를 무시하므로, `init --scope project/local`은 훅만 연결합니다. `OTEL_*` 변수는 훅 서브프로세스에 **전달되지 않습니다**([Claude Code 설정 정책](https://code.claude.com/docs/en/settings-reference#variables-claude-code-ignores-in-env)). `doctor`는 이 프로세스의 환경과 설정을 확인하며 다른 세션의 시작 환경은 볼 수 없습니다. 사용자·관리 설정의 전체 형태:

```jsonc
{
  "env": {
    "CLAUDE_CODE_ENABLE_TELEMETRY": "1",
    "OTEL_METRICS_EXPORTER": "otlp",
    "OTEL_LOGS_EXPORTER": "otlp",
    "OTEL_EXPORTER_OTLP_PROTOCOL": "http/json",
    "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:4318"
  },
  "hooks": {
    "SessionStart":        [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "UserPromptExpansion": [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "PostToolUse":         [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "PostToolUseFailure":  [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "UserPromptSubmit":    [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "SubagentStop":        [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "InstructionsLoaded":  [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}],
    "PreCompact":          [{"hooks":[{"async":true,"command":"hatel-hook","type":"command"}]}]
  }
}
```

> `http/json`이 필요합니다(수신기는 JSON OTLP 인코딩을 디코드하므로 protobuf 의존이 없습니다). 위에선 가독성을 위해 `command`를 짧은 이름으로 적었지만, `hatel init`은 `hatel` 옆의 `hatel-hook` **절대경로**를 씁니다 — `PATH` 의존 없이 spawn되도록.

### `doctor` — 연결 진단

`doctor`는 추측하지 않고 정직하게 보고합니다 — 신호가 빠지면 빠졌다고 말하고 그 결과를 설명합니다:

```text
$ hatel doctor
hatel doctor

settings files:
  user     found                  /home/you/.claude/settings.json
  project  absent                 /home/you/src/acme-api/.claude/settings.json
  local    absent                 /home/you/src/acme-api/.claude/settings.local.json
  managed  absent                 /etc/claude-code/managed-settings.json

native telemetry (settings.json env + this process):
  ✓ CLAUDE_CODE_ENABLE_TELEMETRY=1 (from user)
  ✓ OTEL_METRICS_EXPORTER=otlp (from user)
  ✓ OTEL_LOGS_EXPORTER=otlp (from user)
  ✓ metrics OTLP endpoint=http://127.0.0.1:4318 (from user)
  ✓ logs OTLP endpoint=http://127.0.0.1:4318 (from user)
  ✓ OTEL_EXPORTER_OTLP_PROTOCOL=http/json (from user)
  ✓ session.id included in metrics (default on)

receiver:
  ✓ receiver at 127.0.0.1:4318 is this build (0.21.0)

hooks:
  ✓ all 8 lifecycle events invoke `hatel-hook`
  ✓ wired hook `/home/you/.local/bin/hatel-hook` is this build (0.21.0)

storage:
  ✓ state dir writable: /home/you/.local/state/hatel
  • no plugin schemas configured (/home/you/.config/hatel/config.toml)

export:
  • http://collector.acme.internal:4318 (enriched, only: acme-api, acme-web, 1 header(s))
  ⚠ egress forwards the raw OTLP stream off this host — hatel does not redact it
  ✓ OTel is routed through this receiver — export has a stream to forward
```

> `receiver:` 섹션은 신호가 로컬 수신기로 향할 때 나타나며, 수신기에 직접 물어봅니다(OTLP 포트의 `GET /healthz`). 아무것도 듣지 않으면 네이티브 메트릭·로그가 버려지고 있는 것입니다. 수신기는 시작할 때의 바이너리와 설정을 계속 쓰므로, 업그레이드 뒤, 재시작하지 않은 `config.toml` 편집 뒤, 또는 `HATEL_CONFIG`·`XDG_*` 디렉터리·저장 변수를 한쪽에만 둔 경우에 다른 빌드로 답하거나 이 프로세스와 다른 설정 파일을 읽거나 다른 저장소에 쓰는 수신기를 알립니다. `export:` 섹션은 export가 설정됐을 때만 나타납니다. 그리고 `doctor`는 마지막에 `hatel init`이 쓰는 것과 **동일한 참조 설정 블록**(managed/org 설정에 붙여넣기용)도 출력하는데, 위 [`init`](#init--claude-code에-연결) 블록과 같아 여기선 줄였습니다.

`hatel doctor --json`은 같은 findings를 안정된 JSON으로 출력합니다 — 섹션별 `findings`가 `status`(`ok`/`fail`/`warn`/`note`)와 `message`를 갖고, 최상위 `ok`와 exit code의 의미(하드 요구 실패 시에만 non-zero)는 사람용 출력과 동일합니다.

### `emit` / `kinds`

```sh
hatel kinds                                         # 등록된 Kind와 필드
hatel emit ci_check check=lint runs:=14000 failures:=3 project=acme-api   # 도메인 신호 기록
```

`hatel kinds` 출력(코어):

```text
$ hatel kinds
command        group_key=command_name fields=[command_name, project, prompt_id, session_id]
compaction     group_key=session_id   fields=[project, prompt_id, session_id, trigger]
memory         group_key=file_path    fields=[file_path, load_reason, memory_type, parent_file_path, project, prompt_id, session_id, trigger_file_path]
prompt         group_key=session_id   fields=[project, prompt_id, prompt_len, session_id]
session        group_key=source       fields=[cache_likely_expired, context_tokens, estimated_cache_write_usd, project, session_id, since_last_response_s, source]
subagent       group_key=agent        fields=[agent, agent_id, project, prompt_id, session_id] identity=agent_id
tool           group_key=tool_name    fields=[agent_id, duration_ms, ok, project, prompt_id, session_id, skill, tool_name, tool_use_id] identity=tool_use_id
```

원장에 있으나 어떤 로드된 스키마도 선언하지 않는 Kind가 있으면 목록 뒤에 한 줄이 더 붙습니다 — 질문한 것("무엇을 조회할 수 있나")에 대한 정직한 답의 나머지 절반입니다. `--json`은 같은 사실을 `{ "kinds": [...], "unreadable_kinds": { "expires_by": "...", "names": [...], "plugin_source": "..." } }`로 내고, 공백이 없으면 `unreadable_kinds`는 `null`입니다:

```text
$ hatel kinds
...
tool           group_key=tool_name    fields=[agent_id, duration_ms, ok, project, prompt_id, session_id, skill, tool_name, tool_use_id] identity=tool_use_id

the ledger holds team.deploy, which no loaded schema declares — those records stay uncountable until a plugin that declares them is listed in /home/you/.config/hatel/config.toml; if nothing writes them again, a running receiver removes the last of them by 2026-12-27
```

---

## 다른 컬렉터로 전달 (export)

수신기는 받은 것을 하나 이상의 **다운스트림 OTLP/HTTP 컬렉터**로 전달할 수 있습니다. hatel과 사내 컬렉터 중 택일할 필요가 없습니다 — hatel이 앞에 앉아 tee 합니다.

```mermaid
flowchart LR
  CC["Claude Code"] -->|"http/json"| R["hatel<br/>127.0.0.1:4318"]
  R --> L["로컬 뷰 + 리포트<br/>(머신에 머묾)"]
  R -->|"enriched: + project 라벨"| CORP["사내 컬렉터"]
  R -->|"raw: 바이트 그대로"| ARC["아카이브 백엔드"]
```

`config.toml`(`$HATEL_CONFIG`, 없으면 `~/.config/hatel/config.toml` 또는 플랫폼 등가)에 목적지를 설정합니다. `[[export]]` 하나가 한 목적지 + 거기로 갈 때 적용할 변환입니다:

```toml
[[export]]
endpoint = "http://collector.corp:4318"   # /v1/metrics, /v1/logs 가 자동 추가됨
mode = "enriched"                            # raw | enriched
headers = { authorization = "…" }            # 예: 다운스트림 인증(값은 로깅 안 함)
exclude_projects = ["scratch"]               # 이 프로젝트만 빼고 전부 전달…
# projects = ["acme-api", "acme-web"]        # …또는 이것만 허용(둘 다는 불가)
# timeout_ms = 5000
```

- **`raw`** — 들어온 OTLP를 바이트 그대로 전달(프로토콜 무관, protobuf 본문도 tee).
- **`enriched`** — `session.id`로 조인한 `project` 라벨을 각 datapoint/record에 주입 → 다운스트림이 raw OTel엔 구조적으로 없는 **프로젝트별 귀속**을 얻습니다. 변환하려면 `http/json` 스트림 필요. 세션을 모르는 datapoint는 그대로 전달(라벨을 절대 지어내지 않음).
- **`projects` / `exclude_projects`** — 특정 프로젝트를 목적지에서 가리기(허용-목록 또는 제외-목록, 둘 중 하나). 라벨(저장소 basename) 또는 키(파일 시스템이 심볼릭 링크를 따라가 푼 저장소 절대 경로)로 매칭. 프로젝트를 아직 못 푼 배치는 **fail-closed**(필터 목적지로 전달 안 함) — 개인 프로젝트가 startup race에 사내 컬렉터로 새지 않습니다.

> **egress는 redact되지 않습니다.** `raw`/`enriched`는 전체 OTLP 본문을 호스트 밖으로 보냅니다. hatel의 allow-list/해싱은 *훅 원장*에 적용되지 *이 egress*엔 아닙니다. export가 설정되면 `doctor`가 이를 상시 경고로 출력합니다. Claude Code에서 본문 수집을 켰다면 그 본문도 전달될 수 있습니다.

### 기존 컬렉터 앞에 hatel 끼우기

Claude Code의 endpoint가 이미 사내 컬렉터를 가리킨다면, 한 명령으로 그걸 잡아 export 타깃으로 만들고 Claude Code를 hatel로 재지정합니다 — 컬렉터는 유지, hatel은 추가:

```sh
hatel init --insert                 # 현재 endpoint를 enriched 타깃으로 잡고 CC 재지정
hatel init --insert --mode raw      # …바이트 그대로 전달
```

endpoint가 **managed-locked**라 재지정 불가면 `doctor`가 명확히 알려줍니다(이 경우 훅 원장만 사용 가능).

---

## 커스텀 지표 (플러그인)

플러그인은 **TOML 스키마 파일** 하나입니다 — 코드도, 재컴파일도 없습니다. 코어와 같은 로더로 Kind(그리고 선택적 훅 바인딩)를 추가합니다. `config.toml`의 `plugins`에 나열하면, 기록하는 훅과 조회하는 리포트가 **같은 Kind 집합**을 봅니다:

```toml
plugins = ["schemas/team.toml"]   # 상대 경로는 config.toml 자신의 디렉터리 기준
```

`HATEL_PLUGINS`는 한 프로세스에 한해 이 목록을 대체합니다(여러 개면 OS 경로 구분자) — 그렇게 등록한 Kind는 그 변수 없이 실행한 명령엔 보이지 않으므로, 지속적인 등록은 `config.toml`에 합니다.

로드된 스키마 중 어느 것도 선언하지 않는 Kind가 원장에 있으면 — 수집은 됐지만 아무도 읽을 수 없는 기록 — **읽기 경로 전부가** 그 사실을 함께 답합니다: `doctor`의 findings, `kinds`의 마지막 줄과 `--json`의 `unreadable_kinds`, 모든 리포트의 `unreadable_kinds`, 그리고 그 Kind를 `--kind`로 물었을 때의 에러. 부분 레지스트리가 완전한 것처럼 답하지 않게 하는 것이고, 각 메시지는 스키마를 등록할 위치까지 이름으로 지목합니다:

```text
$ hatel report --kind team.deploy
report: unknown kind "team.deploy" (registered: command, compaction, memory, prompt, session, subagent, tool) — it has records in the ledger, but no loaded schema declares it; list its plugin in /home/you/.config/hatel/config.toml
```

Kind당: `fields`(단일 allow-list), `group_key`(리포트가 묶는 필드), `measures`(리포트가 **합산**하는 숫자 필드 — 첫 번째가 정렬 기준), `redact`(저장 전 해싱), `identity`(여러 기록이 한 실체를 가리킬 때 그 실체를 식별하는 필드 — 리포트가 기록이 아니라 실체를 셉니다).

커스텀 Kind는 **신호가 어디서 나오는지**에 따라 두 경로 중 하나로 채웁니다(한 Kind엔 writer 하나 — 둘 다면 이중 집계):

**1) 훅 바인딩** — Claude Code 라이프사이클에서 유도 가능한 신호, 코드 없음:

```toml
[[kind]]
name = "team.deploy"
fields = ["session_id", "project", "service", "ok"]
group_key = "service"

[[binding]]
event = "PostToolUse"
kind = "team.deploy"
map.session_id = { from = "session_id" }
map.service    = { from = "tool_name" }
map.ok         = { from = "tool_response", present = true }
```

> 필드맵 변환: `from`(패스스루; 리스트면 순서대로 시도; `/tool_input/skill` 같은 JSON Pointer는 중첩 값을 읽음), `capture`(정규식 그룹 1), `len`(문자열 길이), `present`(존재 여부 bool), `basename`(경로 마지막 조각), `repo_path`(세션이 도는 저장소 체크아웃 기준 상대 경로; 그 밖이면 홈 아래는 `~/…`, 나머지는 그대로), `const`. `when = { tool_name = "Skill" }`은 소스 값이 일치하는 이벤트에만 필드를 씁니다. 적용 안 되는 변환은 필드를 생략 — 절대 지어내지 않습니다. 바인딩이 `git_branch`를 소스나 조건으로 읽을 때만 훅이 `.git/HEAD`를 읽어(서브프로세스 없음) `map.spec_slug = { from = "git_branch", capture = "^spec/(.+)$" }` 같은 슬러그 유도가 가능합니다.

**2) `emit`** — Claude Code 이벤트가 *아닌* 도메인 신호(스펙-게이트 결정, 룰-체크 롤업, 배포 결과). 당신의 도구가 직접 기록:

```sh
# key=value 는 문자열, key:=value 는 JSON(숫자·bool·배열)
hatel emit ci_check check=lint date=2026-06-09 runs:=14000 failures:=3 project=acme-api
# 또는 --json 으로 객체 통째로, 혹은 stdin 파이프
echo '{"check":"lint","runs":14000,"project":"acme-api"}' | hatel emit ci_check
```

`emit`은 Kind를 검증하고 같은 allow-list·redaction을 적용해 활성 sink에 씁니다. Kind가 받지 않는 필드는 드롭하되 **허용 필드 목록과 함께 stderr로 경고** — 오타가 바로 드러납니다:

```text
$ hatel emit ci_check check=lint runs:=14000 failurez:=3
emit: ci_check does not accept ["failurez"] (dropped) — accepted fields: actor, check, date, failures, project, runs
```

언어 무관(어떤 프로젝트·언어든 바이너리를 호출). 훅과 달리 `emit`은 cwd로 프로젝트를 추측하지 **않습니다**(스케줄러·CI가 어디서든 돌 수 있어 추측은 오귀속). 크로스-프로젝트 분석에는 원하는 귀속(`project`, 슬러그, 조직)을 페이로드 필드로 넣으세요. `plugins/example.toml`이 동작 예제입니다.

---

## 저장소 & 설정

저장의 두 면이 하나의 추상화(sink)를 거칩니다 — emitter는 sink로 쓰고, `report`는 같은 백엔드로 읽습니다(리포트는 SQLite든 JSONL이든 동일하게 소비):

- **`jsonl`**(기본) — Kind당 append-only 파일 하나, 10MiB(`rotate_bytes`)가 되거나 가장 오래된 기록이 보존 기간의 1/10을 넘기면 회전. git 친화·grep 가능·의존성 0.
- **`sqlite`** — 임베디드, WAL, `(kind, ts)` 인덱스 — 윈도우 읽기를 SQL에서 필터.

상태는 기본적으로 XDG state 디렉터리(`~/.local/state/hatel` 또는 플랫폼 등가)에 저장되고, `[storage]`의 `state_dir`로 옮길 수 있습니다. 세션 인덱스와 비용 스냅샷은 sink와 무관하게 항상 거기 기록됩니다(수신기가 프로젝트 없는 OTel 데이터를 귀속하려면 인덱스가 필요).

저장 방식은 `config.toml`의 `[storage]`에 설정합니다. 훅·수신기·`report`가 모두 이 파일을 읽으므로, 각자 어디서 시작됐든(Claude Code, 서비스 관리자, 셸) 같은 저장소에 쓰고 같은 저장소를 읽습니다. 수신기는 이 파일을 시작할 때 읽으므로 고친 뒤에는 `hatel service --restart`로 재시작합니다. 삭제만은 예외입니다: 수신기는 무엇이든 지우기 전에 파일을 다시 읽어 파일이 지금 보존하는 기록을 남기고, 파일을 읽을 수 없는 동안에는 아무것도 지우지 않으므로, 늘린 `retention_days`는 재시작 전에도 기록을 지킵니다. 빠진 키는 기본값을 씁니다:

```toml
[storage]
sink = "sqlite"            # jsonl(기본) / sqlite
state_dir = "/data/hatel"  # 상태 디렉터리 재정의: 절대 경로, 또는 config.toml 자신의 디렉터리 기준 상대 경로(~는 확장하지 않음)
retention_days = 30        # 보존 기간(기본 90, 최대 100000)
rotate_bytes = 20971520    # JSONL 회전 임계값(기본 10MiB)
```

`retention_days`는 저장 전체의 보존 기간입니다 — 비용 스냅샷·원장·세션 인덱스·SQLite 행. 비용 스냅샷은 수신기가 그 세션의 활동을 마지막으로 받은 때부터 세고(만료 뒤 다시 들리는 세션은 그때부터 보고한 것만 합산), 세션 인덱스는 수신기가 활동을 받는 동안 그 세션의 프로젝트를 유지합니다. 수신기는 시작할 때와 그 뒤 하루마다(보존 기간의 1/10이 하루보다 짧으면 그 간격마다) 정리합니다. JSONL은 파일을 통째로 지우므로 기록이 기한을 넘겨 보존 기간의 1/10에 정리 간격 두 번을 더한 만큼 남을 수 있습니다.

### 환경 변수

| 변수 | 효과 |
|---|---|
| `HATEL_SINK` / `HATEL_STATE_DIR` / `HATEL_RETENTION_DAYS` / `HATEL_ROTATE_BYTES` | 한 프로세스에 한해 `[storage]`의 같은 키를 대체. 훅은 Claude Code의 환경(그 셸, settings.json `env`)을 물려받고 서비스의 수신기는 물려받지 않으므로, 한쪽에만 두면 저장소가 갈라짐. `doctor`가 이 셸과 settings.json `env`의 재정의, 다른 저장소에 쓰는 수신기를 알림 |
| `HATEL_CONFIG` | `config.toml` 경로 재정의. settings.json `env`에 두면 훅만 다른 파일을 읽으므로 `doctor`가 알림 |
| `XDG_CONFIG_HOME` / `XDG_STATE_HOME` (Windows는 `APPDATA`) | 기본 `config.toml`과 state 디렉터리의 위치. 서비스 관리자가 읽지 않는 셸 프로필이나 settings.json `env`처럼 한쪽에만 두면 저장 변수처럼 저장소가 갈라짐. `doctor`가 settings.json `env`의 값과, 다른 파일을 읽거나 다른 저장소에 쓰는 수신기를 알림 |
| `HATEL_PLUGINS` | 플러그인 TOML 경로. `config.toml`의 `plugins`를 대체. OS 경로 구분자(`:` Unix, `;` Windows) |
| `HATEL_DISABLED=1` | 훅을 no-op으로 |
| `HATEL_STRICT=1` | allow-list 밖 페이로드 키를 (조용히 드롭하지 않고) 에러 |
| `HATEL_TESTING=1` | `_test/` 하위로 쓰기 리디렉트 |

저장 변수나 `HATEL_DISABLED` / `HATEL_STRICT` / `HATEL_TESTING`에 받을 수 없는 값(`HATEL_SINK=sqllite`, `HATEL_DISABLED=true`)이 있으면 `serve`, `report`, `kinds`, `emit`은 그 변수를 밝히는 에러로 실패하고, MCP 서버의 `report`, `kinds`, `emit` 도구도 같은 에러로 실패하며, `service`는 설치와 재시작을 거부합니다. 훅과 `init`은 stderr에 알린 뒤 그 값을 무시하고, `doctor`가 이 셸과 settings.json `env`의 그런 값을 알립니다.

> 이 변수들은 *수집기 자신*을 설정하며, `settings.json`에 사는 Claude Code의 `OTEL_*` 텔레메트리 설정과는 무관합니다.

---

## 프라이버시

- **allow-list가 1차 방어** — 코어엔 본문 필드가 **없습니다**. 프롬프트는 길이만, 도구는 이름만 저장하고, `Skill` 호출은 불러온 스킬 이름까지 남깁니다(다른 신호가 싣지 않는 값입니다). 본문과 그 밖의 인자는 저장하지 않습니다. Claude Code 자신의 기본-off `OTEL_LOG_USER_PROMPTS` / `OTEL_LOG_TOOL_DETAILS`와 동일한 입장.
- `redact` 필드는 저장 전 해싱(BLAKE3, 16 hex).
- 이벤트 레코드는 프로젝트 **라벨**만 — 저장소 절대 경로는 로컬 세션 인덱스에만. 저장소 밖 세션은 라벨을 기록하지 않으므로 홈이나 스크래치 디렉터리가 라벨이 되는 일은 없습니다.
- 전부 로컬에. 실패는 fail-open: 쓰기 오류는 stderr 메모로 degrade되지 도구 호출을 막지 않습니다.

---

## 항상 켜두기 (무중단 수집)

네이티브 OTel은 push 전용이라 수신기가 켜져 있을 때만 토큰·비용이 잡힙니다. 무중단 사용자-레벨 수집은 백그라운드 서비스로 설치하세요 — `hatel`이 유닛을 직접 쓰고 로드합니다(macOS launchd, Linux systemd `--user`):

```sh
hatel service           # 설치+시작: `serve --all --wait` 실행, 로그인/실패에 무관하게 유지
hatel service --restart # 재시작해 유닛이 가리키는 바이너리를 지금 디스크에 있는 대로 띄움(없거나 멈춰 있는 서비스는 시작하지 않음)
hatel service --remove  # 중지·제거
hatel service --print   # 설치 대신 유닛 출력(검토·MDM 전달용)
```

> - **업그레이드.** 실행 중인 수신기는 시작할 때의 바이너리를 계속 쓰므로, `scripts/install.sh`는 바이너리를 바꾼 뒤 서비스를 재시작하고(`hatel service --restart`, `--service`를 주면 `hatel service`. 서비스가 없으면 설치 방법을 알려 줌), `hatel doctor`는 포트에서 어느 빌드가 답하는지 말합니다. 이미 열린 Claude Code 세션도 시작할 때의 `hatel mcp`를 계속 쓰므로 그 세션을 다시 시작합니다.
> - **어느 유닛을 바꾸는가.** 유닛은 자신을 설치한 바로 그 바이너리를 실행하고 `serve --all --wait` 말고는 아무것도 설정하지 않으므로, 수신기의 설정은 `config.toml`에 둡니다. 재시작은 이전 릴리스가 이 바이너리를 위해 쓴 유닛을 이 빌드의 것으로 새로 쓰고, 손으로 고쳤거나 다른 바이너리를 위해 쓴 유닛은 알림과 함께 그대로 둡니다. `hatel service`는 hatel이 다른 바이너리를 위해 쓴 유닛도 새로 써서, `cargo install`이나 경로 이동 뒤에 이 바이너리를 가리키게 합니다. 손으로 고친 유닛은 그 설정을 조용히 잃지 않도록 그대로 두고 지금 디스크에 있는 바이너리로 재시작한 뒤, 알림과 함께 실패합니다. Linux에서 `systemctl --user edit hatel`로 만든 drop-in의 설정은 어느 경우에도 유지됩니다.
> - **로그와 재시작.** 수신기의 로그는 macOS에서 `~/Library/Logs/hatel/serve.log`, Linux에서 `journalctl --user -u hatel`로 봅니다. 서비스의 수신기는 다른 수신기가 쥔 포트나 저장소 락을 기다렸다가 곧바로 이어받습니다. macOS에서 시작하자마자 끝나는 수신기(예: 깨진 `config.toml`)는 5분 뒤에 다시 시작되므로, 원인을 고친 뒤 `hatel service --restart`로 바로 시작합니다. 손으로 고친 유닛은 launchd가 적재한 그대로 재시작하므로 그 유닛의 재시작 간격을 기다립니다.

---

## 엔터프라이즈 / managed 설정

수집기는 managed 정책과 싸우지 않고 적응합니다:

- **OTel이 사내 컬렉터로 재지정됨** — 로컬 훅 원장은 계속 작동. `session.id` 조인이 네이티브 데이터가 어디 떨어지든 유지되어, 사내 백엔드의 메트릭과 로컬 도메인 원장이 세션으로 조인됩니다.
- **`allowManagedHooksOnly`** — user/project 훅이 차단되면 IT가 `hatel-hook`을 *managed* 훅으로 배포(단일 바이너리를 MDM으로). `doctor`가 파일 기반 managed 설정에서 감지.
- **`OTEL_METRICS_INCLUDE_SESSION_ID=false`** — 세션별 귀속이 불가능. hatel은 세션 없는 메트릭을 추측 없이 **드롭**하고 `doctor`가 그 사실을 명확히 보고합니다(org/user 단위 집계는 raw 스트림을 전달받는 다운스트림 컬렉터에서만 가능). 못 쓰는 신호는 못 쓴다고 보고하지 지어내지 않습니다.

---

## 문제 해결

| 증상 | 원인 / 해결 |
|---|---|
| **리포트에 `no records in this window`만 나옴** | 조회 범위에 기록이 없습니다. 기간·프로젝트·필터를 확인하고, 수집을 시작하려면 ① `hatel doctor`로 연결 확인 → ② 수신기 실행(`hatel serve --all` 또는 `hatel service`) → ③ Claude Code로 작업 한 번 → 다시 `hatel report`. |
| **훅 Kind는 잡히는데 `cost`·`tokens`가 비어있음** | 비용과 토큰은 네이티브 OTel 메트릭이라 **수신기**를 거쳐 옵니다. 훅 원장은 수신기 없이도 쌓이지만, 이 둘은 수신기가 *그 순간* 켜져 있어야 합니다. `hatel service`로 상시 실행하세요. |
| **훅 Kind 수치가 두 배로 보임** | 같은 이벤트에 `hatel-hook`이 두 경로로 걸려 있습니다 — 사용자 `settings.json`과 프로젝트 `.claude/settings.json` 양쪽, 또는 프로젝트 쪽이 `hatel-hook`을 다시 부르는 래퍼 스크립트. 훅 봉투에는 이벤트 고유 식별자가 없어 hatel이 중복 전달과 실제 반복을 구분할 수 없으므로, 한쪽 배선을 걷어야 합니다. `subagent`와 `tool`은 각각 `agent_id`·`tool_use_id`로 실체를 세므로 영향을 받지 않습니다. |
| **`doctor`에 `⚠ wired hook … names no version` / `… did not name its build` / `… is <버전> while this hatel is …`** | Claude Code가 실행하는 훅이 `hatel`과 다른 빌드이거나, 어느 빌드인지 답하지 못한 경우입니다. 기록의 필드가 `hatel kinds`가 보여주는 것과 다를 수 있습니다. 둘이 같은 릴리스가 되도록 다시 설치하거나, 대신 답하는 래퍼를 확인하세요. |
| **`doctor`에 `⚠ nothing listens at 127.0.0.1:4318`** | 수신기가 돌고 있지 않아 Claude Code가 보내는 네이티브 메트릭·로그가 그대로 버려집니다(훅 원장은 계속 쌓임). 지금은 `hatel serve --all`, 무중단 수집은 `hatel service`. 서비스가 설치돼 있다면 그 로그(macOS `~/Library/Logs/hatel/serve.log`, Linux `journalctl --user -u hatel`)가 수신기가 끝나는 이유를 말하므로, 원인을 고친 뒤 `hatel service --restart`. |
| **`doctor`에 `⚠ receiver at … is build <버전>, not this build`** | 수신기가 업그레이드 전의 바이너리를 계속 실행하고 있습니다. `hatel service --restart`(직접 띄운 `serve`면 다시 실행). `• something answers … but not as a hatel receiver`는 0.18.0 이전 빌드이거나 그 포트의 다른 수집기입니다. |
| **`doctor`에 `⚠ … wired synchronously`** | 0.12 이전에 배선된 설정입니다. 기록은 전부 남지만 이벤트마다 Claude Code가 훅을 기다립니다. `hatel init`을 다시 실행하면 비동기로 다시 씁니다. |
| **`doctor`에 `✗` 가 보임** | 빠진 항목을 그대로 짚어줍니다. env 줄이 `✗`면 `hatel init` 재실행. 훅 줄이 `✗`면 `settings.json`의 `hooks`가 비었거나 다른 경로 — `hatel init`이 멱등 복구. |
| **`emit`이 필드를 드롭** | Kind의 allow-list에 없는 필드입니다. stderr가 허용 필드 목록을 출력하니(`accepted fields: …`) 오타를 맞춰주세요. |
| **수신기가 안 뜸 / 곧바로 종료** | 서비스 로그(macOS `~/Library/Logs/hatel/serve.log`, Linux `journalctl --user -u hatel`)나 터미널이 이유를 말합니다: `config.toml`을 파싱할 수 없거나 `HATEL_*` 변수에 받을 수 없는 값이 있거나, `--wait` 없이 실행한 `serve`라면 같은 state 디렉터리의 락을 다른 수신기가 잡고 있거나(단일-writer) 포트가 이미 쓰이고 있습니다. 파일이나 변수를 고치거나 이미 도는 수신기를 쓰고, 고친 뒤에는 `hatel service --restart`. |
| **사내 정책으로 endpoint·훅이 잠김** | [엔터프라이즈 / managed 설정](#엔터프라이즈--managed-설정) 참고 — `doctor`가 무엇이 가능한지 정직하게 보고합니다. |

> 무엇이 잘못됐는지 가장 빠른 진단은 항상 **`hatel doctor`** 입니다 — 추측 없이 빠진 신호를 그대로 보고합니다.

---

## 구조

```
crates/core   async-free 라이브러리: model, registry, schema, pii, rolling, sinks, session, hook, report
crates/hook   가벼운 훅 바이너리(core만)
crates/cli    수신기, 리포트, doctor, MCP 서버 (core + tokio/axum/rmcp)
plugins/      선언적 플러그인 예제
```

---

## 지원

- 🐛 [GitHub Issues](https://github.com/junyeong-ai/hatel/issues) — 버그 제보·기능 제안
- 📖 `hatel <명령> --help` — 모든 명령에 인라인 도움말
- 🩺 `hatel doctor` — 연결·정책 자가 진단

## 라이선스

MIT OR Apache-2.0 중 선택할 수 있습니다. [`LICENSE-MIT`](LICENSE-MIT)와
[`LICENSE-APACHE`](LICENSE-APACHE)를 참고하세요.

---

<div align="center">

**[English](README.en.md)** | **한국어**

Made with 🦀 Rust · 데이터는 당신의 머신에 머뭅니다

</div>
