//! The collector's own configuration file — `$HATEL_CONFIG`, else `<config-dir>/hatel/config.toml`.
//! Distinct from the *state* dir (the ledger database lives there) and from Claude Code's
//! `settings.json` (which carries only the native `OTEL_*` block the agent reads at startup).
//!
//! Every section the file may hold is declared on one type. That is what lets
//! `deny_unknown_fields` reject a misspelled key — two parsers over the same file would each
//! see the other's sections as unknown — and what lets a command that manages a single section
//! (`init --insert`, which owns `export`) rewrite the file without dropping the sections it
//! does not manage.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::config::MAX_RETENTION_DAYS;
use crate::{Error, Result};

/// The parsed configuration file. Running without one is the normal case, so none at the default
/// location is `default()`; one missing where `HATEL_CONFIG` names it is an error.
///
/// Fields hold the file's own spelling, never a derived form: writing the file back is how one
/// section is edited, so a value that arrived relative must leave relative, or each rewrite would
/// re-anchor it against the config directory again. [`Settings::plugin_paths`] does the anchoring
/// at the point of use instead.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Plugin schema files merged onto the core registry, in listed order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PathBuf>,
    /// Where and how records are stored.
    #[serde(default, skip_serializing_if = "Storage::is_default")]
    pub storage: Storage,
    /// The Codex installation whose sessions the receiver records. Absent, it records none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<Codex>,
    /// Downstream OTLP destinations the receiver tees to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub export: Vec<ExportTargetRaw>,
    /// Where this was read from, so relative paths inside it can be anchored. Not part of the
    /// file.
    #[serde(skip)]
    source: PathBuf,
}

/// The `[storage]` section; a key left out takes its default. Every process reads this file — the
/// hook Claude Code spawns, the receiver a service manager starts, a report run from a shell — so
/// the store they write and read is one, however each was started; an environment variable, which
/// reaches only the processes started with it, cannot promise that.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// As the file spells it; [`Settings::state_dir`] anchors it.
    #[serde(
        default,
        deserialize_with = "state_dir",
        skip_serializing_if = "Option::is_none"
    )]
    pub state_dir: Option<PathBuf>,
    #[serde(
        default,
        deserialize_with = "retention_days",
        skip_serializing_if = "Option::is_none"
    )]
    pub retention_days: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotate_bytes: Option<NonZeroU64>,
    /// Per-Kind storage, keyed by Kind name. A Kind left out keeps the section's `retention_days`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kinds: BTreeMap<String, KindStorage>,
}

/// One `[storage.kinds."<name>"]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KindStorage {
    #[serde(deserialize_with = "days")]
    pub retention_days: i64,
}

/// The `[codex]` section. The home is named rather than looked up, so that recording another
/// agent's sessions is the operator's choice, and so that a receiver a service manager starts,
/// which sees no `CODEX_HOME`, reads the one they use.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Codex {
    /// As the file spells it; [`Settings::codex_home`] anchors it.
    #[serde(deserialize_with = "literal_path")]
    pub home: PathBuf,
}

impl Storage {
    fn is_default(&self) -> bool {
        *self == Storage::default()
    }
}

/// A path the file spells literally. A leading `~` is refused rather than taken as a relative
/// name: nothing here expands it the way a shell would, so `~/data` would silently become a
/// directory called `~` under the configuration directory.
fn literal_path<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<PathBuf, D::Error> {
    let path = PathBuf::deserialize(d)?;
    if path.as_os_str().is_empty() {
        return Err(serde::de::Error::custom(
            "an empty path names no directory; leave the key out instead",
        ));
    }
    refuse_tilde(&path).map_err(serde::de::Error::custom)?;
    Ok(path)
}

fn state_dir<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<PathBuf>, D::Error> {
    literal_path(d).map(Some)
}

pub(crate) fn refuse_tilde(path: &Path) -> std::result::Result<(), String> {
    if path
        .components()
        .next()
        .is_some_and(|first| first.as_os_str().to_string_lossy().starts_with('~'))
    {
        return Err("`~` is not expanded here; write the absolute path".to_string());
    }
    Ok(())
}

fn retention_days<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Option<i64>, D::Error> {
    days(d).map(Some)
}

fn days<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<i64, D::Error> {
    let days = i64::deserialize(d)?;
    if !(1..=MAX_RETENTION_DAYS).contains(&days) {
        return Err(serde::de::Error::custom(format!(
            "retention_days must be from 1 to {MAX_RETENTION_DAYS}, not {days}"
        )));
    }
    Ok(days)
}

