//! Replacing a file whole, so a crash or a reader never sees half of it.

use std::io::Write as _;
use std::path::Path;

/// Replaces the file at `path` with `bytes`, through a synced temporary
/// file in its directory renamed over it, on Unix and Windows alike: a
/// crash or a full disk leaves the old file whole, and a watcher never
/// reads it half-written. The file keeps its permissions, and a symlink
/// stays a symlink. A temporary file left by a failure is removed.
///
/// # Errors
///
/// Fails, writing nothing, when the file can't be opened for writing, as
/// `fs::write` would; else when the file can't be resolved, or the
/// temporary file can't be written or renamed over it.
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // The rename replaces the link's target, not the link.
    let path = std::fs::canonicalize(path)?;
    // The rename only needs a writable directory, so it would replace a file
    // that writing it never could; opening without truncating checks first.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| {
            std::io::Error::new(e.kind(), format!("{} is not writable: {e}", path.display()))
        })?;
    let perms = std::fs::metadata(&path)?.permissions();
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().set_permissions(perms)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path).map_err(|e| e.error)?;
    // Makes the rename itself durable; a platform that refuses to sync a
    // directory still has the file replaced whole, so its error is ignored.
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}
