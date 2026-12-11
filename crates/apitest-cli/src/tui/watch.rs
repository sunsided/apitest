//! Watch mode: a `notify` watcher on the run's files, the debounce that
//! turns a burst of changes into one rerun, and what a change reruns.
//!
//! The watcher only puts changed paths on a channel. The event loop reads
//! that channel, so the tests drive watch mode by sending paths on it
//! instead of writing files.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use notify::event::{MetadataKind, ModifyKind};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use tokio::sync::mpsc;

/// How long the files must stay unchanged before a change reruns.
pub(crate) const WINDOW: Duration = Duration::from_millis(300);

/// The files watch mode watches.
#[derive(Debug, Clone, Default)]
pub(crate) struct Watched {
    /// The suite files: a change reruns the suites loaded from it.
    pub suites: Vec<PathBuf>,
    /// `apitest.nova`, the `.env` files and the local spec files: a change
    /// reloads the configuration and reruns everything selected.
    pub config: Vec<PathBuf>,
}

impl Watched {
    /// Whether every path of `changed` is a suite file: then only their
    /// suites rerun, else everything selected.
    pub(crate) fn only_suites(&self, changed: &BTreeSet<PathBuf>) -> bool {
        let suites: BTreeSet<PathBuf> = self.suites.iter().map(|p| absolute(p)).collect();
        !changed.is_empty() && changed.iter().all(|p| suites.contains(p))
    }

    /// Every watched file, absolute.
    fn all(&self) -> BTreeSet<PathBuf> {
        self.suites
            .iter()
            .chain(&self.config)
            .map(|p| absolute(p))
            .collect()
    }
}

/// The names of the suites in `files` (suite name → file) loaded from one
/// of `changed`.
pub(crate) fn suites_of(
    changed: &BTreeSet<PathBuf>,
    files: &HashMap<String, PathBuf>,
) -> BTreeSet<String> {
    files
        .iter()
        .filter(|(_, file)| changed.contains(&absolute(file)))
        .map(|(name, _)| name.clone())
        .collect()
}

/// `path` with an absolute, canonical directory and its own file name, so
/// it matches the paths in the watcher's events. The file itself is not
/// resolved: it may not exist yet, and an editor may replace a link.
pub(crate) fn absolute(path: &Path) -> PathBuf {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    match (dir.canonicalize(), path.file_name()) {
        (Ok(dir), Some(name)) => dir.join(name),
        _ => std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
    }
}

/// Whether an event of `kind` changed a file. Opening and reading it
/// does not, so reloading the files doesn't trigger the next reload.
fn changes_content(kind: EventKind) -> bool {
    match kind {
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => false,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_) => true,
        _ => false,
    }
}

/// The watcher and the channel it puts changed paths on.
#[derive(Debug)]
pub(crate) struct Watcher {
    /// The watcher's end of the channel; the tests send on a clone.
    pub(crate) tx: mpsc::UnboundedSender<PathBuf>,
    /// Changed paths, as the watcher saw them.
    pub(crate) rx: mpsc::UnboundedReceiver<PathBuf>,
    /// The `notify` watcher while watch mode is on.
    inner: Option<RecommendedWatcher>,
}

impl Default for Watcher {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx,
            inner: None,
        }
    }
}

impl Watcher {
    /// Watches `paths` instead of what it watched. It watches each file's
    /// directory, since editors often save by replacing the file, and
    /// passes on changes of exactly these files.
    ///
    /// # Errors
    ///
    /// Fails when the system's watcher can't be set up.
    pub(crate) fn start(&mut self, paths: &Watched) -> Result<()> {
        self.stop();
        let wanted = paths.all();
        let tx = self.tx.clone();
        let filter = wanted.clone();
        let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            if !changes_content(event.kind) {
                return;
            }

            for p in event.paths.into_iter().filter(|p| filter.contains(p)) {
                let _ = tx.send(p);
            }
        })?;
        let dirs: BTreeSet<&Path> = wanted.iter().filter_map(|p| p.parent()).collect();
        for dir in dirs.into_iter().filter(|d| d.is_dir()) {
            w.watch(dir, RecursiveMode::NonRecursive)?;
        }

        self.inner = Some(w);
        Ok(())
    }

    /// Stops watching.
    pub(crate) fn stop(&mut self) {
        self.inner = None;
    }
}

/// Collects changed paths until none came for a while.
#[derive(Debug)]
pub(crate) struct Debounce {
    /// How long it stays quiet before the changes count.
    window: Duration,
    /// The paths changed so far.
    pending: BTreeSet<PathBuf>,
    /// When the pending changes count, unless another comes first.
    deadline: Option<Instant>,
}

