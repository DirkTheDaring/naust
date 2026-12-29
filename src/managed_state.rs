//! Shared atomic TOML persistence (`0600`, temp-file → `fsync` → `rename` + `.prev` backup),
//! optimistic concurrency (`If-Match` / `ETag`), and generic transactional [`ManagedStore`]
//! for managed server state (`auth.managed.toml`, `proxy.managed.toml`, `projects.managed.toml`).

use naust_auth::SecretString;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// Crate-private wrapper for secret material that must be persisted to `0600`
/// TOML state files (`auth.managed.toml`, `proxy.managed.toml`).
///
/// Wraps [`SecretString`] directly so persisted secrets inherit zeroize-on-drop
/// and redacted `Debug`/`Display` (`"REDACTED"`), while permitting `Serialize`
/// exclusively at this crate-private persistence boundary.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub(crate) struct PersistedSecret(SecretString);

impl Serialize for PersistedSecret {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.expose_secret())
    }
}

impl PersistedSecret {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(SecretString::new(value))
    }

    pub(crate) fn from_secret(secret: &SecretString) -> Self {
        Self(secret.clone())
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.expose_secret()
    }

    pub(crate) fn to_secret_string(&self) -> SecretString {
        self.0.clone()
    }
}

impl std::fmt::Debug for PersistedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("REDACTED")
    }
}

impl std::fmt::Display for PersistedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("REDACTED")
    }
}

/// Contract implemented by a versioned TOML state document managed by [`ManagedStore`].
pub trait ManagedDocument: Clone + Serialize + DeserializeOwned {
    fn revision(&self) -> u64;
    fn set_revision(&mut self, rev: u64);
}

/// Generic transactional state engine for atomic TOML documents paired with a
/// hot-swappable `Arc<RwLock<Arc<Live>>>` runtime snapshot.
///
/// Enforces the exact lifecycle invariant in one place:
/// `Open/Seed (fail-closed) -> Lock -> If-Match -> Clone -> Mutate -> Validate -> BumpRev -> AtomicWrite -> SwapLive -> Commit`.
pub struct ManagedStore<Doc, Live, Err> {
    path: PathBuf,
    label: &'static str,
    live: Arc<RwLock<Arc<Live>>>,
    state: Mutex<Doc>,
    validate: fn(&Doc) -> Result<(), Err>,
    build_live: fn(&Doc) -> Live,
}

impl<Doc, Live, Err> ManagedStore<Doc, Live, Err>
where
    Doc: ManagedDocument,
{
    pub fn open_or_seed<SeedFn>(
        path: PathBuf,
        label: &'static str,
        live: Arc<RwLock<Arc<Live>>>,
        validate: fn(&Doc) -> Result<(), Err>,
        build_live: fn(&Doc) -> Live,
        seed: SeedFn,
    ) -> Result<Self, String>
    where
        Err: std::fmt::Display,
        SeedFn: FnOnce() -> Result<Doc, String>,
    {
        let doc = if path.exists() {
            let raw = std::fs::read_to_string(&path).map_err(|e| {
                format!(
                    "failed to read {label} {}: {e} (check permissions or restore .prev backup)",
                    path.display()
                )
            })?;
            let parsed: Doc = toml::from_str(&raw).map_err(|e| {
                format!(
                    "{label} {} is corrupt: {e} (restore from {}.prev or remove to re-seed)",
                    path.display(),
                    path.display()
                )
            })?;
            validate(&parsed).map_err(|e| e.to_string())?;
            parsed
        } else {
            let seeded = seed()?;
            validate(&seeded).map_err(|e| e.to_string())?;
            write_atomic_toml(&path, &seeded, label)?;
            seeded
        };

        let next_live = build_live(&doc);
        if let Ok(mut guard) = live.write() {
            *guard = Arc::new(next_live);
        }

        Ok(Self {
            path,
            label,
            live,
            state: Mutex::new(doc),
            validate,
            build_live,
        })
    }

    pub fn reload_from_disk(&self) -> Result<(), String>
    where
        Err: std::fmt::Display,
    {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| format!("{} state lock poisoned", self.label))?;
        let raw = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("failed to read {} {}: {e}", self.label, self.path.display()))?;
        let doc: Doc = toml::from_str(&raw).map_err(|e| {
            format!(
                "failed to parse {} {}: {e}",
                self.label,
                self.path.display()
            )
        })?;
        (self.validate)(&doc).map_err(|e| e.to_string())?;
        let next_live = (self.build_live)(&doc);
        if let Ok(mut live_guard) = self.live.write() {
            *live_guard = Arc::new(next_live);
        }
        *guard = doc;
        Ok(())
    }

    pub fn lock(&self) -> Result<std::sync::MutexGuard<'_, Doc>, String> {
        self.state
            .lock()
            .map_err(|_| format!("{} state lock poisoned", self.label))
    }

    /// Validates `candidate`, increments its revision, persists atomically to
    /// disk (`0600` + `.prev`), and swaps the live snapshot.
    pub fn commit_candidate(
        &self,
        candidate: &mut Doc,
        map_io_err: fn(String) -> Err,
    ) -> Result<u64, Err> {
        (self.validate)(candidate)?;
        let next_rev = candidate.revision().saturating_add(1);
        candidate.set_revision(next_rev);
        let next_live = (self.build_live)(candidate);
        write_atomic_toml(&self.path, candidate, self.label).map_err(map_io_err)?;
        if let Ok(mut guard) = self.live.write() {
            *guard = Arc::new(next_live);
        }
        Ok(next_rev)
    }
}

