//! `hatel mcp` — the machine-facing surface: the read paths (`report`, `kinds`, `doctor`,
//! `deliveries`) and the writes (`emit`, `emit_batch`) as typed MCP tools over stdio, so an agent
//! calls them in-protocol instead of shelling out and parsing stdout. Each tool returns exactly
//! the JSON its CLI counterpart prints. A failure the caller can act on — invalid arguments, an
//! unreadable configuration or store — is a tool result with `isError`, which the model reads and
//! can correct; a protocol error means the server itself failed.
//! stdout is the protocol channel; diagnostics go to stderr only.
//!
//! A server keeps the build it started from, while an upgrade replaces the installed file, so a
//! call answered after one would read a store the new build may have reshaped and record under an
//! older registry. Every call is refused instead, naming the reconnect step, once the file the
//! server started from is no longer the one at its path ([`Executable::replaced`]).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router,
    transport::stdio,
};

use hatel_core::schema::{Inventory, build_query_registry, build_registry};
use hatel_core::{Config, Payload, report};

use crate::{EmitError, doctor, emit_record, kinds_value, machine_json, parse_query};

#[derive(Debug, Clone)]
pub struct HatelMcp {
    started_from: Option<Executable>,
}

/// The file this process was started from, as the file system identified it then.
#[derive(Debug, Clone)]
struct Executable {
    path: PathBuf,
    identity: FileIdentity,
}

/// What tells a file at a path from one put there later. The installer renames a staged copy over
/// the old binary, which gives the path another inode; an in-place rewrite keeps the inode and moves
/// the modification time. A `touch` alone also moves it, and is read as a replacement. Windows has
/// no stable file id in std (`file_index` is unstable), and NTFS can give a file created under a
/// just-vacated name the old file's creation time, so there only length and modification time
/// count: a replacement that matches both goes unnoticed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    len: u64,
    modified: Option<SystemTime>,
}

impl FileIdentity {
    fn of(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            #[cfg(unix)]
            device: meta.dev(),
            #[cfg(unix)]
            inode: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

impl Executable {
    fn current() -> std::io::Result<Self> {
        let path = std::env::current_exe()?;
        let identity = FileIdentity::of(&path)?;
        Ok(Self { path, identity })
    }

    /// Why this process must not answer: the file it started from is no longer the one at its path.
    /// `None` while it still is.
    fn replaced(&self) -> Option<String> {
        let path = self.path.display();
        let ours = env!("CARGO_PKG_VERSION");
        let reconnect = "Reconnect the server (in Claude Code: /mcp → hatel → Reconnect; the \
                         conversation stays open) and call again.";
        match FileIdentity::of(&self.path) {
            Ok(now) if now == self.identity => None,
            Ok(_) => Some(format!(
                "hatel at {path} was replaced after this MCP server started, so this server still \
                 runs the earlier build ({ours}) and does not answer for the installed one. \
                 {reconnect}"
            )),
            Err(e) => Some(format!(
                "this MCP server ({ours}) cannot confirm it still runs the installed hatel: \
                 {path}: {e}. {reconnect}"
            )),
        }
    }
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportParams {
    #[schemars(
        description = "Window in days, e.g. \"30d\" (days only; default \"30d\"), ending at `until` or now. Not with `since`."
    )]
    pub window: Option<String>,
    #[schemars(
        description = "Start of the period instead of a window: an RFC 3339 timestamp, or a YYYY-MM-DD date naming local midnight."
    )]
    pub since: Option<String>,
    #[schemars(
        description = "End of the period, exclusive: an RFC 3339 timestamp or a YYYY-MM-DD date naming local midnight. Without it the period stays open."
    )]
    pub until: Option<String>,
    #[schemars(
        description = "Restrict to one project: an absolute path names the repository it is in (a linked worktree or subdirectory included), anything else is a canonical key or label; default is all projects"
    )]
    pub project: Option<String>,
    #[schemars(
        description = "Restrict to one registered Kind; scopes the rollup to it and drops the cost section"
    )]
    pub kind: Option<String>,
    #[schemars(
        description = "Answer under this stored schema ID (see stored_contracts in kinds) instead of the Kind's current contract. Requires kind."
    )]
    pub contract: Option<String>,
    #[schemars(
        description = "Exact-match restrictions, each \"field=value\" (every one must match). Requires `kind`; the field must be in that Kind's allow-list. A redacted field is matched by its original value."
    )]
    pub filter: Option<Vec<String>>,
    #[schemars(
        description = "Items per list: each Kind's groups and the cost section's sessions and projects (0 = all; default 5). group_count, cost_session_count and cost_group_count give the totals before the cut."
    )]
    pub top: Option<usize>,
    #[schemars(
        description = "Group by this field instead of the Kind's declared group_key. Requires `kind`; the field must be in that Kind's allow-list, or in the related Kind's under `relate`."
    )]
    pub group_by: Option<String>,
    #[schemars(
        description = "Group `kind`'s records by a field of this Kind's record that shares their identity (e.g. kind \"claude.api_request\", relate \"claude.response\", group_by \"branch\"); group_by then names, and defaults to, a field of this Kind. Both must be event Kinds declaring the same identity. Records with no such record, or whose record lacks the field, group under key null, so the groups add up to every record counted. This Kind is read over every retained record: period, project and filter select only the counted records. The section's `relation` names it, with its oldest retained record and its records by contract resolution."
    )]
    pub relate: Option<String>,
    #[schemars(
        description = "Rank groups by this measure instead of the Kind's first declared one. Requires `kind`; the measure must be one that Kind declares."
    )]
    pub sort_by: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EmitParams {
    #[schemars(description = "A registered Kind name (e.g. \"check\")")]
    pub kind: String,
    #[schemars(
        description = "The record's fields as a JSON object. Keys outside the Kind's allow-list are dropped and named in the receipt's warning."
    )]
    pub payload: serde_json::Map<String, serde_json::Value>,
    #[schemars(
        description = "Common record context: occurred_at (RFC 3339), source, run_id, correlation_id"
    )]
    pub context: Option<serde_json::Value>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DoctorParams {
    #[schemars(
        description = "Check only local recording, schemas, storage and deliveries, without Claude Code wiring (default false)"
    )]
    pub local: Option<bool>,
}

