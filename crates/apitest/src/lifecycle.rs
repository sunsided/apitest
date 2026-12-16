//! What a run set up, kept on disk so that a later process can clean up.
//!
//! A run with setup steps writes a [`State`] file before its first step and
//! removes it after its teardown. A run that was killed in between leaves the
//! file behind; the next start finds it and decides with [`on_start`] what to
//! do. This module owns the file, its lock and that decision. It does not run
//! steps: the CLI runs the steps of `apitest.nova`, the
//! `harness` module (feature `harness`) the closures of a `Plan`.
//!
//! ```mermaid
//! flowchart LR
//!     start[start] --> state{state file?}
//!     state -->|none| fresh[write state, run setup]
//!     state -->|kept, or this run's| reuse[skip setup, leave teardown to its owner]
//!     state -->|of a run still in use, harness only| busy[refuse to start]
//!     state -->|of an aborted run| stale{stale:}
//!     stale -->|teardown| recover[run its teardown] --> fresh
//!     stale -->|ignore| fresh
//!     stale -->|fail| refuse[refuse to start]
//! ```
//!
//! The directory is `.apitest/` next to `apitest.nova` (or the crate manifest,
//! for the harness). It ignores itself in git and holds no secrets: steps are
//! stored as written, with `${NAME}` unresolved.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

pub use crate::config::{RunStep, Stale};

/// The [`State::version`] this build writes and reads.
pub const STATE_VERSION: u32 = 1;

/// The name of the state directory, next to the project file.
pub const DIR_NAME: &str = ".apitest";

/// What a run that has set up left on disk until its teardown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Format version of the file ([`STATE_VERSION`]).
    pub version: u32,
    /// The run that set up: nextest's run id, or an id made up per process.
    pub run: String,
    /// Set up on purpose and left (`apitest setup`, `--keep`): later runs
    /// reuse it, and only an explicit teardown removes it.
    pub kept: bool,
    /// The teardown steps of that run as written in its config, in config
    /// order. Empty for a harness plan, whose teardown is code.
    pub teardown: Vec<RunStep>,
}

impl State {
    /// The state of a run `run` that has just started to set up.
    #[must_use]
    pub fn started(run: impl Into<String>, teardown: Vec<RunStep>) -> Self {
        State {
            version: STATE_VERSION,
            run: run.into(),
            kept: false,
            teardown,
        }
    }
}

/// What a starting run does about the state it found (see [`on_start`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Nothing usable is there: write the state and run setup.
    Fresh,
    /// The environment is set up and stays: skip setup and teardown.
    Reuse,
    /// An aborted run left its setup: run its teardown, then start fresh.
    Recover,
    /// An aborted run left its setup, and `stale: fail` says to stop.
    Refuse,
}

/// Decides what the run `run_id` does at its start, given the state file's
/// content and the `stale:` policy.
///
/// A kept state, or one this very run wrote (another process of the same
/// nextest run), is reused. Any other state belongs to a run that never
/// reached its teardown.
#[must_use]
pub fn on_start(state: Option<&State>, run_id: &str, policy: Stale) -> Start {
    match state {
        None => Start::Fresh,
        Some(s) if s.kept || s.run == run_id => Start::Reuse,
        Some(_) => match policy {
            Stale::Teardown => Start::Recover,
            Stale::Ignore => Start::Fresh,
            Stale::Fail => Start::Refuse,
        },
    }
}

/// An id for a run that has none from nextest: unique per process start.
#[must_use]
pub fn process_run_id() -> String {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{since_epoch}", std::process::id())
}

/// The state directory of a project.
#[derive(Debug, Clone)]
pub struct RunDir(PathBuf);

