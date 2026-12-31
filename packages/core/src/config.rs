//! TalaDB config loader.
//!
//! Parses and validates `taladb.config.yml` / `taladb.config.json`.
//!
//! Engine-level settings only. The change-webhook configuration lives in the
//! `taladb` TypeScript client, which owns webhook delivery on every runtime —
//! see `packages/clients/taladb/src/config.ts`. Unknown top-level keys are
//! ignored, so one config file can carry both and be read by either.
//!
//! # File format
//!
//! ```yaml
//! durability:
//!   flush_every_write: false
//!   flush_ms: 250
//! ```
//!
//! or equivalently in JSON:
//!
//! ```json
//! { "durability": { "flush_every_write": false, "flush_ms": 250 } }
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::TalaDbError;

// ---------------------------------------------------------------------------
// Config structs
// ---------------------------------------------------------------------------

/// Top-level TalaDB configuration (from `taladb.config.yml` / `taladb.config.json`).
///
/// Unknown top-level keys are silently ignored so future config additions are
/// backwards-compatible with older library versions.
/// Storage durability configuration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DurabilityConfig {
    /// When `true` (default), every write commit is fsync'd immediately (redb
    /// `Immediate` durability) — a crash never loses an acknowledged write. When
    /// `false`, commits are not synced (redb `Durability::None`) for higher
    /// write throughput: they become durable only on `db.flush()` or `close()`,
    /// a crash loses writes since the last flush, and freed space is not reused
    /// until a flush, so the file grows during long unflushed bursts. Applies
    /// to file-backed (Node) and OPFS (browser) storage; in-memory ignores it.
    #[serde(default = "default_true")]
    pub flush_every_write: bool,
    /// Browser IndexedDB-fallback snapshot debounce, in milliseconds. `None`
    /// uses the engine default (500 ms). Only affects the non-OPFS browser
    /// fallback path — the OPFS and Node paths use `flush_every_write` instead.
    #[serde(default)]
    pub flush_ms: Option<u32>,
}

fn default_true() -> bool {
    true
}