#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordsParams {
    #[schemars(description = "The registered Kind to list (e.g. \"check\")")]
    pub kind: String,
    #[schemars(
        description = "Window in days, e.g. \"30d\" (days only; default \"30d\"), ending at `until` or now. Not with `since`."
    )]
    pub window: Option<String>,
    #[schemars(
        description = "Start of the period instead of a window: an RFC 3339 timestamp, or a YYYY-MM-DD date naming local midnight."
    )]
    pub since: Option<String>,
    #[schemars(
        description = "End of the period, exclusive: an RFC 3339 timestamp or a YYYY-MM-DD date naming local midnight. Without it the period stays open."
    )]
    pub until: Option<String>,
    #[schemars(
        description = "Restrict to one project: an absolute path names the repository it is in (a linked worktree or subdirectory included), anything else is a canonical key or label"
    )]
    pub project: Option<String>,
    #[schemars(
        description = "Read the records under this stored schema ID (see stored_contracts in kinds) instead of the Kind's current contract"
    )]
    pub contract: Option<String>,
    #[schemars(
        description = "Exact-match restrictions, each \"field=value\" (every one must match); the field must be in the Kind's allow-list. A redacted field is matched by its original value."
    )]
    pub filter: Option<Vec<String>>,
    #[schemars(
        description = "Records listed, newest first (0 = all; default 20). `total` states how many matched before the cut."
    )]
    pub limit: Option<usize>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchParams {
    #[schemars(
        description = "Up to 4096 entries, each {kind, payload, context?} as in emit. Each entry is stored, rejected or failed on its own; the batch is not atomic."
    )]
    pub records: Vec<serde_json::Value>,
}

