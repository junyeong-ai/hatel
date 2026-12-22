//! The open, parity-checked registry — the single extension surface.
//!
//! A `KindSpec` is the one declaration of a Kind: its allow-list, group key,
//! redaction set, and report weight all live in one place, so the four facets
//! cannot drift. Core and plugins contribute specs and hook bindings through the
//! exact same path (see `schema.rs`); the only difference is which TOML file they
//! come from.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, Result};

pub const METADATA_FIELDS: &[&str] = &[
    "metadata.record_id",
    "metadata.project.key",
    "metadata.project.label",
    "metadata.source",
    "metadata.run_id",
    "metadata.correlation_id",
    "metadata.kind_version",
    "metadata.schema_id",
    "metadata.observed_at",
];

/// A validated Kind declaration.
#[derive(Debug, Clone)]
pub struct KindSpec {
    pub name: String,
    pub mode: KindMode,
    /// Allow-list: the only keys that survive sanitization. Single source of truth.
    pub fields: BTreeSet<String>,
    pub field_specs: BTreeMap<String, FieldSpec>,
    pub version: u32,
    pub schema_id: String,
    /// Field that identifies a record when aggregating in reports.
    pub group_key: String,
    /// Fields hashed before write (e.g. a raw user identifier).
    pub redact: BTreeSet<String>,
    /// Numeric fields a report sums per group (durations, counts, costs). Ordered:
    /// the first is the primary metric a report ranks groups by; all are displayed.
    pub measures: Vec<String>,
    /// The field identifying the entity a record describes, when several records can describe
    /// the same one — a lifecycle event that fires at every turn boundary, not once per entity.
    /// Event reports select the earliest matching record per group. Snapshot reports select
    /// the latest record per project and entity before applying payload filters or grouping.
    pub identity: Option<String>,
    /// What a record is and what its figures do not say, for whoever queries the Kind.
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KindMode {
    #[default]
    Event,
    Snapshot,
}

/// The raw, deserialized form of a `[[kind]]` table before validation.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct KindSpecRaw {
    pub name: String,
    #[serde(default)]
    pub mode: KindMode,
    pub fields: BTreeMap<String, FieldSpec>,
    #[serde(default = "default_version")]
    pub version: u32,
    pub group_key: String,
    #[serde(default)]
    pub redact: Vec<String>,
    #[serde(default)]
    pub measures: Vec<String>,
    #[serde(default)]
    pub identity: Option<String>,
    /// Explains the Kind without defining it, so it is in neither the contract's digest nor the
    /// stored definition: rewording it leaves no new contract in a ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

fn default_version() -> u32 {
    1
}

#[derive(Debug, Clone, Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    String,
    Number,
    Integer,
    Boolean,
    Array,
    Object,
    Any,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    #[serde(rename = "type")]
    pub field_type: FieldType,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

impl FieldType {
    pub fn accepts(&self, value: &serde_json::Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Number => value.as_f64().is_some_and(f64::is_finite),
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Boolean => value.is_boolean(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
            Self::Any => !value.is_null(),
        }
    }
}

/// A Kind name is an identifier people and tools type and match exactly — `--kind`, report
/// sections, exported event names — so it is ASCII letters, digits and `.` `_` `-` only.
pub fn is_valid_kind_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

impl KindSpec {
    pub fn query_field(&self, name: &str) -> bool {
        self.fields.contains(name) || name == "project" || METADATA_FIELDS.contains(&name)
    }