impl Debounce {
    /// A debounce that waits `window` after the last change.
    pub(crate) fn new(window: Duration) -> Self {
        Self {
            window,
            pending: BTreeSet::new(),
            deadline: None,
        }
    }

    /// `path` changed `at`: the changes count `window` later.
    pub(crate) fn add(&mut self, path: PathBuf, at: Instant) {
        self.pending.insert(path);
        self.deadline = Some(at + self.window);
    }

    /// When the pending changes count; `None` without any.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// The pending changes, which are no longer pending.
    pub(crate) fn take(&mut self) -> BTreeSet<PathBuf> {
        self.deadline = None;
        std::mem::take(&mut self.pending)
    }
}

/// Resolves at `deadline`; never without one.
pub(crate) async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{AccessKind, CreateKind, DataChange, RemoveKind};

    #[test]
    fn a_burst_of_changes_counts_once_after_the_last() {
        let mut d = Debounce::new(Duration::from_millis(300));
        let t0 = Instant::now();
        assert_eq!(d.deadline(), None);
        d.add("a".into(), t0);
        d.add("b".into(), t0 + Duration::from_millis(200));
        d.add("a".into(), t0 + Duration::from_millis(250));
        assert_eq!(d.deadline(), Some(t0 + Duration::from_millis(550)));
        assert_eq!(d.take(), ["a".into(), "b".into()].into());
        assert_eq!(d.deadline(), None);
        assert!(d.take().is_empty());
    }

    #[test]
    fn only_suite_files_rerun_their_suites() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b, nova) = (
            tmp.path().join("a.rhai"),
            tmp.path().join("b.rhai"),
            tmp.path().join("apitest.nova"),
        );
        let watched = Watched {
            suites: vec![a.clone(), b.clone()],
            config: vec![nova.clone()],
        };
        let a = absolute(&a);
        assert!(watched.only_suites(&[a.clone()].into()));
        assert!(!watched.only_suites(&[a.clone(), absolute(&nova)].into()));
        assert!(!watched.only_suites(&BTreeSet::new()));
        assert_eq!(watched.all().len(), 3);

        let files = [
            ("sa".to_string(), tmp.path().join("a.rhai")),
            ("sb".to_string(), b),
        ]
        .into();
        assert_eq!(suites_of(&[a].into(), &files), ["sa".to_string()].into());
    }

    #[test]
    fn absolute_resolves_the_directory_only() {
        let here = std::env::current_dir().unwrap().canonicalize().unwrap();
        assert_eq!(absolute(Path::new("x.rhai")), here.join("x.rhai"));
        let missing = Path::new("/no/such/dir/x.rhai");
        assert_eq!(absolute(missing), std::path::absolute(missing).unwrap());
    }

    #[test]
    fn reading_a_file_is_not_a_change() {
        assert!(changes_content(EventKind::Create(CreateKind::File)));
        assert!(changes_content(EventKind::Modify(ModifyKind::Data(
            DataChange::Any
        ))));
        assert!(changes_content(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::WriteTime
        ))));
        assert!(changes_content(EventKind::Remove(RemoveKind::File)));
        assert!(!changes_content(EventKind::Modify(ModifyKind::Metadata(
            MetadataKind::AccessTime
        ))));
        assert!(!changes_content(EventKind::Access(AccessKind::Read)));
    }

    /// The real watcher passes on a write to a watched file and nothing
    /// for its neighbours.
    #[tokio::test]
    async fn the_watcher_sees_a_write() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("s.rhai");
        std::fs::write(&file, "1").unwrap();
        let mut w = Watcher::default();
        w.start(&Watched {
            suites: vec![file.clone()],
            config: vec![tmp.path().join("missing/apitest.nova")],
        })
        .unwrap();
        std::fs::write(tmp.path().join("other.rhai"), "x").unwrap();
        std::fs::write(&file, "2").unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(10), w.rx.recv()).await;
        assert_eq!(seen.unwrap(), Some(absolute(&file)));
        w.stop();
    }

    /// A save that writes a temporary file and renames it over the watched
    /// one, as vim and `sed -i` do, is seen as a change of the watched file.
    #[tokio::test]
    async fn the_watcher_sees_a_rename_over_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("apitest.nova");
        std::fs::write(&file, "1").unwrap();
        let mut w = Watcher::default();
        w.start(&Watched {
            suites: vec![],
            config: vec![file.clone()],
        })
        .unwrap();
        let swap = tmp.path().join(".apitest.nova.swp");
        std::fs::write(&swap, "2").unwrap();
        std::fs::rename(&swap, &file).unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(10), w.rx.recv()).await;
        assert_eq!(seen.unwrap(), Some(absolute(&file)));
    }
}