#[tool_router]
impl HatelMcp {
    #[tool(
        title = "Aggregate recorded telemetry",
        description = "Aggregate the telemetry ledger over a period (a rolling window unless `since` fixes its start): per-Kind group counts and summed measures, plus the cost snapshot: sessions ranked by spend with their tokens_by_type (cache accounting), by_model (model mix) and by_agent (subagent budget) breakdowns, and their per-project rollup in cost_groups. Each Kind section aggregates only records whose `contracts[].resolution` is selected or compatible and counts the excluded ones. A non-null `unreadable_kinds` means the ledger holds Kinds no loaded schema declares, so this rollup covers less than was collected — report that rather than the totals alone. A section's `description` says what a record is and what its figures do not say: read it before adding or comparing them. Same JSON as `hatel report --format json`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn report(
        &self,
        Parameters(p): Parameters<ReportParams>,
    ) -> Result<CallToolResult, McpError> {
        self.answer(move || report_tool(p)).await
    }

    #[tool(
        title = "List recorded occurrences",
        description = "List one Kind's records over a period, newest first: each with its occurrence time (`ts`), its `metadata` (project, source, run_id, correlation_id, schema_id) and the payload fields the Kind's definition declares. Use it for what happened — individual outcomes, timestamps, joins on run_id — and `report` for how much. Only records whose contract the definition reads are listed; `contracts` counts every record by resolution, and `total` states how many matched before `limit` cut them. Same JSON as `hatel records`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn records(
        &self,
        Parameters(p): Parameters<RecordsParams>,
    ) -> Result<CallToolResult, McpError> {
        self.answer(move || records_tool(p)).await
    }

    #[tool(
        title = "List queryable Kinds",
        description = "List the queryable Kinds under `kinds` — each with its description, fields (the allow-list), group_key, measures, redact set, and the identity a count is of when one is declared — plus `stored_contracts` and `unreadable_kinds`: the Kinds the ledger holds that no loaded schema declares, so a partial registry is never mistaken for the whole one. Same JSON as `hatel kinds --json`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn kinds(&self) -> Result<CallToolResult, McpError> {
        self.answer(kinds_tool).await
    }

    #[tool(
        title = "Show delivery states",
        description = "Inspect durable local-record delivery states per destination, status and error reason. Native OTLP forwarding is best-effort and is not included. Same JSON as `hatel deliveries --json`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn deliveries(&self) -> Result<CallToolResult, McpError> {
        self.answer(|| crate::delivery_value().map(|value| success(machine_json(&value))))
            .await
    }

    #[tool(
        title = "Diagnose the wiring",
        description = "Verify the Claude Code ↔ collector wiring. `ok: false` means a hard requirement failed; each section's findings carry a `code` naming what was checked, a status (ok / fail / warn / note) and a message naming the gap and its fix; match on `code`, since messages are reworded. `snippet` is the managed-settings paste block. Same JSON as `hatel doctor --json`.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn doctor(
        &self,
        Parameters(p): Parameters<DoctorParams>,
    ) -> Result<CallToolResult, McpError> {
        self.answer(move || {
            let report = doctor::report(p.local.unwrap_or(false));
            let mut result = success(machine_json(&report));
            result.is_error = Some(!report.ok);
            Ok(result)
        })
        .await
    }

    #[tool(
        title = "Record a batch of signals",
        description = "Record up to 4096 structured {kind, payload, context?} entries. Returns one ordered result per entry: stored, rejected or failed; a stored receipt confirms local storage only. `isError` is set only when the whole call failed, so resend just the entries that were not stored — resending the batch would duplicate the stored ones.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn emit_batch(
        &self,
        Parameters(p): Parameters<BatchParams>,
    ) -> Result<CallToolResult, McpError> {
        self.answer(move || {
            crate::emit_batch(p.records).map(|results| success(machine_json(&results)))
        })
        .await
    }

    #[tool(
        title = "Record one signal",
        description = "Record one domain signal for a registered Kind — the programmatic path for project metrics that aren't derived from a Claude Code hook (a gate decision, a check rollup, a deploy outcome). The payload is allow-list-filtered and redacted like any other record; `metadata.project` comes from the Git repository the server runs in. Returns the storage receipt.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn emit(
        &self,
        Parameters(p): Parameters<EmitParams>,
    ) -> Result<CallToolResult, McpError> {
        self.answer(move || emit_tool(p)).await
    }
}

impl HatelMcp {
    /// A server that refuses every call once the file it started from is replaced. One whose file
    /// could not be identified answers every call, and says so on stderr.
    fn new() -> Self {
        let started_from = Executable::current()
            .inspect_err(|e| {
                eprintln!(
                    "mcp: cannot identify this executable ({e}); calls after an upgrade will be \
                     answered by this build"
                );
            })
            .ok();
        Self { started_from }
    }