    pub fn from_raw(raw: KindSpecRaw) -> Result<KindSpec> {
        let field_specs = raw.fields;
        let fields: BTreeSet<String> = field_specs.keys().cloned().collect();
        let invalid = |reason: String| Error::InvalidSpec {
            name: raw.name.clone(),
            reason,
        };
        if raw.version == 0 {
            return Err(invalid("version must be positive".into()));
        }
        if !is_valid_kind_name(&raw.name) {
            return Err(invalid(
                "name must be non-empty and use only [A-Za-z0-9._-]".to_string(),
            ));
        }
        if fields.iter().any(|name| name.starts_with("metadata.")) {
            return Err(invalid(
                "metadata.* is reserved for common record context".into(),
            ));
        }
        if !fields.contains(&raw.group_key) && !METADATA_FIELDS.contains(&raw.group_key.as_str()) {
            return Err(invalid(format!(
                "group_key '{}' not in fields",
                raw.group_key
            )));
        }
        let redact: BTreeSet<String> = raw.redact.into_iter().collect();
        if let Some(r) = redact.iter().find(|r| !fields.contains(*r)) {
            return Err(invalid(format!("redact field '{r}' not in fields")));
        }
        if let Some(m) = raw.measures.iter().find(|m| !fields.contains(*m)) {
            return Err(invalid(format!("measure '{m}' not in fields")));
        }
        if let Some(identity) = &raw.identity
            && !fields.contains(identity)
        {
            return Err(invalid(format!("identity '{identity}' not in fields")));
        }
        if raw.mode == KindMode::Snapshot
            && !raw.identity.as_ref().is_some_and(|identity| {
                field_specs[identity].required
                    && field_specs[identity].field_type == FieldType::String
            })
        {
            return Err(invalid(
                "snapshot mode requires an identity declared as a required string field".into(),
            ));
        }
        if raw.measures.iter().any(|measure| redact.contains(measure)) {
            return Err(invalid("numeric measures cannot be redacted".into()));
        }
        let schema_id = format!(
            "v2:{}",
            fingerprint(
                &raw.name,
                raw.mode,
                raw.version,
                &field_specs,
                &redact,
                raw.identity.as_deref()
            )
        );
        for measure in &raw.measures {
            if !matches!(
                field_specs[measure].field_type,
                FieldType::Number | FieldType::Integer
            ) {
                return Err(invalid(format!("measure '{measure}' must be numeric")));
            }
        }
        Ok(KindSpec {
            name: raw.name,
            mode: raw.mode,
            fields,
            field_specs,
            version: raw.version,
            schema_id,
            group_key: raw.group_key,
            redact,
            measures: raw.measures,
            identity: raw.identity,
            description: raw.description,
        })
    }

    /// What the ledger stores beside the records written under this contract.
    pub fn definition(&self) -> KindSpecRaw {
        KindSpecRaw {
            name: self.name.clone(),
            mode: self.mode,
            fields: self.field_specs.clone(),
            version: self.version,
            group_key: self.group_key.clone(),
            redact: self.redact.iter().cloned().collect(),
            measures: self.measures.clone(),
            identity: self.identity.clone(),
            description: None,
        }
    }

    /// Whether records written under `writer` keep their meaning when read under this definition.
    /// Each field declared here must have the same type, unit and redaction in the writer, and a
    /// required one must have been required there; a field only the writer declared is outside
    /// this allow-list. Name, version and mode must match: a version is the declared marker of a
    /// change in meaning, and the mode decides whether a record is an occurrence or a state. A
    /// snapshot's identity names the entity each stored state belongs to and was validated when it
    /// was written, so it must match too; an event's identity only chooses which occurrence a
    /// query counts.
    pub fn reads(&self, writer: &KindSpec) -> bool {
        self.name == writer.name
            && self.version == writer.version
            && self.mode == writer.mode
            && (self.mode == KindMode::Event || self.identity == writer.identity)
            && self.field_specs.iter().all(|(name, field)| {
                writer
                    .field_specs
                    .get(name)
                    .map_or(!field.required, |written| {
                        written.field_type == field.field_type
                            && written.unit == field.unit
                            && (written.required || !field.required)
                            && writer.redact.contains(name) == self.redact.contains(name)
                    })
            })
    }

