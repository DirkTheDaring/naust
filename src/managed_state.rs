//! Shared atomic TOML persistence (`0600`, temp-file → `fsync` → `rename` + `.prev` backup)
//! and optimistic concurrency (`If-Match` / `ETag`) helpers for managed server state
//! (`auth.managed.toml`, `proxy.managed.toml`, `projects.managed.toml`).

use serde::Serialize;
use std::path::{Path, PathBuf};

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
pub fn write_atomic_toml<T: Serialize>(
    path: &Path,
    doc: &T,
    label: &str,
) -> Result<(), String> {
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
    std::fs::rename(&tmp_path, path)
        .map_err(|e| format!("failed to atomically rename {label} to {}: {e}", path.display()))?;
    if let Ok(dir) = std::fs::File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}
