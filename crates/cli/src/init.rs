//! `init` — wire this collector into Claude Code's `settings.json`. The merge is
//! non-destructive and idempotent (see `claude_settings::wire`): it adds the telemetry `env`
//! and the lifecycle hooks without touching a user's existing hooks or an endpoint they've
//! repointed elsewhere, so it is safe to re-run. `--print` emits the block for managed/org
//! settings instead of writing, and `--dry-run` reports the change to this machine's file without
//! making it.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use hatel_core::export::parse_otlp_headers;
use hatel_core::{
    AccountFilter, ExportConfig, ExportMode, ExportTarget, OtlpSignal, ProjectFilter,
};
use serde_json::{Value, json};

use crate::claude_settings as cs;

/// Where to write. `managed`/org settings are org-controlled and print-only, so they are not
/// a target here.
#[derive(Clone, Copy, ValueEnum)]
pub enum Scope {
    /// `~/.claude/settings.json` — every project (recommended).
    User,
    /// `.claude/settings.json` — shared lifecycle hooks; configure native telemetry separately.
    Project,
    /// `.claude/settings.local.json` — per-project lifecycle hooks only.
    Local,
}

impl Scope {
    fn key(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Project => "project",
            Scope::Local => "local",
        }
    }
}

/// The transform applied to the endpoint captured by `--insert`. Mirrors `ExportMode`'s variants
/// to keep `clap` out of `core`; `as_export` maps them, so keep the two in sync if a transform is added.
#[derive(Clone, Copy, ValueEnum)]
pub enum InsertMode {
    /// Forward byte-verbatim — the corporate collector keeps receiving exactly what it did.
    Raw,
    /// Forward with the project label injected — the corporate collector also gains attribution.
    Enriched,
}

impl InsertMode {
    fn as_export(self) -> ExportMode {
        match self {
            InsertMode::Raw => ExportMode::Raw,
            InsertMode::Enriched => ExportMode::Enriched,
        }
    }
}