impl RunDir {
    /// The state directory `dir` (usually `<project>/`[`DIR_NAME`]). Nothing is
    /// created until [`RunDir::lock`] or [`RunDir::write`].
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        RunDir(dir.into())
    }

    /// The directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// The state file.
    fn state_file(&self) -> PathBuf {
        self.0.join("state.json")
    }

    /// Creates the directory with a `.gitignore` that ignores all of it.
    fn create(&self) -> Result<()> {
        std::fs::create_dir_all(&self.0)
            .with_context(|| format!("creating {}", self.0.display()))?;
        let ignore = self.0.join(".gitignore");
        if !ignore.exists() {
            std::fs::write(&ignore, "*\n")
                .with_context(|| format!("writing {}", ignore.display()))?;
        }

        Ok(())
    }

    /// Takes the exclusive lock that guards the state file; it is released
    /// when the returned file is dropped or the process ends.
    ///
    /// With `wait`, blocks until the lock is free (processes of one nextest
    /// run take turns). Without, a held lock is an error: another run is in
    /// progress.
    ///
    /// # Errors
    ///
    /// Fails when the directory or lock file cannot be created, or the lock is
    /// held and `wait` is `false`.
    pub fn lock(&self, wait: bool) -> Result<File> {
        self.create()?;
        let path = self.0.join("lock");
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        if wait {
            file.lock()
                .with_context(|| format!("locking {}", path.display()))?;
            return Ok(file);
        }

        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(TryLockError::WouldBlock) => bail!(
                "another run is in progress in this project ({} is locked)",
                path.display()
            ),
            Err(TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("locking {}", path.display()))
            }
        }
    }

    /// Marks this process as a user of the setup until the returned file is
    /// dropped or the process ends: a shared lock on the `in-use` file.
    ///
    /// Take it under [`RunDir::lock`], after the start, so that a later
    /// start sees it in [`RunDir::in_use_by_others`].
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be created or locked.
    pub fn use_setup(&self) -> Result<File> {
        let (file, path) = self.in_use_file()?;
        file.lock_shared()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(file)
    }

    /// Whether another process still uses the setup (see [`RunDir::use_setup`]),
    /// for example a test process of a live nextest run.
    ///
    /// Call it under [`RunDir::lock`] and before this process calls
    /// [`RunDir::use_setup`]: its own lock counts as another user.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be created or the lock state cannot be read.
    pub fn in_use_by_others(&self) -> Result<bool> {
        let (file, path) = self.in_use_file()?;
        match file.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("locking {}", path.display()))
            }
        }
    }

    /// Opens the `in-use` file of [`RunDir::use_setup`], and returns it with its path.
    fn in_use_file(&self) -> Result<(File, PathBuf)> {
        self.create()?;
        let path = self.0.join("in-use");
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        Ok((file, path))
    }

    /// The state an earlier run left, if any.
    ///
    /// # Errors
    ///
    /// Fails when the file exists but cannot be read, does not parse, or was
    /// written by a newer version. It is never guessed at: a wrong guess
    /// would skip a teardown.
    pub fn read(&self) -> Result<Option<State>> {
        let path = self.state_file();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let state: State = serde_json::from_str(&text).with_context(|| {
            format!(
                "{} is not a run state file; remove it once nothing is left to tear down",
                path.display()
            )
        })?;
        if state.version > STATE_VERSION {
            bail!(
                "{} was written by a newer apitest (state version {}, this one reads {STATE_VERSION})",
                path.display(),
                state.version
            );
        }

        Ok(Some(state))
    }

    /// Stores `state`, replacing what is there. A reader never sees half a
    /// file: it is written next to its place and renamed.
    ///
    /// # Errors
    ///
    /// Fails when the directory or the file cannot be written.
    pub fn write(&self, state: &State) -> Result<()> {
        self.create()?;
        let path = self.state_file();
        crate::atomic::replace(&path, serde_json::to_string_pretty(state)?.as_bytes())
            .with_context(|| format!("writing {}", path.display()))
    }

    /// Removes the state file: nothing is set up any more. A missing file is
    /// not an error.
    ///
    /// # Errors
    ///
    /// Fails when the file exists and cannot be removed.
    pub fn clear(&self) -> Result<()> {
        let path = self.state_file();
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{RunDir, RunStep, Stale, Start, State, on_start};

    #[test]
    fn a_start_follows_the_state_and_the_policy() {
        let aborted = State::started("run-1", vec![]);
        let kept = State {
            kept: true,
            ..aborted.clone()
        };
        for stale in [Stale::Teardown, Stale::Ignore, Stale::Fail] {
            assert_eq!(on_start(None, "run-2", stale), Start::Fresh);
            assert_eq!(on_start(Some(&kept), "run-2", stale), Start::Reuse);
            // Another process of the run that set up.
            assert_eq!(on_start(Some(&aborted), "run-1", stale), Start::Reuse);
        }

        let stale = |policy| on_start(Some(&aborted), "run-2", policy);
        assert_eq!(stale(Stale::Teardown), Start::Recover);
        assert_eq!(stale(Stale::Ignore), Start::Fresh);
        assert_eq!(stale(Stale::Fail), Start::Refuse);
    }

    #[test]
    fn state_survives_the_disk_and_the_directory_ignores_itself() {
        let dir = std::env::temp_dir().join(format!("apitest-lifecycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run_dir = RunDir::new(dir.join(".apitest"));
        assert_eq!(run_dir.read().unwrap(), None);

        let step = RunStep {
            run: Some("./drop.sh ${DB}".into()),
            ..RunStep::default()
        };
        let state = State::started("run-1", vec![step]);
        run_dir.write(&state).unwrap();
        assert_eq!(run_dir.read().unwrap(), Some(state));
        assert_eq!(
            std::fs::read_to_string(run_dir.path().join(".gitignore")).unwrap(),
            "*\n"
        );

        // Held by this run: a second one must not start, a waiting one would.
        let held = run_dir.lock(false).unwrap();
        assert!(run_dir.lock(false).is_err());
        drop(held);
        run_dir.lock(false).unwrap();

        // A user of the setup is seen by every other open of the file.
        assert!(!run_dir.in_use_by_others().unwrap());
        let user = run_dir.use_setup().unwrap();
        assert!(run_dir.in_use_by_others().unwrap());
        drop(user);
        assert!(!run_dir.in_use_by_others().unwrap());

        run_dir.clear().unwrap();
        run_dir.clear().unwrap();
        assert_eq!(run_dir.read().unwrap(), None);

        std::fs::write(run_dir.path().join("state.json"), "not json").unwrap();
        assert!(run_dir.read().is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory where the state or the `in-use` file belongs is an
    /// error that names the file.
    #[test]
    fn a_directory_in_place_of_a_file_is_an_error() {
        let dir =
            std::env::temp_dir().join(format!("apitest-lifecycle-dirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let run_dir = RunDir::new(dir.join(".apitest"));
        std::fs::create_dir_all(run_dir.path().join("state.json")).unwrap();
        std::fs::create_dir_all(run_dir.path().join("in-use")).unwrap();

        let err = run_dir.write(&State::started("run-1", vec![])).unwrap_err();
        assert!(format!("{err}").starts_with("writing "), "{err:#}");
        let err = run_dir.in_use_by_others().unwrap_err();
        assert!(format!("{err}").starts_with("opening "), "{err:#}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
