//! Schema loading — core (embedded) plus plugin TOML files, merged into one
//! `Registry`. This is the single path through which any Kind enters the system,
//! so the no-collision guarantee holds uniformly for core and plugins.

use serde::{Deserialize, Serialize};

use crate::registry::{HookBinding, KindSpec, KindSpecRaw, Registry};
use crate::{Config, Error, Result, sink};

const CORE_TOML: &str = include_str!("../core.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SchemaFile {
    #[serde(default)]
    tracked_metrics: Vec<String>,
    #[serde(default)]
    counted_events: Vec<String>,
    #[serde(default)]
    kind: Vec<KindSpecRaw>,
    #[serde(default)]
    binding: Vec<HookBinding>,
}

fn merge(reg: &mut Registry, src: &str, path: &str, native: bool) -> Result<()> {
    let file: SchemaFile = toml::from_str(src).map_err(|e| Error::SchemaParse {
        path: path.to_string(),
        source: e,
    })?;
    if !native && (!file.tracked_metrics.is_empty() || !file.counted_events.is_empty()) {
        return Err(Error::InvalidSpec {name:path.into(),reason:"plugins declare kinds and bindings; native metric/event counters belong to the Claude Code adapter".into()});
    }
    reg.tracked_metrics.extend(file.tracked_metrics);
    reg.counted_events.extend(file.counted_events);
    for raw in file.kind {
        reg.add_kind(KindSpec::from_raw(raw)?)?;
    }
    for binding in file.binding {
        reg.bind(binding)?;
    }
    Ok(())
}

pub fn load_core() -> Result<Registry> {
    let mut reg = Registry::new();
    merge(&mut reg, CORE_TOML, "<core>", true)?;
    Ok(reg)
}

fn load_plugin(reg: &mut Registry, path: &std::path::Path) -> Result<()> {
    let src = std::fs::read_to_string(path)
        .map_err(|e| Error::Io(format!("read plugin {}: {e}", path.display())))?;
    merge(reg, &src, &path.display().to_string(), false)
}

/// Core schema plus every plugin, merged in order. Strict: any error fails the whole
/// build (used by `serve` / `report` / `kinds` / `doctor`, where loud is correct).
pub fn build_registry(cfg: &Config) -> Result<Registry> {
    let mut reg = load_core()?;
    for path in &cfg.plugins {
        load_plugin(&mut reg, path)?;
    }
    if let Ok(export) = &cfg.export {
        for target in &export.targets {
            if let Some(kind) = target.kinds.iter().find(|kind| reg.kind(kind).is_none()) {
                return Err(Error::InvalidExport(format!(
                    "selected Kind {kind:?} is not registered"
                )));
            }
        }
    }
    Ok(reg)
}

/// Historical selection affects only readers; it never replaces the recording registry.
pub fn build_query_registry(
    cfg: &Config,
    kind: Option<&str>,
    contract: Option<&str>,
) -> Result<Registry> {
    let reg = build_registry(cfg)?;
    let Some(contract) = contract else {
        return Ok(reg);
    };
    let kind =
        kind.ok_or_else(|| Error::InvalidPayload("contract selection requires a Kind".into()))?;
    if reg
        .kind(kind)
        .is_some_and(|spec| spec.schema_id == contract)
    {
        return Ok(reg);
    }
    let historical = crate::catalog::select(cfg, kind, contract)?;
    let mut selected = Registry::new();
    for spec in reg.kinds().filter(|spec| spec.name != kind) {
        selected.add_kind(spec.clone())?;
    }
    selected.add_kind(historical)?;
    Ok(selected)
}

#[derive(Debug, Serialize)]
pub struct Inventory {
    pub unreadable_kinds: Option<UnreadableKinds>,
    /// The contracts records are stored under other than the ones the loaded Kinds carry.
    pub stored_contracts: Vec<crate::catalog::StoredContract>,
    pub storage_error: Option<String>,
}

impl Inventory {
    pub fn inspect(reg: &Registry, cfg: &Config) -> Self {
        let (unreadable_kinds, mut storage_error) = match UnreadableKinds::detect(reg, cfg) {
            Ok(found) => (found, None),
            Err(error) => (None, Some(error.to_string())),
        };
        let stored_contracts = match crate::catalog::stored(cfg) {
            Ok(mut contracts) => {
                contracts.retain(|stored| {
                    reg.kind(&stored.definition.name)
                        .is_none_or(|loaded| loaded.schema_id != stored.schema_id)
                });
                contracts
            }
            Err(error) => {
                storage_error.get_or_insert_with(|| error.to_string());
                Vec::new()
            }
        };
        Self {
            unreadable_kinds,
            stored_contracts,
            storage_error,
        }
    }
}

/// Resilient build for the hook: core must load, then each plugin is merged into a
/// throwaway copy first — a bad plugin is logged and skipped (never silencing core or
/// the other plugins, and never leaving a half-merged registry), the rest still load.
pub fn build_registry_resilient(cfg: &Config) -> Registry {
    let mut reg = match load_core() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("hatel: core schema error ({e})");
            return Registry::default();
        }
    };
    for path in &cfg.plugins {
        let mut trial = reg.clone();
        match load_plugin(&mut trial, path) {
            Ok(()) => reg = trial,
            Err(e) => eprintln!("hatel: skipping plugin {} ({e})", path.display()),
        }
    }
    reg
}