pub fn run(scope: Scope, print: bool, remove: bool, dry_run: bool) -> i32 {
    let hook_cmd = cs::hook_command();
    // One resolution per run, so every wiring decision below is taken against the same registry.
    let registry = cs::registry_for_wiring(&hatel_core::Config::load_resilient());
    // Wire only the events some loaded Kind binds (plus SessionStart for the index).
    let events = cs::active_events(&registry);

    if print {
        let snippet = if matches!(scope, Scope::User) {
            cs::render_snippet(&hook_cmd, &events)
        } else {
            cs::render_hook_snippet(&hook_cmd, &events)
        };
        print!("{snippet}");
        return 0;
    }

    let Some(path) = cs::scope_path(scope.key()) else {
        eprintln!(
            "init: cannot resolve the {} settings path (no home directory?)",
            scope.key()
        );
        return 1;
    };

    if remove {
        return remove_wiring(&path, scope, dry_run);
    }

    // Start from the existing file, or an empty object if absent. Refuse to write over a file
    // we couldn't parse or that isn't an object — clobbering it would lose the user's settings.
    let mut settings = match cs::read_json(&path) {
        cs::Load::Found(v) if v.is_object() => v,
        cs::Load::Absent => Value::Object(Default::default()),
        cs::Load::Found(_) => {
            eprintln!(
                "init: {} is not a JSON object; refusing to overwrite",
                path.display()
            );
            return 1;
        }
        cs::Load::Malformed(e) => {
            eprintln!(
                "init: {} is malformed ({e}); fix or remove it first",
                path.display()
            );
            return 1;
        }
        cs::Load::Unreadable(e) => {
            eprintln!("init: {} is unreadable ({e})", path.display());
            return 1;
        }
    };

    let elsewhere = cs::sent_elsewhere(&cs::effective_env(&cs::scope_files(), cs::process_env()));
    let rep = if matches!(scope, Scope::User) {
        cs::wire(&mut settings, &hook_cmd, &events, &elsewhere)
    } else {
        cs::wire_hooks(&mut settings, &hook_cmd, &events)
    };

    // An advisory key the user set differently (e.g. an endpoint repointed at a corporate
    // collector) — telemetry still flows, so note it but don't fail.
    for (k, existing) in &rep.env_conflicts {
        eprintln!(
            "  ⚠ {k} already set to {existing} — left as-is (re-point the receiver or edit by hand)"
        );
    }
    // A required key set so telemetry can't flow (disabled / wrong exporter). We won't overwrite
    // the user's value, but the wiring isn't functional, so this drives a non-zero exit.
    for (k, existing) in &rep.env_blocked {
        eprintln!(
            "  ✗ {k}={existing} keeps native telemetry off — left as-is; set it to the collector value to capture cost/tokens"
        );
    }
    if !rep.env_withheld.is_empty() {
        let withheld = rep.env_withheld.join(", ");
        for (signal, endpoint) in &elsewhere {
            eprintln!("  ⚠ {} go to {endpoint}, not to hatel", signal.as_str());
        }
        eprintln!(
            "  ⚠ left {withheld} unset, since setting it would change what is sent there; \
             `hatel init --insert` records the stream here and forwards it on"
        );
    }

    // Structural malformation is different again: refuse rather than persist a half-wired file.
    // This writes nothing (the in-memory value isn't saved on this path).
    if rep.malformed() {
        if rep.env_not_object {
            eprintln!(
                "init: `env` in {} is not an object — fix it first",
                path.display()
            );
        }
        if rep.hooks_not_object {
            eprintln!(
                "init: `hooks` in {} is not an object — fix it first",
                path.display()
            );
        }
        for ev in &rep.events_conflicts {
            eprintln!(
                "init: hooks.{ev} in {} is not an array — fix it first",
                path.display()
            );
        }
        return 1;
    }

    warn_if_hook_missing(&hook_cmd);

    if rep.changed() {
        if !dry_run && let Err(e) = write_atomic(&path, &settings) {
            eprintln!("init: failed to write {}: {e}", path.display());
            return 1;
        }
        let wired = if dry_run { "would wire" } else { "wired" };
        println!("{wired} {} ({} scope)", path.display(), scope.key());
        if !rep.env_added.is_empty() {
            println!("  env:   +{}", rep.env_added.join(", "));
        }
        if !rep.events_added.is_empty() {
            println!("  hooks: +{}", rep.events_added.join(", "));
        }
        if !rep.events_cleared.is_empty() {
            // Stale wirings pruned (an event no Kind binds anymore) so nothing fires for nothing.
            println!("  hooks: -{}", rep.events_cleared.join(", "));
        }
    } else {
        println!("already wired: {}", path.display());
    }
    // A plugin binding an event hatel can't wire would silently never fire — surface it rather than
    // leave it a dead extension point.
    for ev in cs::unwireable_bindings(&registry) {
        eprintln!(
            "  ⚠ a plugin binds `{ev}`, which hatel does not wire — that binding never fires \
             (not a supported event)"
        );
    }
    if !matches!(scope, Scope::User) {
        println!(
            "native telemetry: configure your shell, user or managed settings; project/local scope wires hooks only"
        );
    }
    if !dry_run {
        println!("verify with `hatel doctor`");
    }

    // The hooks are in place, but a blocked required key means native telemetry won't be
    // captured — report that as failure so an installer or script can act on it.
    i32::from(!rep.env_blocked.is_empty())
}