    /// Whether a record written under `writer` may leave the machine under this definition: it
    /// reads the record and still declares every field the record can carry, so a field removed
    /// from the allow-list is never sent from a record queued before the removal.
    pub fn exports(&self, writer: &KindSpec) -> bool {
        self.reads(writer)
            && writer
                .field_specs
                .keys()
                .all(|name| self.field_specs.contains_key(name))
    }
}

/// The digest of everything that fixes what a stored record means. Its serialization is part of
/// every identifier already stamped, so changing it requires a new format prefix.
fn fingerprint(
    name: &str,
    mode: KindMode,
    version: u32,
    fields: &BTreeMap<String, FieldSpec>,
    redact: &BTreeSet<String>,
    identity: Option<&str>,
) -> String {
    let mut contract = serde_json::json!({"kind":name,"mode":mode,"version":version,"fields":fields,"redact":redact});
    if let Some(identity) = identity {
        contract["identity"] = identity.into();
    }
    blake3::hash(
        serde_json::to_string(&contract)
            .expect("schema serializes")
            .as_bytes(),
    )
    .to_hex()
    .to_string()
}

/// The source field(s) a `FieldMap` reads. A single key, or several tried in
/// order (the first present wins) — which lets a binding tolerate a field whose
/// exact name is version-sensitive without ever guessing a value. A key names a
/// top-level field of the event; a JSON Pointer (RFC 6901, starting with `/`) names
/// a value nested inside one. No hook event has a top-level key starting with `/`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum FromSpec {
    One(String),
    Many(Vec<String>),
}

impl FromSpec {
    fn keys(&self) -> &[String] {
        match self {
            FromSpec::One(s) => std::slice::from_ref(s),
            FromSpec::Many(v) => v,
        }
    }
}

/// A declarative transform from a hook stdin field into one payload field.
/// Exactly one outcome applies; an absent source or a non-matching transform
/// yields `None`, and the field is simply omitted — never fabricated.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldMap {
    #[serde(default)]
    pub from: Option<FromSpec>,
    /// Regex; the first capture group becomes the value.
    #[serde(default)]
    pub capture: Option<String>,
    /// Take the character length of the source string.
    #[serde(default)]
    pub len: bool,
    /// Emit a bool: whether the source field is present and non-null.
    #[serde(default)]
    pub present: bool,
    /// Take the final path component of the source string.
    #[serde(default)]
    pub basename: bool,
    /// Name the source path as the repository holding the event's `cwd` names it (see
    /// [`crate::project::repo_path`]).
    #[serde(default)]
    pub repo_path: bool,
    /// A constant value, independent of stdin.
    #[serde(default, rename = "const")]
    pub constant: Option<serde_json::Value>,
    /// Sources that must equal these values for the field to be written at all — how one binding
    /// keeps a field to the events it describes, such as an argument of one tool only. Equality is
    /// JSON equality, type included (`"1"` is not `1`), and a missing source matches nothing.
    #[serde(default)]
    pub when: BTreeMap<String, serde_json::Value>,
}

fn source<'a>(event: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    if key.starts_with('/') {
        event.pointer(key)
    } else {
        event.get(key)
    }
}

/// Whether a source names a pointer that reads nothing: RFC 6901 spells `~` and `/` inside a
/// segment as `~0` and `~1`, and any other `~` is an escape no key carries.
fn unreadable_pointer(key: &str) -> bool {
    key.starts_with('/')
        && key
            .split('~')
            .skip(1)
            .any(|rest| !rest.starts_with(['0', '1']))
}

/// The top-level field a source reads from: the key itself, or a pointer's first segment.
fn root_field(key: &str) -> std::borrow::Cow<'_, str> {
    match key.strip_prefix('/') {
        Some(pointer) => {
            let first = pointer.split('/').next().unwrap_or("");
            std::borrow::Cow::Owned(first.replace("~1", "/").replace("~0", "~"))
        }
        None => std::borrow::Cow::Borrowed(key),
    }
}