/// The other half of [`build_registry`]: the Kinds the store holds that no loaded schema declares.
/// Their collection worked and every query is blind to them, which no check of the wiring can
/// surface — nothing about the wiring is wrong. Carried by every surface that presents a Kind
/// inventory or an answer computed over one, so a partial registry never reads as a complete one.
#[derive(Debug, Clone, Serialize)]
pub struct UnreadableKinds {
    pub names: Vec<String>,
    /// The surface that would have to list their schema, from [`crate::config::PluginSource`].
    pub plugin_source: String,
    /// The date (UTC) by which a running receiver's retention sweep removes the last of them if
    /// nothing writes them again — the answer for a Kind retired on purpose, which needs no plugin. `None` when the store
    /// cannot say when one of them was last written.
    pub expires_by: Option<String>,
}

impl UnreadableKinds {
    /// `None` when every stored Kind is declared. A store that cannot be enumerated is an error
    /// rather than an empty answer: "nothing was collected" and "nothing could be looked at" are
    /// the two answers a diagnostic must never confuse.
    pub fn detect(reg: &Registry, cfg: &Config) -> std::io::Result<Option<Self>> {
        let names: Vec<String> = sink::stored_kinds(cfg)?
            .into_iter()
            .filter(|k| reg.kind(k).is_none())
            .collect();
        if names.is_empty() {
            return Ok(None);
        }
        let expires_by = names
            .iter()
            .map(|kind| sink::last_written(cfg, kind).map(|last| cfg.stored_until(kind, last)))
            .collect::<Option<Vec<i64>>>()
            .and_then(|until| until.into_iter().max())
            .and_then(|until| jiff::Timestamp::from_second(until).ok())
            .map(|t| t.strftime("%Y-%m-%d").to_string());
        Ok(Some(Self {
            names,
            plugin_source: cfg.plugin_source.label(),
            expires_by,
        }))
    }
}

impl std::fmt::Display for UnreadableKinds {
    /// One sentence — the gap, its consequence, and the surface that closes it — so a diagnostic,
    /// a report caveat and a Kind listing prescribe the same fix in the same words.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the ledger holds {}, which no loaded schema declares — those records stay \
             outside this registry; load their plugin in {} or explicitly select an available \
             stored definition with --contract",
            self.names.join(", "),
            self.plugin_source
        )?;
        if let Some(date) = &self.expires_by {
            write!(
                f,
                "; if nothing writes them again, a running receiver removes the last of them by {date}"
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unknown_top_level_key() {
        // `tracked_metric` (singular) or a `[[kindz]]` typo must fail here — the single loader is
        // the one place such a mistake can be caught, and silently dropping it would no-op a whole
        // Kind or metric list with no diagnostic.
        let r: std::result::Result<SchemaFile, _> = toml::from_str("tracked_metric = []");
        assert!(r.is_err(), "unknown top-level schema key must be rejected");
    }

    #[test]
    fn core_schema_loads_under_deny_unknown_fields() {
        // Guard: the strict schema must still accept the embedded core TOML in full.
        assert!(load_core().is_ok());
    }

    #[test]
    fn snapshots_require_a_nonempty_typed_identity() {
        let schema = r#"
[[kind]]
name = "state"
mode = "snapshot"
identity = "id"
fields = { id = { type = "string", required = true }, status = { type = "string" } }
group_key = "status"
"#;
        let mut registry = Registry::new();
        merge(&mut registry, schema, "<test>", false).unwrap();
        for invalid in [
            schema.replace("mode = \"snapshot\"", "mode = \"unknown\""),
            schema.replace("identity = \"id\"", ""),
            schema.replace("identity = \"id\"", "identity = \"missing\""),
            schema.replace("required = true", "required = false"),
            schema.replace(
                "type = \"string\", required",
                "type = \"integer\", required",
            ),
        ] {
            assert!(merge(&mut Registry::new(), &invalid, "<test>", false).is_err());
        }
        for invalid in [
            serde_json::json!({}),
            serde_json::json!({"id":""}),
            serde_json::json!({"id":1}),
        ] {
            assert!(
                crate::make_envelope(
                    "state",
                    serde_json::from_value(invalid).unwrap(),
                    &registry,
                    true
                )
                .is_err()
            );
        }
        assert!(
            crate::make_envelope(
                "state",
                serde_json::from_value(serde_json::json!({"id":"one"})).unwrap(),
                &registry,
                true
            )
            .is_ok()
        );
    }

    #[test]
    fn checks_keep_missing_measurements_distinct_from_zero() {
        let registry = load_core().unwrap();
        let record = |payload| {
            crate::make_envelope(
                "check",
                serde_json::from_value(payload).unwrap(),
                &registry,
                true,
            )
        };
        let reused = record(serde_json::json!({"name":"lint","outcome":"reused"})).unwrap();
        assert!(!reused.payload.contains_key("duration_s"));
        let zero =
            record(serde_json::json!({"name":"lint","outcome":"passed","duration_s":0})).unwrap();
        assert_eq!(zero.payload["duration_s"], 0);
        assert!(record(serde_json::json!({"name":"lint","duration_s":1})).is_err());
        assert!(
            record(serde_json::json!({"name":"lint","outcome":"passed","duration_s":"1"})).is_err()
        );
    }
}