/// Checks an optional HTTP `If-Match` header against the current monotonic revision.
/// Returns `Err((expected, current))` on mismatch.
pub fn check_if_match(if_match: Option<&str>, current_rev: u64) -> Result<(), (String, u64)> {
    let Some(raw) = if_match else {
        return Ok(());
    };
    let trimmed = raw.trim();
    if trimmed == "*" {
        return Ok(());
    }
    let unquoted = trimmed
        .strip_prefix("W/")
        .unwrap_or(trimmed)
        .trim()
        .trim_matches('"');
    if unquoted != current_rev.to_string() {
        return Err((unquoted.to_string(), current_rev));
    }
    Ok(())
}

/// Writes `bytes` to `path` with `0600` permissions on Unix and `fsync`s the file.
pub fn write_file_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Atomically persists `doc` as pretty-printed TOML at `path` (`0600`), writing a `.prev`
/// backup of the prior version if present, `fsync`ing temp file + parent directory.
pub fn write_atomic_toml<T: Serialize>(path: &Path, doc: &T, label: &str) -> Result<(), String> {
    let serialized = toml::to_string_pretty(doc)
        .map_err(|e| format!("failed to serialize {label} TOML: {e}"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;

    if path.exists() {
        let mut prev_name = path.as_os_str().to_os_string();
        prev_name.push(".prev");
        let prev_path = PathBuf::from(prev_name);
        if let Ok(existing) = std::fs::read(path) {
            let _ = write_file_0600(&prev_path, &existing);
        }
    }

    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(format!(".tmp.{}", std::process::id()));
    let tmp_path = PathBuf::from(tmp_name);

    write_file_0600(&tmp_path, serialized.as_bytes())
        .map_err(|e| format!("failed to write temp {label} {}: {e}", tmp_path.display()))?;
    std::fs::rename(&tmp_path, path).map_err(|e| {
        format!(
            "failed to atomically rename {label} to {}: {e}",
            path.display()
        )
    })?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_secret_redacts_debug_and_display_and_roundtrips_toml() {
        #[derive(Debug, Serialize, Deserialize)]
        struct Wrapper {
            secret: PersistedSecret,
        }

        let w = Wrapper {
            secret: PersistedSecret::new("s3cr3t-persisted-value"),
        };
        let dbg = format!("{w:?}");
        assert!(dbg.contains("REDACTED"), "expected REDACTED in {dbg}");
        assert!(!dbg.contains("s3cr3t-persisted-value"));
        assert_eq!(format!("{}", w.secret), "REDACTED");

        let toml_str = toml::to_string(&w).expect("serialize");
        let parsed: Wrapper = toml::from_str(&toml_str).expect("deserialize");
        assert_eq!(parsed.secret.as_str(), "s3cr3t-persisted-value");
        assert_eq!(
            parsed.secret.to_secret_string().expose_secret(),
            "s3cr3t-persisted-value"
        );
    }
}