    /// Every tool answers from the ledger on disk or from the receiver over the wire — blocking
    /// work, run off the runtime's workers so the stdio transport keeps serving while one call reads
    /// a large ledger or waits on a probe. Its failure message becomes an `isError` result.
    async fn answer(
        &self,
        work: impl FnOnce() -> Result<CallToolResult, String> + Send + 'static,
    ) -> Result<CallToolResult, McpError> {
        if let Some(reason) = self.started_from.as_ref().and_then(Executable::replaced) {
            return Ok(CallToolResult::error(vec![ContentBlock::text(reason)]));
        }
        let result = tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| McpError::internal_error(e.to_string(), None))?;
        Ok(result
            .unwrap_or_else(|message| CallToolResult::error(vec![ContentBlock::text(message)])))
    }
}

fn report_tool(p: ReportParams) -> Result<CallToolResult, String> {
    let period = report::Period::resolve(
        p.window.as_deref(),
        p.since.as_deref(),
        p.until.as_deref(),
        jiff::Timestamp::now(),
        &jiff::tz::TimeZone::system(),
    )?;
    let cfg = Config::load().map_err(|e| e.to_string())?;
    let reg = build_query_registry(&cfg, p.kind.as_deref(), p.contract.as_deref())
        .map_err(|e| e.to_string())?;
    let restrictions = parse_query(
        &reg,
        &cfg,
        p.project.as_deref(),
        p.kind.as_deref(),
        p.group_by.as_deref(),
        p.sort_by.as_deref(),
        &p.filter.unwrap_or_default(),
        p.relate.as_deref(),
    )?;
    let q = report::Query {
        since: period.since,
        until: period.until,
        top_n: p.top.unwrap_or(report::TOP_N),
        project: restrictions.project.as_deref(),
        kind: p.kind.as_deref(),
        contract: p.contract.as_deref(),
        group_by: p.group_by.as_deref(),
        sort_by: p.sort_by.as_deref(),
        filters: &restrictions.filters,
        relate: restrictions.relation,
    };
    let report = report::Report::build(&reg, &cfg, period.window.as_deref(), &q);
    let mut result = success(machine_json(&report));
    result.is_error = Some(report.failed());
    Ok(result)
}

fn records_tool(p: RecordsParams) -> Result<CallToolResult, String> {
    let period = report::Period::resolve(
        p.window.as_deref(),
        p.since.as_deref(),
        p.until.as_deref(),
        jiff::Timestamp::now(),
        &jiff::tz::TimeZone::system(),
    )?;
    let list = crate::record_list(
        &p.kind,
        &period,
        p.project.as_deref(),
        p.contract.as_deref(),
        &p.filter.unwrap_or_default(),
        p.limit.unwrap_or(report::RECORD_LIMIT),
    )
    .map_err(|refusal| match refusal {
        crate::Refusal::Configuration(e) | crate::Refusal::Arguments(e) => e,
    })?;
    let mut result = success(machine_json(&list));
    result.is_error = Some(list.failed());
    Ok(result)
}

fn kinds_tool() -> Result<CallToolResult, String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
    let reg = build_registry(&cfg).map_err(|e| e.to_string())?;
    let inspection = Inventory::inspect(&reg, &cfg);
    let mut result = success(machine_json(&kinds_value(&reg, &inspection)));
    result.is_error = Some(inspection.storage_error.is_some());
    Ok(result)
}

fn emit_tool(p: EmitParams) -> Result<CallToolResult, String> {
    let payload: Payload = p.payload.into_iter().collect();
    let context = p
        .context
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| format!("invalid context: {e}"))?
        .unwrap_or_default();
    match emit_record(&p.kind, || Ok(payload), context) {
        Ok(receipt) => Ok(success(machine_json(&receipt))),
        Err(EmitError::Registry(e) | EmitError::Rejected(e)) => Err(e),
    }
}

// `call_tool`/`list_tools` come from the router; `get_info` is written out so the
// server identifies as hatel (not the SDK) and carries usage instructions a client
// can show its agent.
#[tool_handler]
impl ServerHandler for HatelMcp {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default()
            .with_server_info(Implementation::new("hatel", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Local telemetry records and Claude Code and Codex usage. Ask `doctor` first when \
                 data looks missing (`ok: false` means the wiring is incomplete; `local: true` checks \
                 recording and storage only). `kinds` lists the queryable record Kinds, their \
                 fields and stored contracts; `report` aggregates them, cuts each list at `top` \
                 while stating its total, and adds the Claude Code cost snapshot unless a Kind is \
                 given; `records` lists one Kind's individual records, newest first; \
                 `deliveries` shows downstream delivery states. `emit` and `emit_batch` \
                 record domain signals for registered Kinds and return storage receipts. A \
                 failed call returns an error result whose text names the problem.",
            );
        info.capabilities = ServerCapabilities::builder().enable_tools().build();
        info
    }
}