/// Insert hatel in front of an existing corporate OTLP endpoint. Captures the current endpoint
/// (and its auth headers) as a `config.toml` export target, then repoints Claude Code at the local
/// receiver — keeping the corporate collector while routing the stream through hatel. It operates
/// on whichever scope sets the endpoint, overwriting it there so the repoint actually takes effect.
/// A managed-locked endpoint can't be repointed and is refused; an endpoint already local, or none
/// at all, is a no-op with guidance.
pub fn insert(mode: InsertMode) -> i32 {
    let registry = cs::registry_for_wiring(&hatel_core::Config::load_resilient());
    let files = cs::scope_files();
    let env = cs::effective_env(&files, cs::process_env());

    // `--insert` models a single general endpoint. A per-signal override (metrics/logs) is a split
    // topology it can't express, so refuse rather than capture the wrong endpoint.
    if env.contains_key("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")
        || env.contains_key("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT")
    {
        eprintln!(
            "init --insert: a per-signal OTLP endpoint (…_METRICS_ENDPOINT / …_LOGS_ENDPOINT) is set; \
             --insert handles a single endpoint. Configure config.toml [[export]] and repoint those by hand."
        );
        return 1;
    }

    let Some((endpoint, scope)) = env
        .get("OTEL_EXPORTER_OTLP_ENDPOINT")
        .map(|(e, s)| (e.clone(), *s))
    else {
        println!(
            "init --insert: no OTEL_EXPORTER_OTLP_ENDPOINT is set — there's no collector to insert in \
             front of. Run `hatel init` to point Claude Code at hatel directly."
        );
        return 0;
    };

    if cs::is_local_receiver(&endpoint) {
        println!(
            "init --insert: Claude Code already points at the local receiver ({endpoint}) — nothing \
             to insert. Add [[export]] targets to config.toml to forward onward."
        );
        return 0;
    }

    if scope == "managed" {
        eprintln!(
            "init --insert: the endpoint is managed-locked to {endpoint}; it can't be repointed, so \
             hatel can't sit in front of it (only the hook ledger is available). Ask IT to route \
             Claude Code at the local receiver."
        );
        return 1;
    }

    if scope == "process" {
        eprintln!(
            "init --insert: the endpoint comes from this process's environment; configure config.toml [[export]] and repoint the launch environment by hand"
        );
        return 1;
    }

    // Read and validate the settings file we'll repoint FIRST — so a malformed settings file is
    // caught before config.toml is written, leaving no orphaned export target on failure.
    let Some(path) = cs::scope_path(scope) else {
        eprintln!("init --insert: cannot resolve the {scope} settings path");
        return 1;
    };
    let mut settings = match cs::read_json(&path) {
        cs::Load::Found(v) if v.is_object() => v,
        cs::Load::Absent => Value::Object(Default::default()),
        cs::Load::Found(_) => {
            eprintln!(
                "init --insert: {} is not a JSON object; refusing to overwrite",
                path.display()
            );
            return 1;
        }
        cs::Load::Malformed(e) => {
            eprintln!(
                "init --insert: {} is malformed ({e}); fix or remove it first",
                path.display()
            );
            return 1;
        }
        cs::Load::Unreadable(e) => {
            eprintln!("init --insert: {} is unreadable ({e})", path.display());
            return 1;
        }
    };

    // Prepare and validate the settings repoint fully IN MEMORY before persisting anything — wire
    // hooks + the required telemetry env, and reject a structurally malformed env/hooks block here,
    // so neither the config nor the settings file is touched if the settings can't be wired.
    let events = cs::active_events(&registry);
    // Every signal goes to the local receiver once `repoint` has run, so none is withheld.
    let rep = cs::wire(
        &mut settings,
        &cs::hook_command(),
        &events,
        &Default::default(),
    );
    if rep.malformed() {
        eprintln!(
            "init --insert: {} has a malformed env/hooks block — fix it first",
            path.display()
        );
        return 1;
    }
    // A required telemetry key the user set so native telemetry can't flow (disabled / non-OTLP
    // exporter) — the repoint below still proceeds, but nothing reaches hatel until it's fixed, so
    // surface it and drive a non-zero exit, exactly as `run` does. The advisory endpoint/protocol
    // are never here (they go to env_conflicts) — insert overwrites those itself below.
    for (k, existing) in &rep.env_blocked {
        eprintln!(
            "  ✗ {k}={existing} keeps native telemetry off — left as-is; set it to the collector value to capture cost/tokens"
        );
    }

    // The destination keeps every signal the general endpoint carried to it, traces included
    // unless their own endpoint already sends them elsewhere.
    let mut signals = BTreeSet::from(cs::RECORDED_SIGNALS);
    if !env.contains_key(&cs::otlp_signal_variable(OtlpSignal::Traces, "ENDPOINT")) {
        signals.insert(OtlpSignal::Traces);
    }
    if let Err(error) = repoint(&mut settings, &env, scope, &signals) {
        eprintln!("init --insert: {error}");
        return 1;
    }

    // Capture the corporate endpoint (and its auth headers) as a forward target. Refuse to clobber
    // an existing-but-broken config rather than overwrite it.
    let mut export = match ExportConfig::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("init --insert: existing export config is invalid ({e}); fix it first");
            return 1;
        }
    };
    let raw_headers = env
        .get("OTEL_EXPORTER_OTLP_HEADERS")
        .map(|(v, _)| v.clone());
    // A segment that doesn't yield a `key=value` (no `=`, or an empty key) is dropped — warn (it
    // may be the collector's auth), consistent with how `emit` warns on a dropped field.
    if let Some(raw) = &raw_headers {
        let dropped = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|s| s.split_once('=').is_none_or(|(k, _)| k.trim().is_empty()))
            .count();
        if dropped > 0 {
            // Count only — a malformed segment may carry a secret value (e.g. an empty-key
            // `=token`), so its contents are never logged.
            eprintln!(
                "  ⚠ ignored {dropped} malformed OTLP header segment(s) (each needs `key=value`)"
            );
        }
    }
    let headers = raw_headers
        .as_deref()
        .map(parse_otlp_headers)
        .unwrap_or_default();
    export.upsert(ExportTarget {
        endpoint: endpoint.clone(),
        mode: mode.as_export(),
        signals,
        kinds: Default::default(),
        retry_attempts: 8,
        queue_days: 7,
        queue_bytes: 64 * 1024 * 1024,
        // Insert forwards every project and account; a `projects`, `exclude_projects` or
        // `accounts` filter is added by editing config.toml when a destination should see less.
        projects: ProjectFilter::All,
        accounts: AccountFilter::All,
        headers,
        timeout_ms: None,
    });
    let cfg_path = match export.save() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("init --insert: {e}");
            return 1;
        }
    };

    if let Err(e) = write_atomic(&path, &settings) {
        eprintln!("init --insert: failed to write {}: {e}", path.display());
        return 1;
    }

    println!("inserted hatel in front of {endpoint}:");
    println!(
        "  export: captured {endpoint} as a {} target in {}",
        mode.as_export().as_str(),
        cfg_path.display()
    );
    println!(
        "  wiring: repointed Claude Code ({scope} scope) at {} (http/json)",
        cs::DEFAULT_ENDPOINT
    );
    println!(
        "  note:   Claude Code now sends http/json to hatel, which forwards to {endpoint} — \
         ensure that collector accepts http/json (most do)"
    );
    warn_if_hook_missing(&cs::hook_command());
    println!("run `hatel serve` (or `hatel service`) to start forwarding, then `hatel doctor`");
    // Non-zero if a required key keeps native telemetry off, so an installer/script sees that the
    // repoint succeeded but the stream won't flow yet — the same contract as `run`.
    i32::from(!rep.env_blocked.is_empty())
}

