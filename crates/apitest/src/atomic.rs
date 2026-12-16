//! Replacing a file whole, so a crash or a reader never sees half of it.
//!
//! The lockfile, the lifecycle state, the drift cache and the files the CLI
//! saves all go through [`replace`].

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// How many names [`create_tmp`] tries before it gives up. A name is taken
/// only by a file that a crashed process with the same pid left behind.
const TMP_ATTEMPTS: u64 = 16;

/// The number of temporary files this process made so far, so threads that
/// replace one file at the same time each write their own.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Writes `bytes` to the file at `path` through a synced temporary file in
/// its directory that is renamed over it, on Unix and Windows alike.
///
/// A crash or a full disk leaves the old file whole, and a reader never sees
/// it half-written. An existing file keeps its permissions, and a symlink
/// stays a symlink: its target is replaced. A missing file is created with
/// the permissions [`fs::write`] gives it. A temporary file left by a
/// failure is removed.
///
/// # Errors
///
/// Fails, writing nothing, when an existing file cannot be opened for
/// writing, as [`fs::write`] would; else when the file cannot be resolved,
/// or the temporary file cannot be written or renamed over it.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let (target, perms) = resolve(path)?;
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (tmp, mut file) = create_tmp(&target, dir)?;

    let written = fill(&mut file, bytes, perms).and_then(|()| {
        drop(file);
        fs::rename(&tmp, &target)
    });
    if let Err(e) = written {
        // The write already failed; that error is the one to report.
        fs::remove_file(&tmp).ok();
        return Err(e);
    }

    sync_dir(dir);
    Ok(())
}

/// The file the rename replaces, with its permissions: the target of a
/// symlink, or `path` itself when nothing is there yet (no permissions).
///
/// # Errors
///
/// Fails when an existing file cannot be resolved or opened for writing.
/// The rename only needs a writable directory, so it would replace a file
/// that a plain write never could; opening without truncation checks first.
fn resolve(path: &Path) -> io::Result<(PathBuf, Option<fs::Permissions>)> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((path.to_path_buf(), None)),
        Err(e) => return Err(e),
    };

    OpenOptions::new().write(true).open(&target).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("{} is not writable: {e}", target.display()),
        )
    })?;
    let perms = fs::metadata(&target)?.permissions();

    Ok((target, Some(perms)))
}

/// Creates a new, empty temporary file for `target` in `dir`, named
/// `.<file name>.<pid>-<n>.tmp`, and returns its path and handle.
///
/// # Errors
///
/// Fails when the file cannot be created, or [`TMP_ATTEMPTS`] names are
/// all taken.
fn create_tmp(target: &Path, dir: &Path) -> io::Result<(PathBuf, File)> {
    let name = target
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let mut last = None;
    for _ in 0..TMP_ATTEMPTS {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(".{name}.{}-{seq}.tmp", std::process::id()));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(file) => return Ok((tmp, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }

    Err(last.unwrap_or_else(|| io::Error::other("no free temporary file name")))
}

/// Writes `bytes` to `file`, gives it `perms` if set, and syncs it to disk.
///
/// # Errors
///
/// Fails when a write, the permission change or the sync fails.
fn fill(file: &mut File, bytes: &[u8], perms: Option<fs::Permissions>) -> io::Result<()> {
    file.write_all(bytes)?;
    if let Some(perms) = perms {
        file.set_permissions(perms)?;
    }

    file.sync_all()
}

/// Makes the rename in `dir` durable, where the platform can. The file is
/// replaced whole even when this fails, so an error is ignored.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    File::open(dir).and_then(|d| d.sync_all()).ok();
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new, empty directory for one test, removed by the test at its end.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("apitest-atomic-{name}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).expect("the temp directory is writable");
        dir
    }

    /// The names of the files in `dir`, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("the scratch directory exists")
            .map(|e| {
                e.expect("a readable entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// A missing file is created, an existing one replaced, and no temporary
    /// file stays behind.
    #[test]
    fn creates_and_replaces_without_leftovers() {
        let dir = scratch("create");
        let file = dir.join("a.txt");

        replace(&file, b"one").unwrap();
        replace(&file, b"two").unwrap();

        assert_eq!(fs::read(&file).unwrap(), b"two");
        assert_eq!(listing(&dir), ["a.txt"]);
        fs::remove_dir_all(&dir).ok();
    }

    /// A file in a missing directory is an error, and nothing is created.
    #[test]
    fn a_missing_directory_is_an_error() {
        let dir = scratch("missing");

        let err = replace(&dir.join("gone").join("a.txt"), b"x").unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
        assert_eq!(listing(&dir), [] as [String; 0]);
        fs::remove_dir_all(&dir).ok();
    }

    /// A path through a file, not a directory, is an error that is not
    /// "not found", and nothing is created.
    #[cfg(unix)]
    #[test]
    fn a_path_through_a_file_is_an_error() {
        let dir = scratch("through");
        fs::write(dir.join("f"), b"x").unwrap();

        let err = replace(&dir.join("f").join("a.txt"), b"y").unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::NotADirectory, "{err}");
        assert_eq!(listing(&dir), ["f"]);
        fs::remove_dir_all(&dir).ok();
    }

    /// Writing through a symlink replaces its target, keeps the link, and
    /// keeps the target's mode.
    #[cfg(unix)]
    #[test]
    fn replacing_through_a_symlink_keeps_the_link_and_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = scratch("symlink");
        let real = dir.join("real.txt");
        let link = dir.join("link.txt");
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        replace(&link, b"new").unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read(&real).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(listing(&dir), ["link.txt", "real.txt"]);
        fs::remove_dir_all(&dir).ok();
    }

    /// A file that cannot be written is not replaced either.
    #[cfg(unix)]
    #[test]
    fn a_read_only_file_is_not_replaced() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = scratch("readonly");
        let file = dir.join("ro.txt");
        fs::write(&file, "keep").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();

        let err = replace(&file, b"lost").unwrap_err();

        assert!(err.to_string().contains("is not writable"), "{err}");
        assert_eq!(fs::read(&file).unwrap(), b"keep");
        assert_eq!(listing(&dir), ["ro.txt"]);
        fs::remove_dir_all(&dir).ok();
    }
}
