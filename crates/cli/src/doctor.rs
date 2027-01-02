//! `doctor` — verify the Claude Code ↔ collector wiring and report policy gaps honestly. It
//! never guesses or papers over a missing signal: when a managed policy disables `session.id`
//! or blocks hooks, it says so and explains the consequence, rather than inventing a fallback.
//! All settings knowledge is shared with `init` via `claude_settings`. Every check lands in one
//! structured report rendered as the glyphed human text or, with `--json`, as stable
//! machine-readable JSON — the two views cannot disagree because they render the same findings.
//! The exit code is non-zero when a hard requirement fails, so scripts and CI can gate on it;
//! advisory notes don't fail it.

use std::path::{Path, PathBuf};

use serde::Serialize;

use hatel_core::config::InvalidVariable;
use hatel_core::schema::UnreadableKinds;
use hatel_core::{Config, ExportConfig, ExportMode, OtlpSignal, SessionIndex, Settings};

use crate::receiver;

use crate::claude_settings as cs;
use crate::codex;

/// A resolved entry from the merged settings `env`: `&(value, source-scope)`.
type EnvEntry<'a> = &'a (String, &'static str);

/// Window for the dormant-binding note: a wired binding with no records while sessions HAVE
/// been starting is worth pointing out (the upstream event may have been renamed, or its payload
/// reshaped — both fail silently otherwise).
const DORMANT_WINDOW_DAYS: i64 = 7;

/// One finding's severity. `Fail` is the only status that flips the exit code — the
/// glyphs ✓ / ✗ / ⚠ / • are its human rendering, `"ok"`-style strings its JSON one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ok,
    Fail,
    Warn,
    Note,
}

impl Status {
    fn glyph(self) -> &'static str {
        match self {
            Status::Ok => "✓",
            Status::Fail => "✗",
            Status::Warn => "⚠",
            Status::Note => "•",
        }
    }
}

/// What a finding judged. Programs match on it, so a released name stays while messages are
/// reworded.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Check {
    RepositorySettings,
    TelemetryEnabled,
    MetricsExporter,
    LogsExporter,
    OtlpEndpoint,
    OtlpProtocol,
    SessionIdMetric,
    DetailedTracing,
    Traces,
    NativeCoverage,
    ReceiverReachable,
    ReceiverBuild,
    ReceiverConfig,
    ReceiverStore,
    ReceiverStorage,
    ReceiverCosts,
    Forwarding,
    ForwardingDropped,
    ForwardingWithheld,
    HookCoverage,
    HookAsync,
    HookBinary,
    HookBuild,
    HookBinding,
    KindActivity,
    SessionProject,
    StateDir,
    #[cfg(unix)]
    StateDirAccess,
    InvalidVariable,
    SplitEnvironment,
    ConfigFile,
    Plugins,
    StoredKinds,
    LedgerWrites,
    LedgerUsage,
    KindRetention,
    CostBaseline,
    CodexSessions,
    ExportConfig,
    ExportDestination,
    ExportUnredacted,
    ExportPermissions,
    ExportProtocol,
    ExportRoute,
    Deliveries,
}

#[derive(Debug, Serialize)]
struct Finding {
    code: Check,
    message: String,
    status: Status,
}

/// One diagnostic section: a stable machine `name` plus the human header it renders
/// under (presentation only — never serialized).
#[derive(Debug, Serialize)]
struct Section {
    name: &'static str,
    #[serde(skip)]
    header: &'static str,
    findings: Vec<Finding>,
}

impl Section {
    fn new(name: &'static str, header: &'static str) -> Self {
        Section {
            name,
            header,
            findings: Vec::new(),
        }
    }
    fn push(&mut self, code: Check, status: Status, message: impl Into<String>) {
        self.findings.push(Finding {
            code,
            message: message.into(),
            status,
        });
    }
    fn ok(&mut self, code: Check, message: impl Into<String>) {
        self.push(code, Status::Ok, message);
    }
    fn fail(&mut self, code: Check, message: impl Into<String>) {
        self.push(code, Status::Fail, message);
    }
    fn warn(&mut self, code: Check, message: impl Into<String>) {
        self.push(code, Status::Warn, message);
    }
    fn note(&mut self, code: Check, message: impl Into<String>) {
        self.push(code, Status::Note, message);
    }
}