impl Default for DurabilityConfig {
    fn default() -> Self {
        Self {
            flush_every_write: true,
            flush_ms: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct TalaDbConfig {
    /// Storage durability configuration.
    #[serde(default)]
    pub durability: DurabilityConfig,
    /// Shared decoded search-memory allowance, including active ANN scratch.
    /// Zero disables retention; short ANN walks share a 64 KiB workspace.
    #[serde(default)]
    pub vector_cache_bytes: Option<usize>,
    /// Host/device memory hint for adaptive sizing. A fixed vector_cache_bytes
    /// setting takes precedence. Large hints are valid on 32-bit WASM hosts.
    #[serde(default, deserialize_with = "positive_memory_hint")]
    pub vector_cache_memory_bytes: Option<u64>,
    /// redb page cache for this database, in bytes. `None` (the default)
    /// keeps redb's own default of 1 GiB, a ceiling that fills only as pages
    /// are read. (The browser worker, not the engine, supplies 128 MiB when
    /// its caller sets nothing.) Applies to every redb-backed storage TalaDB opens: a native
    /// file, OPFS in the browser, and the in-memory database behind the
    /// browser's IndexedDB fallback. Fixed when the database opens; it is not
    /// resized while open. Between [`MIN_STORAGE_CACHE_BYTES`] and
    /// [`MAX_STORAGE_CACHE_BYTES`].
    ///
    /// Adding this field (v0.14.0) breaks Rust code that builds a
    /// `TalaDbConfig` with a struct literal naming every field; build it with
    /// `..Default::default()` instead.
    #[serde(default, deserialize_with = "storage_cache_size")]
    pub storage_cache_bytes: Option<usize>,
}

/// Smallest accepted [`TalaDbConfig::storage_cache_bytes`]: 1 MiB. redb
/// works with less, but every B-tree read then misses the cache.
pub const MIN_STORAGE_CACHE_BYTES: usize = 1024 * 1024;

/// Largest accepted [`TalaDbConfig::storage_cache_bytes`]. On wasm32 it is
/// redb's own default (1 GiB): more cannot help inside a 4 GiB address space
/// that also holds the engine. Elsewhere, 64 GiB.
#[cfg(target_pointer_width = "32")]
pub const MAX_STORAGE_CACHE_BYTES: usize = 1024 * 1024 * 1024;
/// Largest accepted [`TalaDbConfig::storage_cache_bytes`]. On wasm32 it is
/// redb's own default (1 GiB): more cannot help inside a 4 GiB address space
/// that also holds the engine. Elsewhere, 64 GiB.
#[cfg(not(target_pointer_width = "32"))]
pub const MAX_STORAGE_CACHE_BYTES: usize = 64 * 1024 * 1024 * 1024;

/// Check a storage cache size against the supported range.
pub fn validate_storage_cache_bytes(bytes: usize) -> Result<usize, TalaDbError> {
    if (MIN_STORAGE_CACHE_BYTES..=MAX_STORAGE_CACHE_BYTES).contains(&bytes) {
        Ok(bytes)
    } else {
        Err(TalaDbError::Config(format!(
            "storage_cache_bytes must be between {MIN_STORAGE_CACHE_BYTES} and \
             {MAX_STORAGE_CACHE_BYTES} bytes, got {bytes}"
        )))
    }
}

/// Deserialize `storage_cache_bytes` from any JSON or YAML integer: a value
/// beyond `usize` (wasm32) or outside the range is an error, not truncated.
fn storage_cache_size<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<usize>, D::Error> {
    let Some(value) = Option::<u64>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let bytes = usize::try_from(value).map_err(|_| {
        serde::de::Error::custom(format!(
            "storage_cache_bytes must be between {MIN_STORAGE_CACHE_BYTES} and \
             {MAX_STORAGE_CACHE_BYTES} bytes, got {value}"
        ))
    })?;
    validate_storage_cache_bytes(bytes)
        .map(Some)
        .map_err(|e| serde::de::Error::custom(e.to_string()))
}

fn positive_memory_hint<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u64>, D::Error> {
    let value = Option::<u64>::deserialize(deserializer)?;
    if value == Some(0) {
        return Err(serde::de::Error::custom(
            "vector_cache_memory_bytes must be positive",
        ));
    }
    Ok(value)
}

impl TalaDbConfig {
    pub fn apply_vector_cache(&self, db: &crate::Database) -> Result<(), TalaDbError> {
        if let Some(bytes) = self.vector_cache_bytes {
            db.set_vector_cache_budget(bytes);
        } else if let Some(bytes) = self.vector_cache_memory_bytes {
            db.set_vector_cache_adaptive(Some(bytes))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Loaders
// ---------------------------------------------------------------------------

/// Load and validate a config from an explicit file path.
///
/// Supported extensions: `.yml`, `.yaml`, `.json`.
///
/// Returns `Err(TalaDbError::Config(...))` if the file cannot be read,
/// cannot be parsed, or fails validation.
pub fn load_from_path(path: &Path) -> Result<TalaDbConfig, TalaDbError> {
    let content = std::fs::read_to_string(path).map_err(|e| {
        TalaDbError::Config(format!("failed to read config at {}: {e}", path.display()))
    })?;

    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let config: TalaDbConfig = match ext {
        #[cfg(feature = "config-yaml")]
        "yml" | "yaml" => serde_norway::from_str(&content)
            .map_err(|e| TalaDbError::Config(format!("invalid YAML config: {e}")))?,
        #[cfg(not(feature = "config-yaml"))]
        "yml" | "yaml" => {
            return Err(TalaDbError::Config(
                "YAML config support is not compiled into this build \
                 (enable the `config-yaml` feature) — use .json instead"
                    .into(),
            ));
        }
        "json" => serde_json::from_str(&content)
            .map_err(|e| TalaDbError::Config(format!("invalid JSON config: {e}")))?,
        other => {
            return Err(TalaDbError::Config(format!(
                "unsupported config extension \".{other}\" — use .yml, .yaml, or .json"
            )));
        }
    };

    Ok(config)
}

/// Auto-discover a config from `cwd`.
///
/// Searches for `taladb.config.yml`, `taladb.config.yaml`, then
/// `taladb.config.json` (in that order) inside the given directory.
///
/// If no config file is found, returns the default config —
/// **not an error**. The database works normally without a config file.
pub fn load_auto(cwd: &Path) -> Result<TalaDbConfig, TalaDbError> {
    for name in [
        "taladb.config.yml",
        "taladb.config.yaml",
        "taladb.config.json",
    ] {
        let path = cwd.join(name);
        if path.exists() {
            return load_from_path(&path);
        }
    }
    Ok(TalaDbConfig::default())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use tempfile::NamedTempFile;

    #[test]
    fn adaptive_memory_hints_support_large_hosts_and_fixed_budgets_win() {
        let db = crate::Database::open_in_memory().unwrap();
        let config: TalaDbConfig =
            serde_json::from_str(r#"{"vector_cache_memory_bytes":8589934592}"#).unwrap();
        config.apply_vector_cache(&db).unwrap();
        assert_eq!(db.vector_cache_stats().budget_bytes, 16 * 1024 * 1024);
        let config: TalaDbConfig = serde_json::from_str(
            r#"{"vector_cache_memory_bytes":8589934592,"vector_cache_bytes":0}"#,
        )
        .unwrap();
        config.apply_vector_cache(&db).unwrap();
        assert_eq!(db.vector_cache_stats().budget_bytes, 0);
        assert_eq!(
            db.vector_cache_stats().policy,
            crate::VectorCachePolicy::Fixed
        );
        for value in ["0", "-1", "1.5", "true"] {
            assert!(
                serde_json::from_str::<TalaDbConfig>(&format!(
                    "{{\"vector_cache_memory_bytes\":{value}}}"
                ))
                .is_err()
            );
        }
    }

    // ── parse helpers ────────────────────────────────────────────────────────

    fn write_tmp(content: &str, ext: &str) -> NamedTempFile {
        let mut f = tempfile::Builder::new()
            .suffix(&format!(".{ext}"))
            .tempfile()
            .unwrap();
        f.write_all(content.as_bytes()).unwrap();
        f
    }

    // ── YAML ─────────────────────────────────────────────────────────────────

    #[test]
    fn parses_valid_yaml() {
        let f = write_tmp(
            r#"
durability:
  flush_every_write: false
  flush_ms: 250
"#,
            "yml",
        );
        let cfg = load_from_path(f.path()).unwrap();
        assert!(!cfg.durability.flush_every_write);
        assert_eq!(cfg.durability.flush_ms, Some(250));
    }

    #[test]
    fn parses_yaml_with_yaml_extension() {
        let f = write_tmp("durability:\n  flush_every_write: false\n", "yaml");
        let cfg = load_from_path(f.path()).unwrap();
        assert!(!cfg.durability.flush_every_write);
    }

    #[test]
    fn parses_valid_json() {
        let f = write_tmp(
            r#"{ "durability": { "flush_every_write": false, "flush_ms": 100 } }"#,
            "json",
        );
        let cfg = load_from_path(f.path()).unwrap();
        assert!(!cfg.durability.flush_every_write);
        assert_eq!(cfg.durability.flush_ms, Some(100));
    }

    #[test]
    fn flush_every_write_defaults_to_true() {
        // Durability must default to the safe setting: a config that omits the
        // key entirely, and one that omits only `flush_every_write`, both fsync.
        let f = write_tmp("durability:\n  flush_ms: 50\n", "yml");
        let cfg = load_from_path(f.path()).unwrap();
        assert!(cfg.durability.flush_every_write);
        assert_eq!(cfg.durability.flush_ms, Some(50));

        let empty = write_tmp("{}", "json");
        assert!(
            load_from_path(empty.path())
                .unwrap()
                .durability
                .flush_every_write
        );
    }

    #[test]
    fn defaults_when_no_config_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = load_auto(dir.path()).unwrap();
        assert_eq!(cfg, TalaDbConfig::default());
        assert!(cfg.durability.flush_every_write);
    }

    #[test]
    fn load_auto_finds_yml_before_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("taladb.config.yml"),
            "durability:\n  flush_ms: 111\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("taladb.config.json"),
            r#"{"durability":{"flush_ms":222}}"#,
        )
        .unwrap();
        let cfg = load_auto(dir.path()).unwrap();
        assert_eq!(cfg.durability.flush_ms, Some(111));
    }

    #[test]
    fn storage_cache_bytes_is_optional_and_range_checked() {
        let cfg: TalaDbConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.storage_cache_bytes, None);
        let cfg: TalaDbConfig =
            serde_json::from_str(r#"{"storage_cache_bytes": 33554432}"#).unwrap();
        assert_eq!(cfg.storage_cache_bytes, Some(32 * 1024 * 1024));
        let cfg: TalaDbConfig = serde_json::from_str(r#"{"storage_cache_bytes": null}"#).unwrap();
        assert_eq!(cfg.storage_cache_bytes, None);
        for bad in [
            "0",
            "1048575",
            "-1",
            "1.5",
            "\"64MiB\"",
            "18446744073709551615",
            "68719476737",
        ] {
            let json = format!(r#"{{"storage_cache_bytes": {bad}}}"#);
            assert!(
                serde_json::from_str::<TalaDbConfig>(&json).is_err(),
                "{bad} must be refused"
            );
        }
        assert!(validate_storage_cache_bytes(MIN_STORAGE_CACHE_BYTES).is_ok());
        assert!(validate_storage_cache_bytes(MAX_STORAGE_CACHE_BYTES).is_ok());
        assert!(validate_storage_cache_bytes(MIN_STORAGE_CACHE_BYTES - 1).is_err());
        #[cfg(feature = "config-yaml")]
        {
            let yaml: TalaDbConfig =
                serde_norway::from_str("storage_cache_bytes: 16777216\n").unwrap();
            assert_eq!(yaml.storage_cache_bytes, Some(16 * 1024 * 1024));
        }
    }

    #[test]
    fn ignores_unknown_keys() {
        // The `webhook` block belongs to the TypeScript client, which reads the
        // same file. The engine reader must skip it rather than reject the file.
        let f = write_tmp(
            r#"
durability:
  flush_every_write: true
webhook:
  enabled: true
  endpoint: "https://api.example.com/hook"
unknown_top_level: "ignored"
"#,
            "yml",
        );
        let cfg = load_from_path(f.path()).unwrap();
        assert!(cfg.durability.flush_every_write);
    }

    // ── errors ───────────────────────────────────────────────────────────────

    #[test]
    fn returns_error_on_unreadable_file() {
        let err = load_from_path(Path::new("/nonexistent/taladb.config.yml")).unwrap_err();
        assert!(matches!(err, TalaDbError::Config(_)));
    }

    #[test]
    fn returns_error_on_unsupported_extension() {
        let f = write_tmp("durability:\n  flush_ms: 1\n", "toml");
        let err = load_from_path(f.path()).unwrap_err().to_string();
        assert!(err.contains("unsupported config extension"), "{err}");
    }
}