impl FieldMap {
    /// Reject an ambiguous map at startup rather than silently applying a priority
    /// order: at most one transform may be set, and a non-`const` map needs a `from`
    /// with at least one non-empty source key (a transform with no usable source
    /// would always omit — a dead mapping).
    fn validate(&self) -> std::result::Result<(), &'static str> {
        let transforms = [
            self.capture.is_some(),
            self.len,
            self.present,
            self.basename,
            self.repo_path,
        ]
        .iter()
        .filter(|x| **x)
        .count()
            + usize::from(self.constant.is_some());
        if transforms > 1 {
            return Err("at most one of capture/len/present/basename/repo_path/const may be set");
        }
        // A non-const map needs a `from` with at least one usable source key. Absent, an empty list
        // (`from = []`), or only blank keys (`from = ""`, `from = "/"`) are all the same dead
        // mapping — they would always omit — so reject them loudly at load rather than silently
        // emit nothing.
        if self.constant.is_none() {
            let has_source = self
                .from
                .as_ref()
                .is_some_and(|f| f.keys().iter().any(|k| !root_field(k).is_empty()));
            if !has_source {
                return Err("a non-const map needs a non-empty `from` source");
            }
        }
        if self.when.keys().any(|k| root_field(k).is_empty()) {
            return Err("a `when` condition needs a non-empty source");
        }
        let sources = self
            .from
            .as_ref()
            .map_or(&[][..], FromSpec::keys)
            .iter()
            .chain(self.when.keys());
        if sources.into_iter().any(|k| unreadable_pointer(k)) {
            return Err("a pointer source escapes `~` as `~0` and `/` as `~1`, and nothing else");
        }
        Ok(())
    }

    /// Whether this mapping reads `key`, as a source or as a condition — used to decide, per
    /// event, whether a synthetic field like `git_branch` is worth computing at all.
    pub fn references(&self, key: &str) -> bool {
        let from = self.from.as_ref().map_or(&[][..], FromSpec::keys);
        from.iter()
            .chain(self.when.keys())
            .any(|k| root_field(k) == key)
    }

    pub fn apply(&self, stdin: &serde_json::Value) -> Option<serde_json::Value> {
        if !self
            .when
            .iter()
            .all(|(k, want)| source(stdin, k) == Some(want))
        {
            return None;
        }
        if let Some(c) = &self.constant {
            return Some(c.clone());
        }
        let keys = self.from.as_ref()?.keys();
        if self.present {
            let has = keys
                .iter()
                .any(|k| source(stdin, k).is_some_and(|v| !v.is_null()));
            return Some(serde_json::Value::Bool(has));
        }
        // A source carrying null is a field the event left unset, which is the same as one it does
        // not carry: the next source is tried, and nothing is written if none answers.
        let value = keys
            .iter()
            .find_map(|k| source(stdin, k).filter(|v| !v.is_null()))?;
        if self.len {
            return Some(serde_json::Value::from(value.as_str()?.chars().count()));
        }
        if self.basename {
            let s = value.as_str()?;
            let base = std::path::Path::new(s)
                .file_name()
                .and_then(|x| x.to_str())
                .unwrap_or(s);
            return Some(serde_json::Value::from(base));
        }
        if self.repo_path {
            let cwd = stdin.get("cwd").and_then(serde_json::Value::as_str);
            return Some(serde_json::Value::from(crate::project::repo_path(
                value.as_str()?,
                cwd.unwrap_or(""),
            )));
        }
        if let Some(pat) = &self.capture {
            let re = regex::Regex::new(pat).ok()?;
            let caps = re.captures(value.as_str()?)?;
            return Some(serde_json::Value::from(caps.get(1)?.as_str()));
        }
        // One field holds one value. An object or an array at the source is a document the event
        // shaped, not a measurement, so it is omitted rather than stored whole.
        (!value.is_object() && !value.is_array()).then(|| value.clone())
    }
}

/// A hook event → Kind mapping with its field transforms.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookBinding {
    pub event: String,
    pub kind: String,
    #[serde(default)]
    pub map: BTreeMap<String, FieldMap>,
}

/// The merged set of Kinds, hook bindings, and tracked native signals. Built once
/// at startup from core + plugin TOML; collisions are a hard error there.
#[derive(Debug, Default, Clone)]
pub struct Registry {
    kinds: BTreeMap<String, KindSpec>,
    bindings: BTreeMap<String, Vec<HookBinding>>,
    pub tracked_metrics: BTreeSet<String>,
    pub counted_events: BTreeSet<String>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_kind(&mut self, spec: KindSpec) -> Result<()> {
        if self.kinds.contains_key(&spec.name) {
            return Err(Error::DuplicateKind(spec.name));
        }
        self.kinds.insert(spec.name.clone(), spec);
        Ok(())
    }