/// One `[[export]]` entry exactly as the file spells it, before validation. `signals` has no
/// default: native bodies leave unredacted, so the file names each signal a destination takes, and
/// `[]` for none. `Option` on the filter lists distinguishes absent (no filter) from an explicit
/// empty list, which [`crate::ExportConfig`] rejects. `headers` is a sub-table, so it is declared
/// last — TOML requires a table's keys to follow every scalar of its parent.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExportTargetRaw {
    pub endpoint: String,
    pub mode: String,
    pub signals: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub kinds: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_projects: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounts: Option<BTreeSet<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl Settings {
    /// The configuration file's path: `$HATEL_CONFIG` (an empty value is treated as unset), else
    /// the XDG config dir. `None` when the platform exposes no config directory.
    pub fn path() -> Option<PathBuf> {
        Self::path_given(std::env::var_os("HATEL_CONFIG"))
    }

    fn path_given(hatel_config: Option<std::ffi::OsString>) -> Option<PathBuf> {
        match hatel_config.filter(|s| !s.is_empty()) {
            Some(p) => Some(absolute(PathBuf::from(p))),
            None => Self::default_path(),
        }
    }

    fn default_path() -> Option<PathBuf> {
        use etcetera::BaseStrategy as _;
        etcetera::choose_base_strategy()
            .ok()
            .map(|s| s.config_dir().join("hatel").join("config.toml"))
    }

    /// Read and parse the file at [`Settings::path`]. A broken file is a hard error, so a
    /// misconfiguration fails fast rather than silently dropping a section the operator wrote, and
    /// so is a missing one that was named: its defaults include the default store, where records
    /// meant for another would stay, since no command deletes one.
    pub fn load() -> Result<Settings> {
        Self::path().map_or_else(|| Ok(Settings::default()), |path| Self::read(&path))
    }

    /// Read and parse the file at `path`, as [`Settings::load`] does.
    pub fn read(path: &Path) -> Result<Settings> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return if Self::default_path().as_deref() == Some(path) {
                    Ok(Settings::default())
                } else {
                    Err(Error::Io(format!(
                        "no configuration file at {}; create it (an empty one takes every \
                         default) or unset HATEL_CONFIG",
                        path.display()
                    )))
                };
            }
            Err(e) => return Err(Error::Io(format!("read config {}: {e}", path.display()))),
        };
        Self::parse(&text, path)
    }

    /// Parse configuration text as if it were read from `path`, which anchors any relative path
    /// in it.
    pub(crate) fn parse(text: &str, path: &Path) -> Result<Settings> {
        let mut settings: Settings = toml::from_str(text).map_err(|e| Error::ConfigParse {
            path: path.display().to_string(),
            source: e,
        })?;
        settings.source = path.to_path_buf();
        Ok(settings)
    }

    /// The plugin schema files to load, each anchored by [`Settings::anchor`].
    pub fn plugin_paths(&self) -> Vec<PathBuf> {
        self.plugins.iter().map(|p| self.anchor(p)).collect()
    }

    /// The configured state directory, anchored by [`Settings::anchor`].
    pub fn state_dir(&self) -> Option<PathBuf> {
        self.storage.state_dir.as_deref().map(|d| self.anchor(d))
    }

    /// The configured Codex home, anchored by [`Settings::anchor`].
    pub fn codex_home(&self) -> Option<PathBuf> {
        self.codex.as_ref().map(|codex| self.anchor(&codex.home))
    }

    /// A path from the file, anchored to the file's own directory when it is spelled relatively.
    /// The file is read by the hook, which is spawned in whatever project directory Claude Code is
    /// working in, so resolving against the working directory would make one file mean different
    /// things per invocation.
    fn anchor(&self, path: &Path) -> PathBuf {
        match self.source.parent() {
            Some(dir) if path.is_relative() => dir.join(path),
            _ => path.to_path_buf(),
        }
    }

    /// Write the file, owner-only (`0o600`) via a temp file and an atomic rename — it may hold a
    /// downstream's auth headers, so it is never left partial or world-readable. Returns the path.
    pub fn save(&self) -> Result<PathBuf> {
        let path = Self::path().ok_or_else(|| Error::Io("no config directory".to_string()))?;
        let body = toml::to_string_pretty(self)
            .map_err(|e| Error::Io(format!("serialize config: {e}")))?;
        write_private_atomic(&path, &body)
            .map_err(|e| Error::Io(format!("write {}: {e}", path.display())))?;
        Ok(path)
    }
}

/// `path` resolved against the working directory, once, so every use of it — the file read, the
/// anchor for paths inside it, what the receiver reports — names one file whatever directory later
/// work runs in. Kept as given only when the working directory cannot be read, where the file
/// system resolves it the same way.
pub(crate) fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