fn repoint(
    settings: &mut Value,
    env: &cs::Env,
    scope: &str,
    signals: &BTreeSet<OtlpSignal>,
) -> Result<(), String> {
    let generic = "OTEL_EXPORTER_OTLP_PROTOCOL";
    let signals: Vec<String> = signals
        .iter()
        .map(|signal| cs::otlp_signal_variable(*signal, "PROTOCOL"))
        .collect();
    for signal in &signals {
        let key = if env.contains_key(signal) {
            signal.as_str()
        } else {
            generic
        };
        if let Some((value, source)) = env.get(key)
            && value != "http/json"
            && *source != scope
        {
            return Err(format!(
                "{key} comes from {source}; set it to http/json there before inserting the local receiver"
            ));
        }
    }
    let values = settings
        .get_mut("env")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| "settings env must be an object".to_string())?;
    values.insert(
        "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
        json!(cs::DEFAULT_ENDPOINT),
    );
    values.insert(generic.to_string(), json!("http/json"));
    for signal in signals {
        if values.contains_key(&signal) {
            values.insert(signal, json!("http/json"));
        }
    }
    Ok(())
}

/// Warn if the hook command we just wired points at a binary that isn't there — a CLI-only
/// install would otherwise leave Claude Code trying to spawn a missing file on every event. Only
/// checked for the absolute path we resolve beside the CLI; a bare name (resolution failed)
/// can't be checked against `PATH` here.
fn warn_if_hook_missing(hook_cmd: &str) {
    let p = Path::new(hook_cmd);
    if p.is_absolute() && !p.exists() {
        eprintln!("  ⚠ the hook binary isn't at {hook_cmd} yet — install hatel-hook beside hatel");
    }
}