#[derive(Debug, Serialize)]
struct SettingsFileInfo {
    load: String,
    name: String,
    path: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Report {
    /// The ledger this process reads and writes, for a caller that must name it, as a sandbox's
    /// write grant does. `None` where the configuration does not say which it is.
    database: Option<PathBuf>,
    pub(crate) ok: bool,
    sections: Vec<Section>,
    settings_files: Vec<SettingsFileInfo>,
    /// The managed-settings paste block — the fix `init` would apply, carried in the
    /// report so a machine consumer gets the remedy alongside the findings.
    snippet: String,
}

pub fn run(json: bool, local: bool) -> i32 {
    let report = report(local);
    if json {
        print!("{}", crate::machine_json(&report));
    } else {
        print!("{}", render_human(&report));
        if !report.ok {
            eprintln!("\ndoctor: the wiring is incomplete (see ✗ above)");
        }
    }
    i32::from(!report.ok)
}

/// The report `doctor --json` prints and the MCP tool returns; `local` skips the Claude Code
/// wiring checks.
pub(crate) fn report(local: bool) -> Report {
    let files = if local { Vec::new() } else { cs::scope_files() };
    let env = cs::effective_env(&files, cs::process_env());
    let settings_env = cs::settings_env(&files);
    // The events worth wiring depend on which Kinds are loaded (a plugin may bind more), so derive
    // them from the registry rather than the full vocabulary — coverage is judged against these.
    // The configuration file is read exactly once and every view below is derived from that one
    // observation: no two sections can describe different configurations, and a fault in the file
    // is one fault, reported once, by the section that owns it.
    let settings = Settings::load();
    let resolved = settings.as_ref().cloned().unwrap_or_default();
    let (cfg, invalid) = Config::from_settings(&resolved);
    let registry = cs::registry_for_wiring(&cfg);
    let events = cs::active_events(&registry);

    let settings_files = files
        .iter()
        .map(|f| SettingsFileInfo {
            load: f.load.label().to_string(),
            name: f.name.to_string(),
            path: f.path.display().to_string(),
        })
        .collect();

    let mut native = Section::new(
        "native_telemetry",
        "native telemetry (settings.json env + this process):",
    );
    report_repository_telemetry(&mut native, &files);
    // Must be `otlp` specifically — `console`/`none` parse as healthy but never reach this
    // receiver.
    check_env(
        &mut native,
        Check::TelemetryEnabled,
        &env,
        "CLAUDE_CODE_ENABLE_TELEMETRY",
        Some("1"),
    );
    check_env(
        &mut native,
        Check::MetricsExporter,
        &env,
        "OTEL_METRICS_EXPORTER",
        Some("otlp"),
    );
    check_env(
        &mut native,
        Check::LogsExporter,
        &env,
        "OTEL_LOGS_EXPORTER",
        Some("otlp"),
    );
    check_endpoint_present(&mut native, &env);
    advise_protocol(&mut native, &env);
    advise_session_id(&mut native, &env);
    advise_detailed_tracing(&mut native, &env);
    advise_traces(
        &mut native,
        &env,
        ExportConfig::from_settings(&resolved).ok().as_ref(),
    );
    if !local {
        advise_native_coverage(&mut native, &env, &cfg);
    }

    let receiver = if local {
        None
    } else {
        report_receiver(&env, &settings, &cfg)
    };

    let wiring = cs::event_wiring(&files, &events);
    let mut hooks = Section::new("hooks", "hooks:");
    report_hooks(&mut hooks, &files, &wiring, &registry);
    advise_dormant_bindings(&mut hooks, &wiring, &cfg, &registry);
    advise_unattributed_sessions(&mut hooks, &cfg);

    let mut storage = Section::new("storage", "storage:");
    match writable(&cfg.state_dir) {
        Ok(()) => storage.ok(
            Check::StateDir,
            format!("state dir writable: {}", cfg.state_dir.display()),
        ),
        Err(e) => storage.fail(
            Check::StateDir,
            format!("state dir not writable ({}): {e}", cfg.state_dir.display()),
        ),
    }
    advise_private_state_dir(&mut storage, &cfg.state_dir);
    report_invalid_variables(&mut storage, &invalid, &settings_env);
    advise_split_environment(&mut storage, &|key| std::env::var_os(key), &settings_env);
    report_registry(&mut storage, &settings, &cfg, &registry);
    match hatel_core::sink::write_readiness(&cfg.database()) {
        Ok(()) => report_usage(&mut storage, &cfg, &registry),
        Err(error) => storage.fail(
            Check::LedgerWrites,
            format!("SQLite is not ready for writes: {error}"),
        ),
    }
    if let Err(error) = hatel_core::cost::read_snapshot(&cfg.state_dir) {
        storage.fail(
            Check::CostBaseline,
            format!("cost baseline unreadable: {error}"),
        );
    }

    let mut sections = if local {
        vec![storage]
    } else {
        let mut sections = vec![native];
        sections.extend(receiver);
        sections.extend([hooks, storage]);
        sections
    };
    sections.extend(report_codex(&cfg, local));
    if let Some(export) = report_export(&env, &settings, &resolved, local) {
        sections.push(export);
    }

    match hatel_core::outbox::states(&cfg.database()) {
        Ok(states) if !states.is_empty() => {
            let mut deliveries = Section::new("deliveries", "durable local-record deliveries:");
            for state in states {
                let message = format!(
                    "{}: {} {} record(s)",
                    state.destination, state.status, state.records
                );
                if matches!(state.status.as_str(), "failed" | "expired" | "capacity") {
                    deliveries.warn(Check::Deliveries, message);
                } else {
                    deliveries.note(Check::Deliveries, message);
                }
            }
            sections.push(deliveries);
        }
        Err(error) => {
            let mut deliveries = Section::new("deliveries", "durable local-record deliveries:");
            deliveries.fail(Check::Deliveries, error.to_string());
            sections.push(deliveries);
        }
        _ => {}
    }
    let ok = sections
        .iter()
        .flat_map(|s| &s.findings)
        .all(|f| f.status != Status::Fail);

    Report {
        database: (settings.is_ok() && invalid.is_empty()).then(|| cfg.database()),
        ok,
        sections,
        settings_files,
        snippet: if local {
            String::new()
        } else {
            cs::render_snippet(&cs::hook_command(), &events)
        },
    }
}

fn render_human(r: &Report) -> String {
    let mut out = String::from("hatel doctor\n\n");
    if !r.settings_files.is_empty() {
        out.push_str("settings files:\n");
        for f in &r.settings_files {
            out.push_str(&format!("  {:<8} {:<22} {}\n", f.name, f.load, f.path));
        }
        out.push('\n');
    }
    for s in &r.sections {
        out.push_str(s.header);
        out.push('\n');
        for f in &s.findings {
            out.push_str(&format!("  {} {}\n", f.status.glyph(), f.message));
        }
        out.push('\n');
    }
    if !r.snippet.is_empty() {
        out.push_str(
        "to wire automatically run `hatel init` — or paste this into managed settings for an org:\n\n",
    );
        out.push_str(&r.snippet);
    }
    out
}

/// Report hook coverage across the canonical lifecycle events. Full coverage in an honored scope
/// is the requirement; partial coverage is a failure because the uncovered events are silently
/// not captured.
fn report_hooks(
    sec: &mut Section,
    files: &[cs::ScopeFile],
    wiring: &[(&'static str, cs::Wiring)],
    registry: &hatel_core::Registry,
) {
    let covered = cs::covered(wiring);
    let total = wiring.len();
    let managed_only = cs::managed_hooks_only(files);

    if covered.len() == total {
        sec.ok(
            Check::HookCoverage,
            format!("all {total} lifecycle events invoke `hatel-hook`"),
        );
    } else if !covered.is_empty() {
        // Partial coverage, reported before the "blocked" case so it is never masked.
        let missing: Vec<&str> = wiring
            .iter()
            .filter(|(_, w)| *w == cs::Wiring::Missing)
            .map(|(ev, _)| *ev)
            .collect();
        let remedy = if managed_only {
            "; deploy the rest as MANAGED hooks (allowManagedHooksOnly ignores lower scopes)"
        } else {
            "; re-run `hatel init`"
        };
        sec.fail(
            Check::HookCoverage,
            format!(
                "only {}/{total} events wired — missing {}{remedy}",
                covered.len(),
                missing.join(", ")
            ),
        );
    } else if cs::hook_wired_but_blocked(files) {
        sec.fail(
            Check::HookCoverage,
            "a hook invokes `hatel-hook` but is BLOCKED by allowManagedHooksOnly — \
             deploy it as a MANAGED hook (IT/MDM) or no events are captured",
        );
    } else {
        let remedy = if managed_only {
            "\n    (allowManagedHooksOnly is set: the hook must be in the managed scope)"
        } else {
            "\n    wire it with `hatel init`"
        };
        sec.fail(
            Check::HookCoverage,
            format!("no hook invokes `hatel-hook` — events are not captured{remedy}"),
        );
    }

    // Collection is not the only thing at stake: a hook wired synchronously still
    // records everything, but Claude Code waits for it every time the event fires, and nothing else
    // would say so, since coverage is complete. A cost, not a gap: it warns rather than failing.
    let blocking = wiring
        .iter()
        .filter(|(_, w)| *w == cs::Wiring::Blocking)
        .map(|(ev, _)| *ev)
        .collect::<Vec<_>>();
    if !blocking.is_empty() {
        sec.warn(
            Check::HookAsync,
            format!(
                "{} wired synchronously — the session waits for the hook each time; \
             re-run `hatel init` to wire it asynchronously",
                blocking.join(", ")
            ),
        );
    }

    // Only an absolute path names the binary Claude Code runs; a bare name resolves through the
    // session's PATH, which this process cannot see, so it is judged neither missing nor stale.
    // A wired hook whose absolute path no longer resolves silently stops collection, while the
    // basename-based coverage check above still counts it — so a moved/reinstalled binary doesn't
    // pass as healthy. (`hatel init` repoints it.)
    for cmd in cs::wired_hook_commands(files) {
        let p = Path::new(&cmd);
        if !p.is_absolute() {
            continue;
        }
        if !p.exists() {
            sec.fail(
                Check::HookBinary,
                format!(
                    "wired hook `{cmd}` is missing on disk — re-run `hatel init` to repoint it"
                ),
            );
            continue;
        }
        let (status, message) = hook_build_finding(&cmd, cs::wired_hook_build(&cmd));
        sec.push(Check::HookBuild, status, message);
    }
    // A plugin can bind any event string, but `init` only wires the events hatel knows how to wire;
    // a binding outside that set never fires, so the plugin's Kind would silently collect nothing.
    for ev in cs::unwireable_bindings(registry) {
        sec.fail(
            Check::HookBinding,
            format!(
                "a plugin binds `{ev}`, which hatel does not wire — that binding never fires \
             (the event isn't in the supported set; remove it or use a supported event)"
            ),
        );
    }
}

/// Judge the build answering at a wired hook against this one. They are installed together and
/// compile the same schema, so a skew means what is being written and what is being read describe
/// different shapes — a cost the coverage check cannot see, since the wiring is complete.
fn hook_build_finding(cmd: &str, build: cs::HookBuild) -> (Status, String) {
    let ours = env!("CARGO_PKG_VERSION");
    match build {
        cs::HookBuild::Version(v) if v == ours => (
            Status::Ok,
            format!("wired hook `{cmd}` is this build ({v})"),
        ),
        cs::HookBuild::Version(v) => (
            Status::Warn,
            format!(
                "wired hook `{cmd}` is {v} while this hatel is {ours} — its records can differ \
                 from the fields `hatel kinds` lists; reinstall both from one release"
            ),
        ),
        cs::HookBuild::Unreported => (
            Status::Warn,
            format!(
                "wired hook `{cmd}` names no version, as a wrapper that drops its arguments \
                 does — its records can differ from the fields this hatel \
                 ({ours}) lists; reinstall both from one release"
            ),
        ),
        cs::HookBuild::Unverified(e) => (
            Status::Warn,
            format!(
                "wired hook `{cmd}` did not name its build ({e}) — whether its records carry the \
                 fields this hatel ({ours}) lists is unknown"
            ),
        ),
    }
}

/// Compare what the store holds against what the registry can read. A Kind whose records are on
/// disk but whose schema is not loaded is invisible to every query — the collection worked and
/// the reporting cannot see it — which no other check would surface, because nothing about the
/// wiring is wrong.
fn report_registry(
    sec: &mut Section,
    settings: &hatel_core::Result<Settings>,
    cfg: &Config,
    registry: &hatel_core::Registry,
) {
    // Name the surface the list actually came from. `HATEL_PLUGINS` replaces the file's list, so
    // pointing at the configuration file while an override is in effect would credit it for
    // schemas it did not supply and prescribe an edit that would go on being ignored.
    let source = cfg.plugin_source.label();
    if let Err(e) = settings {
        sec.fail(Check::ConfigFile, e.to_string());
        return;
    }
    // The strict build is what every read path performs, so its verdict is the one that decides
    // whether the configured schemas are usable; the resilient build then still supplies a
    // registry for the comparison below, which stays informative even with one plugin broken.
    match hatel_core::schema::build_registry(cfg) {
        Ok(_) => match cfg.plugins.len() {
            0 => sec.note(
                Check::Plugins,
                format!("no plugin schemas configured ({source})"),
            ),
            n => sec.ok(
                Check::Plugins,
                format!("{n} plugin schema(s) from {source}"),
            ),
        },
        Err(e) => sec.fail(Check::Plugins, format!("plugin schema from {source}: {e}")),
    }
    match UnreadableKinds::detect(registry, cfg) {
        Err(e) => sec.fail(
            Check::StoredKinds,
            format!("cannot enumerate stored Kinds: {e}"),
        ),
        Ok(Some(unreadable)) => sec.warn(Check::StoredKinds, unreadable.to_string()),
        Ok(None) => {}
    }
}

/// Informational only, never a failure: a wired, hook-bound Kind that produced no records in the
/// recent window, while sessions HAVE been running (the index advanced). Both readings are
/// stated because both are real — a rare event (PreCompact can stay quiet for weeks) and a
/// silently dead binding (Claude Code renamed the event or reshaped its payload) look identical
/// from here; the point is that the silence is *visible* where an operator already looks.
/// Grouped per Kind (records carry no event provenance, so Kind-level is the honest granularity
/// when one Kind is bound to several events) and gated on session recency — "no records" carries
/// no signal when nothing has been running.
fn advise_dormant_bindings(
    sec: &mut Section,
    wiring: &[(&'static str, cs::Wiring)],
    cfg: &Config,
    registry: &hatel_core::Registry,
) {
    let since = hatel_core::now_epoch() - DORMANT_WINDOW_DAYS * 86_400;
    let index_recent = SessionIndex::new(cfg.state_dir.clone())
        .newest_mtime()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|d| d.as_secs() as i64 >= since);
    if !index_recent {
        return;
    }
    let mut bound_kinds: std::collections::BTreeMap<&str, Vec<&str>> =
        std::collections::BTreeMap::new();
    for ev in cs::covered(wiring) {
        for binding in registry.bindings_for(ev) {
            bound_kinds
                .entry(binding.kind.as_str())
                .or_default()
                .push(ev);
        }
    }
    for (kind, evs) in bound_kinds {
        let active = hatel_core::sink::last_written(cfg, kind).is_some_and(|t| t >= since);
        if !active {
            sec.note(
                Check::KindActivity,
                format!(
                    "{} → {kind}: wired, but no records in the last {DORMANT_WINDOW_DAYS}d — \
                 either the event hasn't fired, or its payload no longer matches the binding",
                    evs.join(", ")
                ),
            );
        }
    }
}

/// Whether a receiver answers where Claude Code pushes, which build it is, and whether it writes the
/// store this process reads. Native metrics and logs are push-only, so nothing listening means they
/// are dropped, not deferred; and a receiver keeps the binary and the configuration it started
/// with, so after an upgrade, an edit to `config.toml`, or a variable set on one side only, the
/// receiver on the port can differ from the process diagnosing it. Asked over the wire because
/// that is the only witness. Returns `None` when no signal is routed to a local receiver — a remote
/// collector is not this receiver's to answer for.
fn report_receiver(
    env: &cs::Env,
    settings: &hatel_core::Result<Settings>,
    cfg: &Config,
) -> Option<Section> {
    let mut authorities: Vec<String> = DECODED_SIGNALS
        .into_iter()
        .filter_map(|signal| otlp_endpoint(env, signal))
        .filter(|(endpoint, _)| cs::is_local_receiver(endpoint))
        .filter_map(|(endpoint, _)| receiver::authority(endpoint))
        .collect();
    authorities.dedup();
    if authorities.is_empty() {
        return None;
    }
    let ours = env!("CARGO_PKG_VERSION");
    // A configuration file that does not parse names no store to compare; the storage section
    // reports the fault itself.
    let store = settings.is_ok().then(|| receiver::Store::of(cfg));
    let mut sec = Section::new("receiver", "receiver:");
    for authority in authorities {
        match receiver::probe(&authority) {
            receiver::Probe::Receiver(id) => {
                if let Some(error) = &id.storage_error {
                    sec.fail(Check::ReceiverStorage, format!("receiver at {authority} cannot write records: {error}"));
                }
                if let Some(error) = &id.cost_error {
                    sec.fail(Check::ReceiverCosts, format!("receiver at {authority} cannot persist costs; repair the baseline and restart: {error}"));
                }
                if id.version == ours {
                    sec.ok(Check::ReceiverBuild, format!("receiver at {authority} is this build ({ours})"));
                } else {
                    sec.warn(Check::ReceiverBuild, format!(
                        "receiver at {authority} is build {}, not this build ({ours}) — it keeps \
                         the binary it started from; `hatel service --restart`, or restart your \
                         `serve`",
                        id.version
                    ));
                }
                if let (Some(theirs), Some(ours)) = (&id.config, Settings::path())
                    && *theirs != ours
                {
                    sec.warn(Check::ReceiverConfig, format!(
                        "receiver at {authority} read {} when it started, but this process reads {} \
                         — HATEL_CONFIG or {DEFAULT_CONFIG_VAR} differs between them, so their \
                         plugins, export destinations and [storage] can differ",
                        theirs.display(),
                        ours.display()
                    ));
                }
                if let Some(store) = &store
                    && id.storage != *store
                {
                    sec.warn(Check::ReceiverStore, format!(
                        "receiver at {authority} writes {} with {}, but this process reads {} \
                         with {} — the receiver reads config.toml when it starts, so restart it \
                         after an edit (`hatel service --restart`), and a storage or \
                         {DEFAULT_STATE_VAR} variable set for only one of them splits them too",
                        describe(&id.storage),
                        retention(&id.storage),
                        describe(store),
                        retention(store)
                    ));
                }
                if let Some(forwarding) = &id.forwarding {
                    report_forwarding(&mut sec, &authority, forwarding);
                }
            }
            receiver::Probe::Foreign => sec.note(Check::ReceiverReachable, format!(
                "something answers at {authority} but not as a hatel receiver"
            )),
            receiver::Probe::Unreachable(e) if authority.starts_with("[::1]:") => sec.warn(Check::ReceiverReachable, format!(
                "nothing listens at {authority} ({e}) — the receiver binds 127.0.0.1, so point the \
                 endpoint at http://127.0.0.1:{}",
                authority.trim_start_matches("[::1]:")
            )),
            receiver::Probe::Unreachable(e) => sec.warn(Check::ReceiverReachable, format!(
                "nothing listens at {authority} ({e}) — native metrics and logs are dropped until \
                 a receiver runs: `hatel serve --all` now, or `hatel service` for gap-free collection"
            )),
        }
    }
    Some(sec)
}

/// What the receiver at `authority` reports its native forwarding has done since it started. A
/// failed or dropped batch is gone, since native forwarding does not retry; only the receiver saw
/// it, so this is where an unreachable destination becomes visible.
fn report_forwarding(sec: &mut Section, authority: &str, forwarding: &receiver::Forwarding) {
    for d in &forwarding.destinations {
        let receiver::Withheld {
            project,
            account,
            unknown_session,
        } = d.withheld;
        let withheld: Vec<String> = [
            (
                project,
                "of a project `projects` or `exclude_projects` keeps from it, or of none",
            ),
            (
                account,
                "of a Claude account not in its `accounts`, or of none",
            ),
            (
                unknown_session,
                "of sessions whose start no hook reported, so their project is not known",
            ),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, reason)| format!("{count} {reason}"))
        .collect();
        if !withheld.is_empty() {
            sec.note(
                Check::ForwardingWithheld,
                format!(
                    "receiver at {authority} withheld batch(es) from {} since it started: {}",
                    d.endpoint,
                    withheld.join("; ")
                ),
            );
        }
        let sent = d.delivered + d.failed;
        let last = d
            .last_failure
            .as_deref()
            .map_or_else(String::new, |f| format!(" (last: {f})"));
        match (d.delivered, d.failed) {
            (0, 0) => sec.note(Check::Forwarding, format!(
                "receiver at {authority} has forwarded nothing to {} since it started",
                d.endpoint
            )),
            (delivered, 0) => sec.ok(Check::Forwarding, format!(
                "receiver at {authority} forwarded {delivered} batch(es) to {} since it started",
                d.endpoint
            )),
            (_, failed) => sec.warn(Check::Forwarding, format!(
                "receiver at {authority}: {failed} of {sent} batch(es) forwarded to {} since it \
                 started failed and were not retried{last}",
                d.endpoint
            )),
        }
    }
    if forwarding.dropped_queue_full > 0 {
        sec.warn(Check::ForwardingDropped, format!(
            "receiver at {authority} dropped {} batch(es) because a destination's queue was full",
            forwarding.dropped_queue_full
        ));
    }
}

/// Name each variable set to a value configuration cannot read: in this process's environment
/// (`here`), where a command that reads or writes the store fails on it, and in a settings.json
/// env, where hooks ignore it with a note on stderr.
fn report_invalid_variables(sec: &mut Section, here: &[InvalidVariable], env: &cs::Env) {
    for var in here {
        sec.fail(
            Check::InvalidVariable,
            format!(
                "{}={:?} in this process: {}; `serve`, `report`, `kinds` and `emit` fail here, and \
             `service` refuses to install or restart, until it is fixed or unset",
                var.name, var.value, var.reason
            ),
        );
    }
    let settings_env = |key: &str| env.get(key).map(|(value, _)| value.into());
    for var in hatel_core::config::invalid_variables(&settings_env) {
        sec.fail(
            Check::InvalidVariable,
            format!(
                "{}={:?} in the {} settings.json env: {}; hooks ignore it until it is fixed or \
             removed there",
                var.name, var.value, env[var.name].1, var.reason
            ),
        );
    }
}

/// Name each variable that sets the store for some processes and not others: a storage variable in
/// this process's environment, and a storage or location variable in a settings.json env, which
/// hooks inherit and the service's receiver does not. Any of them splits what hooks, `report` and
/// the receiver write and read.
fn advise_split_environment(
    sec: &mut Section,
    process: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    env: &cs::Env,
) {
    for var in hatel_core::config::storage_overrides(process) {
        sec.note(
            Check::SplitEnvironment,
            format!(
                "{var} replaces config.toml's [storage] value in this process only; the service's \
             receiver, and hooks unless Claude Code's environment carries it, use the file's \
             value or the default"
            ),
        );
    }
    let settings_env = |key: &str| env.get(key).map(|(value, _)| value.into());
    for var in hatel_core::config::storage_overrides(&settings_env) {
        sec.note(Check::SplitEnvironment, format!(
            "{var} in the {} settings.json env replaces config.toml's [storage] value for hooks \
             but not for the service's receiver — set it under [storage] instead",
            env[var].1
        ));
    }
    let mut location = vec!["HATEL_CONFIG", DEFAULT_CONFIG_VAR, DEFAULT_STATE_VAR];
    location.dedup();
    for var in location {
        if let Some((value, scope)) = env.get(var).filter(|(value, _)| !value.is_empty()) {
            if cs::repository_scope(scope) && var.starts_with("XDG_") {
                sec.note(Check::SplitEnvironment, format!("{var} in the {scope} settings.json env is ignored by Claude Code; configure storage in config.toml"));
            } else {
                sec.note(Check::SplitEnvironment, format!(
                    "{var}={value} in the {scope} settings.json env applies to hooks and not to the \
                     service's receiver, so they can read another config.toml or write another state \
                     dir — remove it there"
                ));
            }
        }
    }
}

/// The variables that move the default configuration and state directories, as etcetera resolves
/// them: the XDG base directories everywhere but Windows, where `APPDATA` places both.
#[cfg(not(windows))]
const DEFAULT_CONFIG_VAR: &str = "XDG_CONFIG_HOME";
#[cfg(not(windows))]
const DEFAULT_STATE_VAR: &str = "XDG_STATE_HOME";
#[cfg(windows)]
const DEFAULT_CONFIG_VAR: &str = "APPDATA";
#[cfg(windows)]
const DEFAULT_STATE_VAR: &str = "APPDATA";

/// Which store: where it lives, and the Codex sessions recorded in it.
fn describe(store: &receiver::Store) -> String {
    let mut text = format!("the store at {}", store.state_dir.display());
    if let Some(home) = &store.codex_home {
        text.push_str(&format!(" (Codex sessions of {})", home.display()));
    }
    text
}

fn retention(store: &receiver::Store) -> String {
    let kinds: Vec<String> = store
        .kind_retention_days
        .iter()
        .map(|(kind, days)| format!("{kind} {days}"))
        .collect();
    if kinds.is_empty() {
        format!("{}-day retention", store.retention_days)
    } else {
        format!(
            "{}-day retention ({} days)",
            store.retention_days,
            kinds.join(", ")
        )
    }
}

/// Whether the configured Codex sessions are being recorded, or how to record the ones found here
/// when none are configured.
fn report_codex(cfg: &Config, local: bool) -> Option<Section> {
    let mut sec = Section::new("codex", "Codex sessions:");
    let Some(home) = &cfg.codex_home else {
        let home = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| Some(cs::home_dir()?.join(".codex")))
            .filter(|home| !local && home.join("sessions").is_dir())?;
        sec.note(Check::CodexSessions, format!(
            "sessions in {} are not recorded; to record their tokens, tool calls and skills, add this to \
             {} and run `hatel service --restart`:\n    [codex]\n    home = {:?}",
            home.display(),
            Settings::path()?.display(),
            home.display().to_string()
        ));
        return Some(sec);
    };
    match codex::Coverage::of(cfg, home) {
        Err(e) => sec.fail(
            Check::CodexSessions,
            format!(
                "[codex] home {} holds no readable sessions: {e}",
                home.display()
            ),
        ),
        Ok(coverage) if coverage.overdue() => {
            let changed = coverage
                .through
                .and_then(|through| jiff::Timestamp::try_from(through).ok())
                .map_or(String::new(), |t| format!(" changed since {t:.0} and"));
            sec.warn(
                Check::CodexSessions,
                format!(
                    "{} session file(s) in {}{changed} may be missing from the ledger — a receiver \
                 records them: `hatel serve --all` now, or `hatel service`. A first reading takes \
                 minutes; past that, the log of a running receiver names the file or record it \
                 cannot read, and a newer build may read it",
                    coverage.unread,
                    home.display()
                ),
            );
        }
        Ok(_) => sec.ok(
            Check::CodexSessions,
            format!("sessions in {} are recorded", home.display()),
        ),
    }
    Some(sec)
}

/// How many Kinds the ledger usage note names; it states how many more there are.
const USAGE_KINDS: usize = 5;

/// What the ledger occupies and which Kinds hold most of it, with the setting that shortens one
/// Kind's retention, and a Kind retention that applies to nothing because no loaded schema
/// declares that name and the ledger holds no records of it.
fn report_usage(sec: &mut Section, cfg: &Config, registry: &hatel_core::Registry) {
    let usage = match hatel_core::sink::usage(cfg) {
        Ok(usage) => usage,
        Err(e) => {
            return sec.fail(
                Check::LedgerUsage,
                format!("cannot measure the ledger: {e}"),
            );
        }
    };
    for kind in cfg.kind_retention_days.keys() {
        if registry.kind(kind).is_none() && !usage.records.iter().any(|(held, _)| held == kind) {
            sec.warn(Check::KindRetention, format!(
                "[storage.kinds.\"{kind}\"] names no Kind a loaded schema declares or the ledger \
                 holds, so its retention applies to nothing — check the name"
            ));
        }
    }
    if usage.records.is_empty() {
        return;
    }
    let total: i64 = usage.records.iter().map(|(_, n)| n).sum();
    let mut most: Vec<String> = usage
        .records
        .iter()
        .take(USAGE_KINDS)
        .map(|(kind, n)| format!("{kind} {n} ({} days)", cfg.retention_days_for(kind)))
        .collect();
    if usage.records.len() > USAGE_KINDS {
        most.push(format!(
            "{} more Kind(s)",
            usage.records.len() - USAGE_KINDS
        ));
    }
    sec.note(
        Check::LedgerUsage,
        format!(
            "the ledger holds {total} record(s) in {} on disk: {} — \
         `[storage.kinds.\"<Kind>\"] retention_days` keeps one Kind for its own number of days",
            size(usage.bytes),
            most.join(", ")
        ),
    );
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if value < 1024.0 {
            return if unit == "B" {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    format!("{value:.1} TiB")
}

/// Sessions the hook recorded with no project. Honest as data, but an unattributed row in a report
/// is indistinguishable from a collection gap until something says how many sessions have one.
fn advise_unattributed_sessions(sec: &mut Section, cfg: &Config) {
    let sessions = SessionIndex::new(cfg.state_dir.clone()).load();
    let without = sessions
        .values()
        .filter(|s| s.project_label.is_empty())
        .count();
    if without == 0 {
        return;
    }
    sec.note(Check::SessionProject, format!(
        "{without}/{} recorded sessions have no project — only work in a repository has one — so \
         their cost and records read as unattributed rather than under a project",
        sessions.len()
    ));
}

/// Report the configured egress destinations and — decisively — whether the OTel stream actually
/// reaches this receiver. Export forwards *from* the receiver, so a configured export does nothing
/// if the endpoint bypasses hatel; that, and an invalid config file, are hard failures. The
/// egress-privacy and enriched-protocol notes are advisory. Returns `None` when no export is
/// configured — no section, no failure.
fn report_export(
    env: &cs::Env,
    settings: &hatel_core::Result<Settings>,
    resolved: &Settings,
    local: bool,
) -> Option<Section> {
    // A configuration file that would not parse is one fault about one file, already reported
    // where the file is; repeating it here would present a second problem that does not exist.
    settings.as_ref().ok()?;
    let mut sec = Section::new("export", "export:");
    let export = match ExportConfig::from_settings(resolved) {
        Ok(c) => c,
        Err(e) => {
            sec.fail(
                Check::ExportConfig,
                format!("export config is invalid ({e}) — `serve` will refuse to start"),
            );
            return Some(sec);
        }
    };
    if export.targets.is_empty() {
        return None;
    }

    for t in &export.targets {
        let headers = match t.headers.len() {
            0 => String::new(),
            // The values may be secrets (auth tokens) — only the count is shown, never the value.
            n => format!(", {n} header(s)"),
        };
        let filter = t
            .describe_filters()
            .map(|d| format!(", {d}"))
            .unwrap_or_default();
        let signals: std::collections::BTreeSet<_> =
            t.signals.iter().map(|signal| signal.as_str()).collect();
        sec.note(
            Check::ExportDestination,
            format!(
                "{} ({}{}{}; signals={signals:?}; kinds={:?})",
                t.endpoint,
                t.mode.as_str(),
                filter,
                headers,
                t.kinds
            ),
        );
    }
    // Egress is the one place data leaves the host, and hatel does not redact the forwarded body.
    if export.targets.iter().any(|t| !t.signals.is_empty()) {
        sec.warn(Check::ExportUnredacted, "egress forwards selected native OTLP signals off this host — hatel does not redact those bodies");
    }
    // The config writer sets owner-only permissions (0o600) on Unix; Windows has no mode-bit
    // equivalent here, so a config holding auth headers deserves an honest heads-up.
    if cfg!(windows) && export.targets.iter().any(|t| !t.headers.is_empty()) {
        sec.warn(
            Check::ExportPermissions,
            "this export config carries auth headers, and on Windows hatel cannot restrict \
             the config file's permissions — protect it with file ACLs",
        );
    }

    if local || export.targets.iter().all(|t| t.signals.is_empty()) {
        return Some(sec);
    }
    // Both enriching and filtering read the JSON body (to inject, or to attribute a batch by its
    // session.id or user.email); a non-JSON protocol makes an enriched target skip and a filtered
    // target fail closed (forward nothing). Flag the protocol that would do so.
    let mut checked = std::collections::BTreeSet::new();
    for signal in export
        .targets
        .iter()
        .filter(|t| {
            t.mode == ExportMode::Enriched || t.projects.is_filtered() || t.accounts.is_filtered()
        })
        .flat_map(|t| t.signals.iter().copied())
    {
        let key = otlp_protocol_variable(env, signal);
        let proto = env.get(&key).map(|(v, _)| v.as_str());
        if proto != Some("http/json") && checked.insert(key.clone()) {
            sec.warn(Check::ExportProtocol, format!(
                "enriched/filtered export needs http/json input — {key} is {} → those targets skip that signal's batches",
                proto.unwrap_or("unset")
            ));
        }
    }

    // The decisive check: export forwards from this receiver, so the OTel stream must reach it.
    // A signal-specific endpoint overrides the general one, so check each selected signal — a
    // per-signal override could send one signal past hatel while the general endpoint looks clean.
    let routes: Vec<_> = OtlpSignal::ALL
        .into_iter()
        .filter(|signal| export.targets.iter().any(|t| t.signals.contains(signal)))
        .map(|signal| (signal, otlp_endpoint(env, signal)))
        .collect();
    let destination = |endpoint: Option<EnvEntry<'_>>| {
        endpoint.map(|(v, _)| hatel_core::export::normalize_endpoint(v))
    };
    let shared = routes.len() > 1
        && routes
            .windows(2)
            .all(|pair| destination(pair[0].1) == destination(pair[1].1));
    if shared {
        report_route(&mut sec, None, routes[0].1);
    } else {
        for (signal, endpoint) in routes {
            report_route(&mut sec, Some(signal.as_str()), endpoint);
        }
    }
    Some(sec)
}

/// Report whether one OTLP route reaches this receiver. `signal` labels a per-signal route
/// (metrics/logs) or `None` for the single shared endpoint. A managed-locked endpoint is unfixable
/// here; a user/project/local one is fixable via `init --insert`.
fn report_route(sec: &mut Section, signal: Option<&str>, endpoint: Option<EnvEntry<'_>>) {
    let at = signal.map(|s| format!("{s} ")).unwrap_or_default();
    match endpoint {
        Some((endpoint, _)) if cs::is_local_receiver(endpoint) => {
            sec.ok(
                Check::ExportRoute,
                format!(
                    "{at}OTel is routed through this receiver — export has a stream to forward"
                ),
            );
        }
        Some((endpoint, scope)) if *scope == "managed" => {
            sec.fail(Check::ExportRoute, format!(
                "{at}endpoint is managed-locked to {endpoint} — OTel can't be routed through hatel, so export forwards nothing (only the hook ledger is available)"
            ));
        }
        Some((endpoint, scope)) if *scope == "process" => {
            sec.fail(Check::ExportRoute, format!("{at}OTel goes directly to {endpoint} (from this process), bypassing this receiver — configure config.toml [[export]] and repoint the launch environment"));
        }
        Some((endpoint, scope)) => {
            sec.fail(Check::ExportRoute, format!(
                "{at}OTel goes directly to {endpoint} (from {scope}), bypassing this receiver — export forwards nothing; run `hatel init --insert` to route it through hatel"
            ));
        }
        // Unset is the native section's call (it requires an explicit endpoint); here it's only
        // advisory, since an unset endpoint falls back to the OTel default rather than a definite
        // bypass — don't double-fail it.
        None => {
            sec.warn(Check::ExportRoute, format!(
                "{at}OTLP endpoint is unset — run `hatel init` to point it explicitly at this receiver"
            ));
        }
    }
}

/// Push a ✓/✗ finding for an env key (a hard requirement).
fn check_env(sec: &mut Section, check: Check, env: &cs::Env, key: &str, want: Option<&str>) {
    match env.get(key) {
        Some((val, scope)) if want.is_none_or(|w| cs::telemetry_matches(key, val, w)) => {
            sec.ok(check, format!("{key}={val} (from {scope})"));
        }
        Some((val, scope)) => {
            sec.fail(
                check,
                format!("{key}={val} (from {scope}); expected {}", want.unwrap()),
            );
        }
        None => {
            sec.fail(check, format!("{key} unset"));
        }
    }
}

/// Repository exporter values are reported by name only; they can contain credentials.
fn report_repository_telemetry(sec: &mut Section, files: &[cs::ScopeFile]) {
    for file in files.iter().filter(|f| cs::repository_scope(f.name)) {
        let Some(values) = file
            .load
            .value()
            .and_then(|v| v.get("env"))
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let ignored: Vec<&str> = values
            .iter()
            .filter_map(|(key, value)| {
                (cs::restricted_telemetry_key(key)
                    && !value
                        .as_str()
                        .is_some_and(|v| cs::repository_off_value(key, v)))
                .then_some(key.as_str())
            })
            .collect();
        if !ignored.is_empty() {
            sec.warn(Check::RepositorySettings, format!("{} in {} are ignored by Claude Code 2.1.282+; configure native telemetry in your shell, user or managed settings", ignored.join(", "), file.path.display()));
        }
    }
}

/// Validate the destinations actually used by each signal, including partial configurations.
fn check_endpoint_present(sec: &mut Section, env: &cs::Env) {
    for signal in DECODED_SIGNALS {
        let signal_name = signal.as_str();
        match otlp_endpoint(env, signal) {
            Some((value, scope)) => {
                let valid = reqwest::Url::parse(value).is_ok_and(|url| {
                    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
                });
                if valid {
                    sec.ok(Check::OtlpEndpoint, format!("{signal_name} OTLP endpoint={value} (from {scope})"));
                } else {
                    sec.fail(Check::OtlpEndpoint, format!("{signal_name} OTLP endpoint from {scope} must be an absolute HTTP(S) URL"));
                }
            }
            None => sec.fail(Check::OtlpEndpoint, format!("no {signal_name} OTLP endpoint set (set OTEL_EXPORTER_OTLP_ENDPOINT or its per-signal override)")),
        }
    }
}

/// The signals hatel itself decodes; traces are only relayed.
const DECODED_SIGNALS: [OtlpSignal; 2] = [OtlpSignal::Metrics, OtlpSignal::Logs];

/// The endpoint a signal is exported to: its per-signal override wins over the general
/// `OTEL_EXPORTER_OTLP_ENDPOINT`, so every check reasons per signal rather than on the general
/// endpoint alone.
fn otlp_endpoint(env: &cs::Env, signal: OtlpSignal) -> Option<EnvEntry<'_>> {
    env.get(&cs::otlp_signal_variable(signal, "ENDPOINT"))
        .or_else(|| env.get("OTEL_EXPORTER_OTLP_ENDPOINT"))
}

/// The variable that decides a signal's protocol: its per-signal override when set, else the
/// general `OTEL_EXPORTER_OTLP_PROTOCOL`.
fn otlp_protocol_variable(env: &cs::Env, signal: OtlpSignal) -> String {
    let specific = cs::otlp_signal_variable(signal, "PROTOCOL");
    if env.contains_key(&specific) {
        specific
    } else {
        "OTEL_EXPORTER_OTLP_PROTOCOL".into()
    }
}

/// `http/json` is mandatory only when the exporter points at the local receiver (it decodes
/// nothing else); when the endpoint is repointed elsewhere the protocol is the remote
/// collector's business. So this is a hard failure only in the local case.
fn advise_protocol(sec: &mut Section, env: &cs::Env) {
    // `http/json` is mandatory if EITHER effective signal endpoint reaches the local receiver — a
    // per-signal override could route one signal to hatel even when the general endpoint is remote.
    let reaches_receiver = |signal| {
        otlp_endpoint(env, signal).is_some_and(|(endpoint, _)| cs::is_local_receiver(endpoint))
    };
    if DECODED_SIGNALS
        .iter()
        .any(|signal| env.contains_key(&cs::otlp_signal_variable(*signal, "PROTOCOL")))
    {
        for signal in DECODED_SIGNALS {
            let key = otlp_protocol_variable(env, signal);
            report_protocol(sec, &key, env.get(&key), reaches_receiver(signal));
        }
        return;
    }
    let generic = "OTEL_EXPORTER_OTLP_PROTOCOL";
    let local = DECODED_SIGNALS.into_iter().any(reaches_receiver);
    report_protocol(sec, generic, env.get(generic), local);
}

fn report_protocol(
    sec: &mut Section,
    key: &str,
    value: Option<&(String, &'static str)>,
    local: bool,
) {
    match value {
        Some((v, scope)) if v == "http/json" => {
            sec.ok(
                Check::OtlpProtocol,
                format!("{key}=http/json (from {scope})"),
            );
        }
        Some((v, scope)) if local => {
            sec.fail(
                Check::OtlpProtocol,
                format!("{key}={v} (from {scope}); the local receiver only decodes http/json"),
            );
        }
        Some((v, scope)) => {
            sec.warn(
                Check::OtlpProtocol,
                format!("{key}={v} (from {scope}); http/json is required for the local receiver"),
            );
        }
        None if local => {
            sec.fail(
                Check::OtlpProtocol,
                format!("{key} unset; the local receiver needs http/json"),
            );
        }
        None => {
            sec.warn(
                Check::OtlpProtocol,
                format!("{key} unset; set it to http/json for the local receiver"),
            );
        }
    }
}

/// Detailed beta tracing exports Claude Code's logs and traces to `BETA_TRACING_ENDPOINT` instead
/// of through the OTLP exporters. Interactive sessions need organization allowlisting for it, which
/// no setting shows, so the diversion is a warning rather than a definite gap.
fn advise_detailed_tracing(sec: &mut Section, env: &cs::Env) {
    let Some((endpoint, scope)) = env.get("BETA_TRACING_ENDPOINT") else {
        return;
    };
    let detailed = env
        .get("ENABLE_BETA_TRACING_DETAILED")
        .is_some_and(|(value, _)| cs::env_enabled(value));
    if detailed && !cs::is_local_receiver(endpoint) {
        sec.warn(Check::DetailedTracing, format!(
            "ENABLE_BETA_TRACING_DETAILED with BETA_TRACING_ENDPOINT={endpoint} (from {scope}): \
             where detailed beta tracing is active, Claude Code sends its logs and traces there \
             instead of the OTLP exporters, so this receiver gets no native events"
        ));
    }
}

/// Spans reach this receiver only under Claude Code's beta tracing flag with an OTLP traces
/// exporter routed here. hatel stores none: it relays them to the destinations selecting `traces`
/// and refuses them otherwise.
fn advise_traces(sec: &mut Section, env: &cs::Env, export: Option<&ExportConfig>) {
    let flagged = [
        "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
        "ENABLE_ENHANCED_TELEMETRY_BETA",
    ]
    .iter()
    .any(|key| {
        env.get(*key)
            .is_some_and(|(value, _)| cs::env_enabled(value))
    });
    let exported = env
        .get("OTEL_TRACES_EXPORTER")
        .is_some_and(|(value, _)| cs::telemetry_matches("OTEL_TRACES_EXPORTER", value, "otlp"));
    let routed_here = otlp_endpoint(env, OtlpSignal::Traces)
        .is_some_and(|(endpoint, _)| cs::is_local_receiver(endpoint));
    if !(flagged && exported && routed_here) {
        return;
    }
    let relayed = export.is_some_and(|export| {
        export
            .targets
            .iter()
            .any(|t| t.signals.contains(&OtlpSignal::Traces))
    });
    if relayed {
        sec.ok(Check::Traces, "traces reach this receiver, which relays them to the destinations selecting `traces` and stores none");
    } else {
        sec.warn(
            Check::Traces,
            "Claude Code exports traces to this receiver, which stores none and refuses them \
             while no [[export]] destination selects `traces` — add `traces` to a destination's \
             signals, or set OTEL_EXPORTER_OTLP_TRACES_ENDPOINT to a trace collector",
        );
    }
}

fn advise_session_id(sec: &mut Section, env: &cs::Env) {
    match env.get("OTEL_METRICS_INCLUDE_SESSION_ID") {
        Some((v, scope)) if v == "false" => sec.warn(
            Check::SessionIdMetric,
            format!(
                "OTEL_METRICS_INCLUDE_SESSION_ID=false (from {scope}): per-session/project \
             attribution is impossible — hatel drops these session-less metrics rather than guess."
            ),
        ),
        _ => sec.ok(
            Check::SessionIdMetric,
            "session.id included in metrics (default on)",
        ),
    }
}

/// How far back the native-coverage check looks for sessions that recorded responses.
const COVERAGE_WINDOW_S: i64 = 86_400;

/// Compare what the sessions did with what they sent: a session whose transcript responses this
/// ledger recorded, but from which no native log projection or cost row arrived, ran with its
/// native telemetry sent elsewhere or turned off — what the settings files cannot show, since a
/// Team or Enterprise organization's server-managed settings and a session's launch environment
/// both outrank them. Only sessions whose first response is older than two export intervals and a
/// receiver flush are judged, so a session that has just begun is not reported for a delivery
/// still under way. Unreadable storage is the storage section's finding, not a coverage verdict.
fn advise_native_coverage(sec: &mut Section, env: &cs::Env, cfg: &Config) {
    use hatel_core::claude::transcript;
    let now = hatel_core::now_epoch();
    let since = now - COVERAGE_WINDOW_S;
    let settled_before = now - native_settle_s(env);
    let Ok(responding) = hatel_core::sink::sessions_since(cfg, transcript::KIND, since) else {
        return;
    };
    let due: Vec<(String, i64)> = responding
        .into_iter()
        .filter(|(_, first)| *first <= settled_before)
        .collect();
    if due.is_empty() {
        return;
    }
    let mut native = std::collections::BTreeSet::new();
    for kind in crate::claude::projection::KINDS {
        let Ok(sessions) = hatel_core::sink::sessions_since(cfg, kind, since) else {
            return;
        };
        native.extend(sessions.into_keys());
    }
    let Ok(costs) = hatel_core::cost::read_snapshot(&cfg.state_dir) else {
        return;
    };
    native.extend(
        costs
            .into_iter()
            .filter(|row| hatel_core::model::ts_epoch(&row.ts).is_some_and(|t| t >= since))
            .map(|row| row.session_id),
    );
    let silent: Vec<&(String, i64)> = due.iter().filter(|(s, _)| !native.contains(s)).collect();
    let Some((latest, _)) = silent.iter().max_by_key(|(_, first)| *first) else {
        sec.ok(Check::NativeCoverage, format!(
            "native telemetry arrived from all {} session(s) that recorded responses in the last 24h",
            due.len()
        ));
        return;
    };
    sec.warn(Check::NativeCoverage, format!(
        "{} of {} session(s) that recorded responses in the last 24h sent no native telemetry here \
         (latest: {latest}) — their cost and native events are missing, and their tokens are only \
         in `{}`. Server-managed settings from a Team or Enterprise organization outrank every \
         local setting, and a launch environment can turn telemetry off: `/status` in such a \
         session names the managed source",
        silent.len(),
        due.len(),
        transcript::KIND
    ));
}

/// Seconds after a session's first response by which its native telemetry has reached a receiver
/// it is routed to: two of the longer of Claude Code's metric and log export intervals (60 s and
/// 5 s unless set), plus one cost-snapshot flush.
fn native_settle_s(env: &cs::Env) -> i64 {
    let interval_ms = |key: &str, default: i64| {
        env.get(key)
            .and_then(|(value, _)| value.trim().parse::<i64>().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(default)
    };
    let longest = interval_ms("OTEL_METRIC_EXPORT_INTERVAL", 60_000)
        .max(interval_ms("OTEL_LOGS_EXPORT_INTERVAL", 5_000));
    2 * longest / 1_000 + crate::serve::FLUSH_INTERVAL.as_secs() as i64
}

/// A state directory hatel creates is owner-only, and one that already exists keeps its owner's
/// mode, so a directory other local users can enter is named here with the command that closes it
/// rather than tightened behind the owner's back.
#[cfg(unix)]
fn advise_private_state_dir(sec: &mut Section, dir: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(meta) = std::fs::metadata(dir) else {
        return;
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        sec.warn(Check::StateDirAccess, format!(
            "state dir is open to other local users (mode {mode:o}) — its ledger, session index \
             and transcript positions name repositories and sessions; `chmod 700 {dir:?}` keeps \
             them private"
        ));
    }
}

#[cfg(not(unix))]
fn advise_private_state_dir(_sec: &mut Section, _dir: &Path) {}

fn writable(dir: &Path) -> std::io::Result<()> {
    hatel_core::config::create_state_dir(dir)?;
    let probe = dir.join(".doctor_write_probe");
    std::fs::write(&probe, b"")?;
    std::fs::remove_file(&probe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_validate_each_effective_signal_without_accepting_shadowed_values() {
        for (general, metrics, logs, failures) in [
            ("http://localhost:4318", None, None, 0),
            ("localhost:4318", None, None, 2),
            (
                "https://valid.example",
                Some("invalid"),
                Some("file:///tmp/data"),
                2,
            ),
            (
                "invalid",
                Some("https://valid.example"),
                Some("http://localhost:4318"),
                0,
            ),
        ] {
            let mut env: cs::Env = [(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                (general.to_string(), "user"),
            )]
            .into_iter()
            .collect();
            for (key, value) in [
                ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", metrics),
                ("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", logs),
            ] {
                if let Some(value) = value {
                    env.insert(key.to_string(), (value.to_string(), "user"));
                }
            }
            let mut section = Section::new("native_telemetry", "native telemetry:");
            check_endpoint_present(&mut section, &env);
            assert_eq!(
                section
                    .findings
                    .iter()
                    .filter(|f| f.status == Status::Fail)
                    .count(),
                failures
            );
        }
    }

    #[test]
    fn traces_routed_here_are_flagged_until_a_destination_relays_them() {
        let env = |pairs: &[(&str, &str)]| -> cs::Env {
            pairs
                .iter()
                .map(|(key, value)| (key.to_string(), (value.to_string(), "user")))
                .collect()
        };
        let traced = [
            ("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA", "1"),
            ("OTEL_TRACES_EXPORTER", "otlp"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", cs::DEFAULT_ENDPOINT),
        ];
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(
            &path,
            "[[export]]\nendpoint='https://corp.example'\nmode='raw'\nsignals=['traces']\n",
        )
        .unwrap();
        let relaying = ExportConfig::from_settings(&Settings::read(&path).unwrap()).unwrap();
        let elsewhere = [
            ("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA", "1"),
            ("OTEL_TRACES_EXPORTER", "otlp"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", cs::DEFAULT_ENDPOINT),
            (
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "https://traces.example/v1/traces",
            ),
        ];
        for (pairs, export, expected) in [
            (&traced[..], None, Some(Status::Warn)),
            (&traced[..], Some(&relaying), Some(Status::Ok)),
            (&traced[1..], None, None),
            (&elsewhere[..], None, None),
        ] {
            let mut section = Section::new("native_telemetry", "native telemetry:");
            advise_traces(&mut section, &env(pairs), export);
            assert_eq!(section.findings.first().map(|f| f.status), expected);
        }
        for (endpoint, warned) in [
            ("https://debug.example", true),
            (cs::DEFAULT_ENDPOINT, false),
        ] {
            let mut section = Section::new("native_telemetry", "native telemetry:");
            advise_detailed_tracing(
                &mut section,
                &env(&[
                    ("ENABLE_BETA_TRACING_DETAILED", "1"),
                    ("BETA_TRACING_ENDPOINT", endpoint),
                ]),
            );
            assert_eq!(
                section.findings.iter().any(|f| f.status == Status::Warn),
                warned
            );
        }
    }

    #[test]
    fn local_protocol_findings_use_the_signal_override() {
        for (generic, metrics, fails) in [("grpc", "http/json", false), ("http/json", "grpc", true)]
        {
            let env: cs::Env = [
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://corp.example"),
                ("OTEL_EXPORTER_OTLP_PROTOCOL", generic),
                ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", cs::DEFAULT_ENDPOINT),
                ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", metrics),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), (value.to_string(), "user")))
            .collect();
            let mut section = Section::new("native_telemetry", "native telemetry:");
            advise_protocol(&mut section, &env);
            assert_eq!(
                section.findings.iter().any(|f| f.status == Status::Fail),
                fails
            );
            assert!(section.findings.iter().any(|f| {
                f.message
                    .starts_with(&format!("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL={metrics}"))
            }));
        }
    }

    #[test]
    fn ignored_repository_settings_report_names_without_credentials() {
        let files = vec![cs::ScopeFile {
            name: "project",
            path: "repo/.claude/settings.json".into(),
            load: cs::Load::Found(serde_json::json!({"env": {
                "OTEL_EXPORTER_OTLP_HEADERS": "authorization=secret",
                "OTEL_LOGS_EXPORTER": "none"
            }})),
        }];
        let mut section = Section::new("native_telemetry", "native telemetry:");
        report_repository_telemetry(&mut section, &files);
        assert_eq!(section.findings.len(), 1);
        assert!(
            section.findings[0]
                .message
                .contains("OTEL_EXPORTER_OTLP_HEADERS")
        );
        assert!(!section.findings[0].message.contains("secret"));
        assert!(!section.findings[0].message.contains("OTEL_LOGS_EXPORTER"));
    }

    #[test]
    fn a_hook_build_is_judged_against_this_one() {
        let ours = env!("CARGO_PKG_VERSION");
        assert_eq!(
            hook_build_finding("/x/hatel-hook", cs::HookBuild::Version(ours.to_string())).0,
            Status::Ok
        );
        // A skew, a build too old to name itself, and one that gave no answer all leave the same
        // question: which fields its records carry. None of them says the hook collects nothing —
        // only a path that is not there does, which the check above owns.
        for build in [
            cs::HookBuild::Version("0.0.1".to_string()),
            cs::HookBuild::Unreported,
            cs::HookBuild::Unverified("no answer within 5s".to_string()),
            cs::HookBuild::Unverified("permission denied".to_string()),
        ] {
            assert_eq!(hook_build_finding("/x/hatel-hook", build).0, Status::Warn);
        }
    }

    #[test]
    fn the_receiver_is_asked_only_where_a_signal_is_local() {
        let env_with = |endpoint: &str| -> cs::Env {
            [(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                (endpoint.to_string(), "user"),
            )]
            .into_iter()
            .collect()
        };
        let cfg = Config::from_settings(&Settings::default()).0;
        // A remote collector is not this receiver's to answer for: no section at all.
        assert!(
            report_receiver(
                &env_with("https://collector.acme.internal:4318"),
                &Ok(Settings::default()),
                &cfg
            )
            .is_none()
        );
        // A local port nothing listens on is a dropped stream, named as such.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let sec = report_receiver(
            &env_with(&format!("http://127.0.0.1:{port}")),
            &Ok(Settings::default()),
            &cfg,
        )
        .unwrap();
        assert_eq!(sec.findings.len(), 1);
        assert_eq!(sec.findings[0].status, Status::Warn);
        assert!(sec.findings[0].message.starts_with("nothing listens at"));
        // Two signals to the same local port are one question, asked once.
        let mut env = env_with(&format!("http://127.0.0.1:{port}"));
        env.insert(
            "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT".to_string(),
            (format!("http://127.0.0.1:{port}/v1/logs"), "user"),
        );
        assert_eq!(
            report_receiver(&env, &Ok(Settings::default()), &cfg)
                .unwrap()
                .findings
                .len(),
            1
        );
    }

    #[test]
    fn a_receiver_build_is_judged_against_this_one() {
        use std::io::{Read as _, Write as _};
        let answering = |body: String| -> cs::Env {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut s, _) = listener.accept().unwrap();
                let _ = s.read(&mut [0u8; 1024]);
                let _ = s.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            });
            [(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                (format!("http://127.0.0.1:{port}"), "user"),
            )]
            .into_iter()
            .collect()
        };
        let cfg = Config::from_settings(&Settings::default()).0;
        let identity = |version: &str, store: receiver::Store| {
            serde_json::to_string(&receiver::Identity {
                config: Settings::path(),
                service: "hatel".to_string(),
                storage: store,
                version: version.to_string(),
                capabilities: receiver::Capabilities::default(),
                cost_error: None,
                storage_error: None,
                forwarding: None,
            })
            .unwrap()
        };
        let ours = env!("CARGO_PKG_VERSION");
        let store = receiver::Store::of(&cfg);
        let unread_config = Err(hatel_core::Error::Io("config.toml does not parse".into()));

        let same = report_receiver(
            &answering(identity(ours, store.clone())),
            &Ok(Settings::default()),
            &cfg,
        )
        .unwrap();
        assert_eq!(same.findings.len(), 1, "one store, nothing to add");
        assert_eq!(same.findings[0].status, Status::Ok);

        let older = report_receiver(
            &answering(identity("0.0.1", store.clone())),
            &Ok(Settings::default()),
            &cfg,
        )
        .unwrap();
        assert_eq!(older.findings.len(), 1);
        assert_eq!(older.findings[0].status, Status::Warn);
        assert!(
            older.findings[0]
                .message
                .contains("is build 0.0.1, not this build")
        );

        for theirs in [
            receiver::Store {
                state_dir: "/elsewhere".into(),
                ..store.clone()
            },
            receiver::Store {
                retention_days: store.retention_days + 1,
                ..store.clone()
            },
            receiver::Store {
                kind_retention_days: [("tool".to_string(), 7)].into(),
                ..store.clone()
            },
        ] {
            let split = report_receiver(
                &answering(identity(ours, theirs.clone())),
                &Ok(Settings::default()),
                &cfg,
            )
            .unwrap();
            assert_eq!(split.findings.len(), 2);
            assert_eq!(split.findings[1].status, Status::Warn);
            assert!(
                split.findings[1]
                    .message
                    .contains("restart it after an edit")
            );
            let unread =
                report_receiver(&answering(identity(ours, theirs)), &unread_config, &cfg).unwrap();
            assert_eq!(
                unread.findings.len(),
                1,
                "no store is compared against a configuration that did not parse"
            );
        }

        let other_file = serde_json::to_string(&receiver::Identity {
            capabilities: receiver::Capabilities::default(),
            cost_error: None,
            storage_error: None,
            forwarding: None,
            config: Some("/elsewhere/config.toml".into()),
            service: "hatel".to_string(),
            storage: store.clone(),
            version: ours.to_string(),
        })
        .unwrap();
        let moved =
            report_receiver(&answering(other_file), &Ok(Settings::default()), &cfg).unwrap();
        assert_eq!(moved.findings.len(), 2);
        assert_eq!(moved.findings[1].status, Status::Warn);
        assert!(
            moved.findings[1]
                .message
                .contains("read /elsewhere/config.toml when it started")
        );
    }

    #[test]
    fn a_variable_set_to_a_value_it_cannot_read_is_named_where_it_is_set() {
        let here = hatel_core::config::invalid_variables(&|key: &str| {
            (key == "HATEL_RETENTION_DAYS").then(|| "365d".into())
        });
        let hooks: cs::Env = [("HATEL_DISABLED".to_string(), ("true".to_string(), "user"))]
            .into_iter()
            .collect();
        let mut sec = Section::new("storage", "storage:");
        report_invalid_variables(&mut sec, &here, &hooks);
        assert_eq!(sec.findings.len(), 2);
        assert!(sec.findings.iter().all(|f| f.status == Status::Fail));
        assert!(sec.findings[0].message.starts_with(
            r#"HATEL_RETENTION_DAYS="365d" in this process: must be a whole number of days"#
        ));
        assert!(sec.findings[1].message.starts_with(
            r#"HATEL_DISABLED="true" in the user settings.json env: must be 1 or 0;"#
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_state_dir_other_users_can_enter_is_named_with_its_remedy() {
        use std::os::unix::fs::PermissionsExt as _;

        let findings = |dir: &Path| {
            let mut sec = Section::new("storage", "storage:");
            advise_private_state_dir(&mut sec, dir);
            sec.findings
                .into_iter()
                .map(|f| (f.status, f.message))
                .collect::<Vec<_>>()
        };
        let dir = tempfile::tempdir().unwrap();
        assert!(findings(&dir.path().join("absent")).is_empty());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(findings(dir.path()).is_empty());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
        let open = findings(dir.path());
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].0, Status::Warn);
        assert!(
            open[0].1.contains("mode 750") && open[0].1.contains("chmod 700"),
            "{}",
            open[0].1
        );
    }

    #[test]
    fn a_variable_that_splits_the_store_is_named_where_it_is_set() {
        let notes = |process: &dyn Fn(&str) -> Option<std::ffi::OsString>, env: &cs::Env| {
            let mut sec = Section::new("storage", "storage:");
            advise_split_environment(&mut sec, process, env);
            sec.findings
                .into_iter()
                .map(|f| f.message)
                .collect::<Vec<_>>()
        };
        let unset = |_: &str| None;
        assert!(notes(&unset, &cs::Env::new()).is_empty());

        let shell = |key: &str| (key == "HATEL_RETENTION_DAYS").then(|| "30".into());
        let hooks: cs::Env = [
            (
                "HATEL_STATE_DIR".to_string(),
                ("/elsewhere".to_string(), "user"),
            ),
            (
                "HATEL_CONFIG".to_string(),
                ("/other/config.toml".to_string(), "project"),
            ),
            (
                DEFAULT_STATE_VAR.to_string(),
                ("/state".to_string(), "local"),
            ),
        ]
        .into_iter()
        .collect();
        let found = notes(&shell, &hooks);
        assert_eq!(found.len(), 4);
        assert!(found[0].starts_with(
            "HATEL_RETENTION_DAYS replaces config.toml's [storage] value in this process"
        ));
        assert!(found[1].starts_with("HATEL_STATE_DIR in the user settings.json env"));
        assert!(
            found[2]
                .starts_with("HATEL_CONFIG=/other/config.toml in the project settings.json env")
        );
        let expected = if DEFAULT_STATE_VAR.starts_with("XDG_") {
            format!("{DEFAULT_STATE_VAR} in the local settings.json env is ignored")
        } else {
            format!("{DEFAULT_STATE_VAR}=/state in the local settings.json env")
        };
        assert!(found[3].starts_with(&expected));
    }

    #[test]
    fn unattributed_sessions_are_named_only_when_some_exist() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::from_settings(&Settings::default()).0;
        cfg.state_dir = dir.path().to_path_buf();
        let index = SessionIndex::new(dir.path().to_path_buf());
        let acme = hatel_core::ProjectRef {
            key: "/k/acme".into(),
            label: "acme".into(),
        };
        let advise = |cfg: &Config| {
            let mut sec = Section::new("hooks", "hooks:");
            advise_unattributed_sessions(&mut sec, cfg);
            sec.findings
        };

        index.record("S1", Some(&acme), 1 << 20);
        assert!(
            advise(&cfg).is_empty(),
            "nothing to say while every session has a project"
        );

        index.record("S2", None, 1 << 20);
        let findings = advise(&cfg);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].status, Status::Note);
        assert!(
            findings[0].message.starts_with("1/2 recorded sessions"),
            "counted against every recorded session: {}",
            findings[0].message
        );
    }

    #[test]
    fn forwarding_names_each_destination_by_what_reached_it() {
        let destination = |endpoint: &str, delivered, failed, last: Option<&str>| {
            receiver::ForwardingDestination {
                endpoint: endpoint.into(),
                delivered,
                failed,
                last_failure: last.map(Into::into),
                withheld: Default::default(),
            }
        };
        let forwarding = receiver::Forwarding {
            destinations: vec![
                destination(
                    "https://down.example",
                    0,
                    3,
                    Some("failed: connect timed out"),
                ),
                destination("https://up.example", 5, 0, None),
                receiver::ForwardingDestination {
                    withheld: receiver::Withheld {
                        account: 7,
                        ..Default::default()
                    },
                    ..destination("https://other-account.example", 0, 0, None)
                },
            ],
            dropped_queue_full: 2,
        };
        let mut sec = Section::new("receiver", "receiver:");
        report_forwarding(&mut sec, "127.0.0.1:4318", &forwarding);
        let found: Vec<_> = sec
            .findings
            .iter()
            .map(|f| (f.status, f.message.as_str()))
            .collect();
        assert_eq!(found.len(), 5);
        assert_eq!(found[0].0, Status::Warn);
        assert!(
            found[0]
                .1
                .contains("3 of 3 batch(es) forwarded to https://down.example")
        );
        assert!(
            found[0]
                .1
                .ends_with("not retried (last: failed: connect timed out)")
        );
        assert_eq!(found[1].0, Status::Ok);
        assert!(
            found[2]
                .1
                .ends_with("7 of a Claude account not in its `accounts`, or of none")
        );
        assert!(found[3].1.contains("forwarded nothing"));
        assert_eq!(found[4].0, Status::Warn);
        assert!(found[4].1.contains("dropped 2 batch(es)"));
    }

    #[test]
    fn a_session_whose_responses_arrived_without_native_telemetry_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::from_settings(&Settings::default()).0;
        cfg.state_dir = dir.path().to_path_buf();
        let registry = hatel_core::schema::load_core().unwrap();
        let mut sink = hatel_core::build_sink(&cfg, &registry);
        let now = hatel_core::now_epoch();
        let write = |sink: &mut hatel_core::SqliteSink, kind: &str, session: &str, at: i64| {
            let payload = serde_json::json!({"session_id": session, "request_id": "r"});
            let payload = serde_json::from_value(payload).unwrap();
            let mut env = hatel_core::make_envelope(kind, payload, &registry, false).unwrap();
            env.ts = jiff::Timestamp::from_second(at).unwrap().to_string();
            sink.write_record(&env).unwrap();
        };
        // Routed here: its native request projection arrived.
        write(&mut sink, "claude.response", "routed", now - 3_600);
        write(&mut sink, "claude.api_request", "routed", now - 3_600);
        // Routed elsewhere: responses for an hour and nothing native.
        write(&mut sink, "claude.response", "elsewhere", now - 3_000);
        // Just begun: its first export may still be on its way.
        write(&mut sink, "claude.response", "starting", now - 10);

        let mut sec = Section::new("native_telemetry", "native telemetry:");
        advise_native_coverage(&mut sec, &cs::Env::new(), &cfg);
        assert_eq!(sec.findings.len(), 1);
        assert_eq!(sec.findings[0].status, Status::Warn);
        assert!(
            sec.findings[0]
                .message
                .starts_with("1 of 2 session(s) that recorded responses in the last 24h sent no native telemetry here (latest: elsewhere)"),
            "{}",
            sec.findings[0].message
        );
    }

    #[test]
    fn ledger_usage_names_the_largest_kinds_and_a_retention_that_applies_to_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::from_settings(&Settings::default()).0;
        cfg.state_dir = dir.path().to_path_buf();
        cfg.kind_retention_days = [("tool".to_string(), 7), ("tools".to_string(), 7)].into();
        let registry = hatel_core::schema::load_core().unwrap();
        let mut sink = hatel_core::build_sink(&cfg, &registry);
        for kind in ["tool", "tool", "prompt"] {
            let env = hatel_core::make_envelope(kind, Default::default(), &registry, true).unwrap();
            sink.write_record(&env).unwrap();
        }
        let mut sec = Section::new("storage", "storage:");
        report_usage(&mut sec, &cfg, &registry);
        assert_eq!(sec.findings.len(), 2);
        assert_eq!(sec.findings[0].status, Status::Warn);
        assert!(
            sec.findings[0]
                .message
                .starts_with("[storage.kinds.\"tools\"]")
        );
        assert_eq!(sec.findings[1].status, Status::Note);
        assert!(
            sec.findings[1].message.contains("3 record(s) in ")
                && sec.findings[1]
                    .message
                    .contains(": tool 2 (7 days), prompt 1 (90 days) — "),
            "{}",
            sec.findings[1].message
        );
    }