fn write_private_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp)?;
        // Re-assert 0o600 after open: the `mode` above only applies when the file is freshly
        // created, so reusing a leftover temp (same-pid crash) would keep its old mode otherwise.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_misspelled_key_in_any_section_is_rejected() {
        // One shape for the whole file is what makes this possible: a second parser that knew
        // only `export` would have to tolerate `plugins`, and so could not reject `pluginz`.
        for text in [
            "pluginz = []",
            "[[exports]]\nendpoint = \"x\"\nmode = \"raw\"",
            "[storage]\nretention = 30",
            "[storage.kinds.tool]\nretention = 7",
        ] {
            assert!(
                Settings::parse(text, Path::new("/c/config.toml")).is_err(),
                "{text:?} must be rejected"
            );
        }
    }

    #[test]
    fn a_storage_value_that_names_no_usable_store_is_rejected() {
        for text in [
            "state_dir = \"\"",
            "state_dir = \"~/data\"",
            "state_dir = \"~you/data\"",
            "retention_days = 0",
            "retention_days = 100001",
            "rotate_bytes = 0",
            "kinds.tool = {}",
            "kinds.tool.retention_days = 0",
        ] {
            let text = format!("[storage]\n{text}");
            assert!(
                Settings::parse(&text, Path::new("/c/config.toml")).is_err(),
                "{text:?} must be rejected"
            );
        }
    }

    #[test]
    fn a_relative_config_path_names_one_file_whatever_directory_later_work_runs_in() {
        assert_eq!(
            Settings::path_given(Some("cfg/config.toml".into())),
            Some(std::env::current_dir().unwrap().join("cfg/config.toml"))
        );
    }

    #[test]
    fn a_configuration_file_missing_where_it_was_named_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Settings::read(&dir.path().join("config.toml")).is_err());
    }

    #[test]
    fn a_relative_plugin_path_anchors_to_the_config_directory() {
        let s = Settings::parse(
            "plugins = [\"schemas/team.toml\", \"/abs/w.toml\"]",
            Path::new("/home/u/.config/hatel/config.toml"),
        )
        .unwrap();
        assert_eq!(
            s.plugin_paths(),
            vec![
                PathBuf::from("/home/u/.config/hatel/schemas/team.toml"),
                PathBuf::from("/abs/w.toml"),
            ]
        );
    }

    #[test]
    fn rewriting_the_file_never_re_anchors_a_relative_plugin_path() {
        // A section is edited by rewriting the whole file. If the write stored the anchored form,
        // a config reached by a relative path would gain another directory level on every rewrite
        // until the plugin no longer resolves.
        let config = Path::new("cfg/config.toml");
        let mut settings = Settings::parse(
            "plugins = [\"schemas/p.toml\"]\n[storage]\nstate_dir = \"data\"",
            config,
        )
        .unwrap();
        for _ in 0..3 {
            let text = toml::to_string_pretty(&settings).unwrap();
            settings = Settings::parse(&text, config).unwrap();
            assert_eq!(settings.plugins, vec![PathBuf::from("schemas/p.toml")]);
            assert_eq!(
                settings.plugin_paths(),
                vec![PathBuf::from("cfg/schemas/p.toml")]
            );
            assert_eq!(settings.state_dir(), Some(PathBuf::from("cfg/data")));
        }
    }

    #[test]
    fn every_section_survives_a_write_read_round_trip() {
        // `init --insert` rewrites the whole file to change one section; a section it does not
        // manage must come back byte-for-byte in meaning, or the write silently drops config.
        let original = Settings::parse(
            "plugins = [\"/p/a.toml\"]\n\
             [storage]\nstate_dir = \"/s\"\nretention_days = 30\nrotate_bytes = 1024\n\
             [storage.kinds.\"claude.hook\"]\nretention_days = 7\n\
             [codex]\nhome = \"/u/.codex\"\n\
             [[export]]\nendpoint = \"http://h:4318\"\nmode = \"enriched\"\nsignals = [\"metrics\"]\ntimeout_ms = 900\n\
             [export.headers]\nauthorization = \"t\"\n",
            Path::new("/c/config.toml"),
        )
        .unwrap();
        let text = toml::to_string_pretty(&original).unwrap();
        let again = Settings::parse(&text, Path::new("/c/config.toml")).unwrap();
        assert_eq!(again.plugins, vec![PathBuf::from("/p/a.toml")]);
        assert_eq!(again.storage, original.storage);
        assert_eq!(again.storage.retention_days, Some(30));
        assert_eq!(again.codex_home(), Some(PathBuf::from("/u/.codex")));
        assert_eq!(again.export.len(), 1);
        assert_eq!(again.export[0].mode, "enriched");
        assert_eq!(again.export[0].timeout_ms, Some(900));
        assert_eq!(again.export[0].headers.get("authorization").unwrap(), "t");
    }
}