fn success(body: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(body)])
}

/// Serve MCP over stdio until the client disconnects (a clean disconnect is a normal
/// exit). Runs on the same multi-thread runtime shape as `serve`.
pub fn run() -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("mcp: failed to build runtime: {e}");
            return 1;
        }
    };
    runtime.block_on(async {
        match HatelMcp::new().serve(stdio()).await {
            Ok(service) => {
                if let Err(e) = service.waiting().await {
                    eprintln!("mcp: {e}");
                    return 1;
                }
                0
            }
            Err(e) => {
                eprintln!("mcp: {e}");
                1
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn started_from(path: &Path) -> HatelMcp {
        HatelMcp {
            started_from: Some(Executable {
                path: path.to_path_buf(),
                identity: FileIdentity::of(path).unwrap(),
            }),
        }
    }

    /// Answers one call on `server` with work that records whether it ran.
    async fn call(server: &HatelMcp) -> (CallToolResult, bool) {
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        let result = server
            .answer(move || {
                flag.store(true, Ordering::SeqCst);
                Ok(success("answered".into()))
            })
            .await
            .expect("a refusal is a result, not a protocol error");
        (result, ran.load(Ordering::SeqCst))
    }

    fn text(result: &CallToolResult) -> &str {
        result.content[0].as_text().map_or("", |t| t.text.as_str())
    }

    #[tokio::test]
    async fn invalid_arguments_are_tool_errors_the_model_can_read() {
        let result = HatelMcp { started_from: None }
            .answer(|| {
                report_tool(ReportParams {
                    window: Some("7 days".into()),
                    ..Default::default()
                })
            })
            .await
            .expect("a tool failure is a result, not a protocol error");
        assert_eq!(result.is_error, Some(true));
        assert!(text(&result).contains("invalid window"));
    }

    #[tokio::test]
    async fn a_server_whose_executable_is_still_installed_answers() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("hatel");
        std::fs::write(&exe, "build A").unwrap();
        let (result, ran) = call(&started_from(&exe)).await;
        assert!(ran);
        assert_eq!(text(&result), "answered");
    }

    /// The installer's path: a staged copy renamed over the installed file. The copy keeps the
    /// installed file's length and modification time, so only the inode tells the two apart, which
    /// Windows does not expose (see [`FileIdentity`]).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_whose_executable_was_replaced_refuses_without_answering() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("hatel");
        std::fs::write(&exe, "build A").unwrap();
        let server = started_from(&exe);
        let staged = dir.path().join("hatel.staged");
        std::fs::write(&staged, "build A").unwrap();
        let installed = std::fs::metadata(&exe).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&staged)
            .unwrap()
            .set_modified(installed)
            .unwrap();
        std::fs::rename(&staged, &exe).unwrap();

        let (result, ran) = call(&server).await;
        assert!(!ran);
        assert_eq!(result.is_error, Some(true));
        assert!(text(&result).contains("was replaced after this MCP server started"));
        assert!(text(&result).contains("/mcp → hatel → Reconnect"));
    }

    #[tokio::test]
    async fn a_server_whose_executable_was_rewritten_in_place_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("hatel");
        std::fs::write(&exe, "build A").unwrap();
        let server = started_from(&exe);
        std::fs::write(&exe, "build B, longer").unwrap();

        let (result, ran) = call(&server).await;
        assert!(!ran);
        assert_eq!(result.is_error, Some(true));
        assert!(text(&result).contains("was replaced after this MCP server started"));
        assert!(text(&result).contains("/mcp → hatel → Reconnect"));
    }

    #[tokio::test]
    async fn a_server_whose_executable_is_gone_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("hatel");
        std::fs::write(&exe, "build A").unwrap();
        let server = started_from(&exe);
        std::fs::remove_file(&exe).unwrap();

        let (result, ran) = call(&server).await;
        assert!(!ran);
        assert!(text(&result).contains("cannot confirm it still runs the installed hatel"));
    }
}