/// Remove this collector's wiring from a scope (the inverse of wiring). Strips only our hook
/// entries; leaves the `env` block (Claude Code's native telemetry config) and reports it.
fn remove_wiring(path: &Path, scope: Scope, dry_run: bool) -> i32 {
    let mut settings = match cs::read_json(path) {
        cs::Load::Found(v) if v.is_object() => v,
        cs::Load::Absent => {
            println!("not wired: {} does not exist", path.display());
            return 0;
        }
        cs::Load::Found(_) => {
            eprintln!("init: {} is not a JSON object", path.display());
            return 1;
        }
        cs::Load::Malformed(e) => {
            eprintln!(
                "init: {} is malformed ({e}); fix or remove it first",
                path.display()
            );
            return 1;
        }
        cs::Load::Unreadable(e) => {
            eprintln!("init: {} is unreadable ({e})", path.display());
            return 1;
        }
    };

    let rep = cs::unwire(&mut settings);
    if !rep.changed() {
        println!("no hatel hooks in {}", path.display());
        return 0;
    }

    if !dry_run && let Err(e) = write_atomic(path, &settings) {
        eprintln!("init: failed to write {}: {e}", path.display());
        return 1;
    }

    let unwired = if dry_run { "would unwire" } else { "unwired" };
    println!("{unwired} {} ({} scope)", path.display(), scope.key());
    println!("  hooks: -{}", rep.events_cleared.join(", "));
    println!(
        "  env left as-is — Claude Code's native telemetry config; remove by hand if you no longer want it"
    );
    0
}

/// Write JSON atomically: serialize to a temp file beside the target, fsync, then rename over
/// it, so a crash mid-write can never leave a half-written settings file. Pretty-printed with a
/// trailing newline to stay diff- and editor-friendly.
fn write_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    text.push('\n');

    let tmp = tmp_sibling(path);
    {
        // Create the temp private (0o600) from the start, so the full contents never sit at a
        // world-readable default in the window before the final mode is applied.
        let mut f = create_private(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    inherit_mode(&tmp, path)?;
    std::fs::rename(&tmp, path)
}

/// Create (truncating) a file owner-only from the start — `0o600` on Unix. A no-op for mode bits
/// off Unix.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(path)
}

/// Don't widen permissions when rewriting: copy the existing file's mode onto the temp before it
/// replaces the original, so a user who locked their `settings.json` down (it may hold other
/// secrets) keeps that mode. A new file stays at the `0o600` it was created with — private by
/// default, since it's per-user config. No-op off Unix, where mode bits don't apply.
#[cfg(unix)]
fn inherit_mode(tmp: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    if let Ok(meta) = std::fs::metadata(target) {
        std::fs::set_permissions(
            tmp,
            std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777),
        )?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn inherit_mode(_tmp: &Path, _target: &Path) -> std::io::Result<()> {
    Ok(())
}

fn tmp_sibling(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".init-tmp-{}", std::process::id()));
    path.with_file_name(name)
}

#[cfg(test)]
mod insert_tests {
    use super::*;

    #[test]
    fn repoint_updates_owned_protocols_and_rejects_external_conflicts_before_mutation() {
        for source in ["user", "process", "managed"] {
            let mut settings = json!({"env": {"OTEL_EXPORTER_OTLP_METRICS_PROTOCOL": "grpc"}});
            let before = settings.clone();
            let env = [(
                "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL".to_string(),
                ("grpc".to_string(), source),
            )]
            .into_iter()
            .collect();
            let result = repoint(&mut settings, &env, "user", &cs::RECORDED_SIGNALS.into());
            if source == "user" {
                assert!(result.is_ok());
                assert_eq!(
                    settings["env"]["OTEL_EXPORTER_OTLP_METRICS_PROTOCOL"],
                    "http/json"
                );
                assert_eq!(
                    settings["env"]["OTEL_EXPORTER_OTLP_ENDPOINT"],
                    cs::DEFAULT_ENDPOINT
                );
            } else {
                assert!(result.is_err());
                assert_eq!(settings, before);
            }
        }
    }

    #[test]
    fn repoint_requires_http_json_for_every_signal_it_routes_through_the_receiver() {
        let env: cs::Env = [(
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL".to_string(),
            ("grpc".to_string(), "process"),
        )]
        .into_iter()
        .collect();
        let mut signals = BTreeSet::from(cs::RECORDED_SIGNALS);
        assert!(repoint(&mut json!({"env": {}}), &env, "user", &signals).is_ok());
        signals.insert(OtlpSignal::Traces);
        assert!(repoint(&mut json!({"env": {}}), &env, "user", &signals).is_err());
    }
}