    pub fn bind(&mut self, binding: HookBinding) -> Result<()> {
        let invalid = |reason: String| Error::InvalidSpec {
            name: binding.kind.clone(),
            reason,
        };
        let Some(spec) = self.kinds.get(&binding.kind) else {
            return Err(invalid(format!(
                "binding for event '{}' targets unregistered kind",
                binding.event
            )));
        };
        // Every output field a binding writes must be allow-listed by the target Kind,
        // and every capture regex must compile — both checked here, loudly, at startup,
        // rather than silently dropping a mistyped field or a bad pattern at event time.
        for (out_field, map) in &binding.map {
            if out_field == "project" {
                return Err(invalid(format!(
                    "binding for event '{}' may not map 'project' — it is injected from the cwd",
                    binding.event
                )));
            }
            if !spec.fields.contains(out_field) {
                return Err(invalid(format!(
                    "binding for event '{}' writes field '{out_field}' not in the kind's fields",
                    binding.event
                )));
            }
            if let Err(reason) = map.validate() {
                return Err(invalid(format!(
                    "binding for event '{}' field '{out_field}': {reason}",
                    binding.event
                )));
            }
            if let Some(pattern) = &map.capture {
                match regex::Regex::new(pattern) {
                    Err(e) => {
                        return Err(invalid(format!(
                            "binding for event '{}' field '{out_field}' has an invalid capture regex: {e}",
                            binding.event
                        )));
                    }
                    // `apply` takes capture group 1, so a pattern with no group would
                    // silently never produce a value — reject it loudly here instead.
                    Ok(re) if re.captures_len() < 2 => {
                        return Err(invalid(format!(
                            "binding for event '{}' field '{out_field}' capture regex needs a group, e.g. ^spec/(.+)$",
                            binding.event
                        )));
                    }
                    Ok(_) => {}
                }
            }
        }
        let siblings = self.bindings.entry(binding.event.clone()).or_default();
        // One (event, kind) pair may be bound only once — a second binding for the same
        // pair would write two records per hook fire. Distinct Kinds for one event are
        // fine (e.g. a session-end binding plus a domain binding).
        if siblings.iter().any(|b| b.kind == binding.kind) {
            return Err(invalid(format!(
                "event '{}' already has a binding for kind '{}'",
                binding.event, binding.kind
            )));
        }
        siblings.push(binding);
        Ok(())
    }

    pub fn kind(&self, name: &str) -> Option<&KindSpec> {
        self.kinds.get(name)
    }

    pub fn kinds(&self) -> impl Iterator<Item = &KindSpec> {
        self.kinds.values()
    }