    /// Complete coverage says nothing about what the coverage costs: a hook wired before
    /// asynchronous wiring existed collects every event and delays the session on every one.
    #[test]
    fn wiring_that_blocks_the_session_warns_without_failing_the_exit_code() {
        let registry = hatel_core::Registry::default();
        let hooks = |wiring: &[(&'static str, cs::Wiring)]| {
            let mut sec = Section::new("hooks", "hooks:");
            report_hooks(&mut sec, &[], wiring, &registry);
            sec.findings
        };

        let concurrent = hooks(&[
            ("SessionStart", cs::Wiring::Concurrent),
            ("PostToolUse", cs::Wiring::Concurrent),
        ]);
        assert_eq!(concurrent.len(), 1);
        assert_eq!(concurrent[0].status, Status::Ok);

        let blocking = hooks(&[
            ("SessionStart", cs::Wiring::Blocking),
            ("PostToolUse", cs::Wiring::Concurrent),
        ]);
        let warn = blocking
            .iter()
            .find(|f| f.status == Status::Warn)
            .expect("a blocking hook is named");
        assert!(warn.message.starts_with("SessionStart wired synchronously"));
        assert!(
            !blocking.iter().any(|f| f.status == Status::Fail),
            "records still arrive, so it is a cost rather than a gap"
        );
    }

    #[test]
    fn a_hook_wired_by_bare_name_is_not_judged_through_this_shells_path() {
        let files = [cs::ScopeFile {
            name: "managed",
            path: std::path::PathBuf::from("x"),
            load: cs::Load::Found(serde_json::json!({ "hooks": {
                "SessionStart": [{ "hooks": [{ "type": "command", "command": "hatel-hook" }] }]
            }})),
        }];
        let mut sec = Section::new("hooks", "hooks:");
        report_hooks(
            &mut sec,
            &files,
            &[("SessionStart", cs::Wiring::Concurrent)],
            &hatel_core::Registry::default(),
        );
        assert!(
            sec.findings
                .iter()
                .all(|f| !f.message.contains("wired hook")),
            "{:?}",
            sec.findings.iter().map(|f| &f.message).collect::<Vec<_>>()
        );
    }

    fn report_with(status: Status) -> Report {
        let mut sec = Section::new("native_telemetry", "native telemetry (settings.json env):");
        sec.push(
            Check::TelemetryEnabled,
            status,
            "CLAUDE_CODE_ENABLE_TELEMETRY=1 (from user)",
        );
        let ok = status != Status::Fail;
        Report {
            database: None,
            ok,
            sections: vec![sec],
            settings_files: vec![SettingsFileInfo {
                load: "loaded".into(),
                name: "user".into(),
                path: "/tmp/settings.json".into(),
            }],
            snippet: "{}\n".into(),
        }
    }

    #[test]
    fn only_fail_findings_flip_ok() {
        for status in [Status::Ok, Status::Warn, Status::Note] {
            assert!(report_with(status).ok, "{status:?} is advisory");
        }
        assert!(!report_with(Status::Fail).ok, "a ✗ fails the report");
    }

    #[test]
    fn json_serializes_checks_and_statuses_as_stable_names_and_skips_presentation() {
        let value = serde_json::to_value(report_with(Status::Fail)).unwrap();
        let finding = &value["sections"][0]["findings"][0];
        assert_eq!(finding["code"], "telemetry_enabled");
        assert_eq!(finding["status"], "fail", "snake_case status, not a glyph");
        assert_eq!(value["sections"][0]["name"], "native_telemetry");
        assert!(
            value["sections"][0].get("header").is_none(),
            "the human header is presentation, not data"
        );
        assert_eq!(value["ok"], false);
    }

    #[test]
    fn human_rendering_glyphs_each_status_and_keeps_the_section_layout() {
        let text = render_human(&report_with(Status::Fail));
        assert!(text.starts_with("hatel doctor\n\n"));
        assert!(text.contains("settings files:\n  user     loaded"));
        assert!(
            text.contains("native telemetry (settings.json env):\n  ✗ "),
            "got: {text}"
        );
        assert!(text.contains("to wire automatically run `hatel init`"));
    }
}