    pub fn bindings_for(&self, event: &str) -> &[HookBinding] {
        self.bindings.get(event).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Every distinct event some binding targets. The CLI compares these against the events it can
    /// actually wire, so a binding to an event outside that vocabulary is flagged loudly rather than
    /// silently never firing. (Core stays free of the wiring vocabulary itself.)
    pub fn bound_events(&self) -> impl Iterator<Item = &str> {
        self.bindings.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fieldmap_rejects_unknown_key() {
        // A misspelled transform key must fail loudly: silently dropping it would leave the map
        // with no transform and surface only as a confusing "needs a transform" error later.
        let r: std::result::Result<FieldMap, _> =
            toml::from_str("from = \"x\"\ncapturee = \"^(.+)$\"");
        assert!(r.is_err(), "unknown FieldMap key must be rejected");
    }

    #[test]
    fn hookbinding_rejects_unknown_key() {
        // A typo'd binding key (e.g. `kindd`) must fail rather than silently dropping, so a
        // binding is never half-specified.
        let r: std::result::Result<HookBinding, _> =
            toml::from_str("event = \"E\"\nkind = \"k\"\nkindd = \"typo\"");
        assert!(r.is_err(), "unknown HookBinding key must be rejected");
    }

    #[test]
    fn a_definition_reads_another_only_when_stored_meaning_is_unchanged() {
        let spec = |extra: &str, duration: &str| {
            KindSpec::from_raw(
                toml::from_str(&format!(
                    "name = \"k\"\ngroup_key = \"service\"\n{extra}\n[fields]\nservice = {{ type = \"string\", required = true }}\nduration = {duration}\n"
                ))
                .unwrap(),
            )
            .unwrap()
        };
        let current = spec("", "{ type = \"number\", unit = \"s\" }");
        for (writer, reads) in [
            (
                spec(
                    "measures = [\"duration\"]",
                    "{ type = \"number\", unit = \"s\" }",
                ),
                true,
            ),
            (
                spec(
                    "identity = \"service\"",
                    "{ type = \"number\", unit = \"s\" }",
                ),
                true,
            ),
            (
                spec("", "{ type = \"number\", unit = \"s\", required = true }"),
                true,
            ),
            (spec("", "{ type = \"number\", unit = \"ms\" }"), false),
            (spec("", "{ type = \"integer\", unit = \"s\" }"), false),
            (
                spec(
                    "redact = [\"service\"]",
                    "{ type = \"number\", unit = \"s\" }",
                ),
                false,
            ),
            (
                spec("version = 2", "{ type = \"number\", unit = \"s\" }"),
                false,
            ),
        ] {
            assert_eq!(current.reads(&writer), reads, "{:?}", writer.definition());
        }
        let required = spec("", "{ type = \"number\", unit = \"s\", required = true }");
        assert!(
            !required.reads(&current),
            "a newly required field was optional"
        );
        let added = spec(
            "",
            "{ type = \"number\", unit = \"s\" }\noutcome = { type = \"string\" }",
        );
        assert!(added.reads(&current) && current.reads(&added));
    }

    /// A ledger stores each contract beside its identifier and refuses one whose definition no
    /// longer hashes to it, so a build that serializes the same definition differently reads
    /// nothing an earlier build stored. When this fails, leave a new attribute out of the
    /// serialized form while it is absent (`skip_serializing_if`), which keeps every identifier;
    /// any other change needs a new format prefix and a reader for the identifiers already stored.
    /// Replacing the pinned identifiers would hide that break, not fix it.
    #[test]
    fn a_stored_contract_keeps_its_identifier() {
        for (definition, schema_id) in [
            (
                "name = \"k\"\nfields = { thing = { type = \"any\" } }\ngroup_key = \"thing\"",
                "v2:0020a794f522326cb481f183b94d24561a322282638fad84c4764342002d8924",
            ),
            (
                "name = \"team.state\"\nmode = \"snapshot\"\nversion = 2\nidentity = \"id\"\n\
                 group_key = \"id\"\nmeasures = [\"took\"]\nredact = [\"who\"]\n\
                 [fields]\nid = { type = \"string\", required = true }\n\
                 who = { type = \"string\" }\ntook = { type = \"number\", unit = \"s\" }\n\
                 count = { type = \"integer\" }\nok = { type = \"boolean\" }\n\
                 items = { type = \"array\" }\nextra = { type = \"object\" }",
                "v2:5108153a49c993fc09a8a56b7897f6a469ed77811ceb7bb06c704d4c03b64ac7",
            ),
        ] {
            let spec = KindSpec::from_raw(toml::from_str(definition).unwrap()).unwrap();
            assert_eq!(spec.schema_id, schema_id, "{definition}");
        }
    }

    fn reg_with_kind() -> Registry {
        let mut reg = Registry::new();
        reg.add_kind(
            KindSpec::from_raw(
                toml::from_str(
                    "name = \"k\"\nfields = { thing = { type = \"any\" } }\ngroup_key = \"thing\"",
                )
                .unwrap(),
            )
            .unwrap(),
        )
        .unwrap();
        reg
    }

    #[test]
    fn a_pointer_reads_a_nested_value_and_when_keeps_it_to_matching_events() {
        let fm: FieldMap =
            toml::from_str("from = \"/tool_input/skill\"\nwhen = { tool_name = \"Skill\" }")
                .unwrap();
        let event =
            |tool: &str| serde_json::json!({"tool_name": tool, "tool_input": {"skill": "greet"}});
        assert_eq!(fm.apply(&event("Skill")), Some("greet".into()));
        assert_eq!(fm.apply(&event("Bash")), None);
        assert_eq!(fm.apply(&serde_json::json!({"tool_name": "Skill"})), None);
    }

    #[test]
    fn a_source_carrying_null_is_a_source_that_answers_nothing() {
        // A key an event carries as null holds no value, and storing one would put a field in the
        // ledger that the event never named.
        let fm: FieldMap = toml::from_str("from = [\"a\", \"b\"]").unwrap();
        assert_eq!(fm.apply(&serde_json::json!({"a": null})), None);
        assert_eq!(
            fm.apply(&serde_json::json!({"a": null, "b": "x"})),
            Some("x".into()),
            "a null source falls through to the next"
        );
        let present: FieldMap = toml::from_str("from = \"a\"\npresent = true").unwrap();
        assert_eq!(
            present.apply(&serde_json::json!({"a": null})),
            Some(false.into())
        );
    }

    #[test]
    fn a_pointer_whose_escapes_read_nothing_is_rejected() {
        // `~` outside `~0`/`~1` names no key, so such a pointer always omits — the dead mapping the
        // empty-source guard rejects, in the one spelling that looks like a working path.
        for from in [
            "from = \"/tool_input/sk~2ill\"",
            "from = \"/tool_input/skill~\"",
        ] {
            let binding: HookBinding = toml::from_str(&format!(
                "event = \"PostToolUse\"\nkind = \"k\"\nmap.thing = {{ {from} }}"
            ))
            .unwrap();
            let err = reg_with_kind().bind(binding);
            assert!(
                matches!(&err, Err(Error::InvalidSpec { reason, .. }) if reason.contains("pointer source")),
                "`{from}` reads nothing, got {err:?}"
            );
        }
        let ok: HookBinding = toml::from_str(
            "event = \"PostToolUse\"\nkind = \"k\"\nmap.thing = { from = \"/a~1b/c~0d\" }",
        )
        .unwrap();
        assert!(reg_with_kind().bind(ok).is_ok(), "valid escapes still load");
    }

    #[test]
    fn a_source_is_referenced_through_a_pointer_or_a_condition() {
        let pointer: FieldMap = toml::from_str("from = \"/git_branch\"").unwrap();
        let condition: FieldMap =
            toml::from_str("from = \"x\"\nwhen = { git_branch = \"main\" }").unwrap();
        let escaped: FieldMap = toml::from_str("from = \"/a~1b/c\"").unwrap();
        assert!(pointer.references("git_branch"));
        assert!(condition.references("git_branch"));
        assert!(escaped.references("a/b"));
        assert!(!escaped.references("a"));
    }

    #[test]
    fn a_condition_without_a_source_is_rejected() {
        let binding: HookBinding = toml::from_str(
            "event = \"SessionStart\"\nkind = \"k\"\nmap.thing = { from = \"x\", when = { \"\" = 1 } }",
        )
        .unwrap();
        assert!(reg_with_kind().bind(binding).is_err());
    }

    #[test]
    fn binding_rejects_empty_from_source() {
        // `from = []`, `from = ""`, and `from = ["", ""]` are all dead mappings — a non-const map
        // with no usable source key always omits — so they must fail at load, not silently emit
        // nothing. (`from` absent is already rejected; this covers the present-but-empty forms.)
        for from in [
            "from = []",
            "from = \"\"",
            "from = [\"\", \"\"]",
            "from = \"/\"",
        ] {
            let binding: HookBinding = toml::from_str(&format!(
                "event = \"SessionStart\"\nkind = \"k\"\nmap.thing = {{ {from} }}"
            ))
            .unwrap();
            let err = reg_with_kind().bind(binding);
            assert!(
                matches!(&err, Err(Error::InvalidSpec { reason, .. }) if reason.contains("non-empty `from`")),
                "`{from}` must be rejected as a dead mapping, got {err:?}"
            );
        }
    }

    #[test]
    fn binding_accepts_a_real_from_source() {
        // Guard against over-rejection: a normal source key, and a list with at least one non-empty
        // key, must still load.
        for from in ["from = \"thing\"", "from = [\"\", \"thing\"]"] {
            let binding: HookBinding = toml::from_str(&format!(
                "event = \"SessionStart\"\nkind = \"k\"\nmap.thing = {{ {from} }}"
            ))
            .unwrap();
            assert!(
                reg_with_kind().bind(binding).is_ok(),
                "`{from}` has a usable source and must load"
            );
        }
    }
}
