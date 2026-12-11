//! Run history: every finished run as one JSON file in the history
//! directory (`--history-dir`, by default `.apitest/runs/`), for baselines
//! and for opening earlier runs.
//!
//! A run file holds the redacted reports, the request timings without
//! captured headers or bodies, the cause chains next to the reports, and
//! what decides whether two runs are comparable: fingerprint, host, mode,
//! selection and suite set. It is written to a temporary file and renamed,
//! so a reader never sees half a file. The oldest files are pruned down to
//! [`KEEP`]; the pinned run is never pruned.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::hash::{BuildHasher as _, RandomState};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use apitest::events::{Event, RequestEvent, RunId, RunOutcome, SuitePlan, TestPlan};
use apitest::report::{StepReport, SuiteReport, TestReport};
use apitest::runner::Selection;
use apitest::suite::Concurrency;

/// The run-file version this build writes, and the newest it reads. Only a
/// change that older readers would misread raises it; a new field comes
/// with a default instead.
pub(crate) const VERSION: u32 = 1;

/// How many run files are kept.
pub(crate) const KEEP: usize = 50;

/// The file in the history directory that names the pinned run.
pub(crate) const PINNED: &str = "pinned";

/// The shape of a run-file name: `9` stands for a digit, `f` for a
/// lowercase hex digit, anything else for itself.
const PATTERN: &str = "99999999T999999.999Z-ffffffff.json";

/// The selection a run ran with, as recorded in its file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecordedSelection {
    /// Every test.
    All,
    /// Tests whose name contains one of these substrings (`--only`).
    Matching(Vec<String>),
    /// Exactly the tests with these ids (a rerun from the TUI).
    Exact(BTreeSet<String>),
    /// A test set that something outside the selection narrowed: in
    /// process a `--tags` filter, which leaves scenarios out at load time.
    External {
        /// The narrowing arguments, as given.
        filter: Option<String>,
        /// A nextest `--partition`; always `None` in process.
        partition: Option<String>,
    },
}

impl RecordedSelection {
    /// The recorded form of `select`. `All` becomes `External` when the
    /// tag expression `tags` narrowed the loaded suites; a narrower
    /// selection stays as it is, since it is never a full run either way.
    pub(crate) fn of(select: &Selection, tags: Option<&str>) -> Self {
        match (select, tags) {
            (Selection::All, Some(tags)) => Self::External {
                filter: Some(format!("--tags {tags}")),
                partition: None,
            },
            (Selection::All, None) => Self::All,
            (Selection::Matching(names), _) => Self::Matching(names.clone()),
            (Selection::Exact(ids), _) => Self::Exact(ids.clone()),
        }
    }
}

/// How a run ran its suites.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    /// Loaded and run by this process.
    #[default]
    InProcess,
    /// Compiled Rust suites under cargo (`--cargo`), merged from their
    /// test processes.
    Cargo,
}

/// Events the run's sink did not queue, as its final `Dropped` counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Dropped {
    /// `Request` events over the bulk budget.
    pub(crate) requests: u64,
    /// `Log` events over the bulk budget.
    pub(crate) logs: u64,
    /// Other events after the lifecycle limit.
    pub(crate) lifecycle: u64,
}

/// One of the fingerprints of a merged `--cargo` run whose processes
/// disagreed.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct FingerprintEntry {
    /// What went into it, readable, secret values masked.
    pub(crate) inputs: Vec<(String, String)>,
    /// The tests started under it.
    pub(crate) tests: Vec<String>,
}

/// The cause chains of one suite, which its report doesn't serialize.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SuiteChains {
    /// The setup error's chain; empty if setup passed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) setup: Vec<String>,
    /// Failed tests' chains, by test id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) tests: BTreeMap<String, Vec<String>>,
}

/// One run, as written to and read from its file. Fields without
/// `#[serde(default)]` are required: a file without them is unreadable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RunFile {
    /// The file's version, [`VERSION`] when written.
    pub(crate) version: u32,
    /// The suites' reports, redacted, as `--json` writes them.
    pub(crate) reports: Vec<SuiteReport>,
    /// How the run ended.
    pub(crate) outcome: RunOutcome,
    /// What the event stream dropped.
    pub(crate) dropped: Dropped,
    /// The tests the run selected.
    pub(crate) selection: RecordedSelection,
    /// The names of the run's suites, the key of a full run's basis.
    pub(crate) suites: BTreeSet<String>,
    /// Every request's timing, in the order they ended, without captured
    /// headers or bodies.
    #[serde(default)]
    pub(crate) requests: Vec<RequestEvent>,
    /// How the suites ran.
    #[serde(default)]
    pub(crate) mode: Mode,
    /// A `--cargo` run's compiled tests, `<package>::<target>::<test id>`,
    /// the key of its full runs' basis; empty in process.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) compiled: BTreeSet<String>,
    /// A `--cargo` run's test binaries, `<package>::<target>`, for display.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) cargo_targets: Vec<String>,
    /// A `--cargo` run's cargo profile, `dev` unless a flag said otherwise.
    #[serde(default)]
    pub(crate) build_profile: Option<String>,
    /// A `--cargo` run's target triple, if one was set; `None` is the host's.
    #[serde(default)]
    pub(crate) target: Option<String>,
    /// The rustflags variables cargo reads, each with a SHA-256 of its
    /// value when a `--cargo` run started; to tell whether runs had the
    /// same flags, not part of the fingerprint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) rustflags_env: BTreeMap<String, String>,
    /// SHA-256 over what changes what the run measures; `None` if mixed.
    #[serde(default)]
    pub(crate) fingerprint: Option<String>,
    /// What went into `fingerprint`, readable, secret values masked.
    #[serde(default)]
    pub(crate) fingerprint_inputs: Vec<(String, String)>,
    /// The host the run ran on; `None` if mixed.
    #[serde(default)]
    pub(crate) host: Option<String>,
    /// A merged run's fingerprints with the tests started under each,
    /// when its processes disagreed (`fingerprint` is then `None`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) fingerprints: BTreeMap<String, FingerprintEntry>,
    /// A merged run's hosts with the tests started on each, when its
    /// processes disagreed (`host` is then `None`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) hosts: BTreeMap<String, Vec<String>>,
    /// Cause chains by suite name.
    #[serde(default)]
    pub(crate) chains: BTreeMap<String, SuiteChains>,
    /// Whether `dropped` is exact rather than a lower bound.
    #[serde(default = "exact")]
    pub(crate) dropped_exact: bool,
    /// Whether the stream was cut short (`Truncated`).
    #[serde(default)]
    pub(crate) truncated: bool,
    /// The checkout's git revision, if the history directory is in one.
    #[serde(default)]
    pub(crate) git_revision: Option<String>,
}

impl RunFile {
    /// The events that show this run in the UI as it ended: its plan, each
    /// test's steps, requests and report with its chain, each suite's
    /// report, and `RunFinished` with the suites' total duration.
    pub(crate) fn events(&self) -> Vec<Event> {
        let plans = self.reports.iter().map(|s| SuitePlan {
            suite: s.suite.clone(),
            tests: s
                .tests
                .iter()
                .map(|t| TestPlan {
                    id: t.id.clone(),
                    name: t.name.clone(),
                    concurrency: Concurrency::default(),
                    resources: vec![],
                })
                .collect(),
        });
        let mut events = vec![Event::RunStarted {
            version: apitest::events::VERSION,
            run: RunId(String::new()),
            fingerprint: self.fingerprint.clone().unwrap_or_default(),
            fingerprint_inputs: self.fingerprint_inputs.clone(),
            host: self.host.clone().unwrap_or_default(),
            suites: plans.collect(),
        }];
        for s in &self.reports {
            let chains = self.chains.get(&s.suite);
            for t in &s.tests {
                events.extend(self.test_events(t, chains));
            }

            events.push(Event::SuiteFinished {
                report: s.clone(),
                setup_chain: chains.map(|c| c.setup.clone()).unwrap_or_default(),
            });
        }

        events.push(Event::RunFinished {
            run: RunId(String::new()),
            outcome: self.outcome.clone(),
            ms: self.reports.iter().map(|s| s.duration_ms).sum(),
        });
        events
    }

    /// The events of test `t`: its steps started in the order they began
    /// (their ids) and finished in the order they ended, its requests, and
    /// its report with its chain from `chains`.
    fn test_events(&self, t: &TestReport, chains: Option<&SuiteChains>) -> Vec<Event> {
        let mut started: Vec<&StepReport> = t.steps.iter().filter(|s| s.id.is_some()).collect();
        started.sort_by_key(|s| s.id);
        let mut events: Vec<Event> = started
            .iter()
            .filter_map(|s| {
                Some(Event::StepStarted {
                    test: t.id.clone(),
                    step: s.id?,
                    parent: s.parent,
                    name: s.name.clone(),
                })
            })
            .collect();
        events.extend(t.steps.iter().filter_map(|s| {
            Some(Event::StepFinished {
                test: t.id.clone(),
                step: s.id?,
                ms: s.duration_ms,
                at_ms: None,
                error: s.error.clone(),
            })
        }));
        events.extend(
            self.requests
                .iter()
                .filter(|r| r.test.as_deref() == Some(t.id.as_str()))
                .cloned()
                .map(Event::Request),
        );
        let chain = chains.and_then(|c| c.tests.get(&t.id)).cloned();
        events.push(Event::TestFinished {
            report: t.clone(),
            chain: chain.unwrap_or_default(),
        });
        events
    }
}

/// `dropped_exact` of a file without it.
fn exact() -> bool {
    true
}

/// Builds the [`RunFile`] of a run from its events.
#[derive(Debug)]
pub(crate) struct Recorder {
    /// The file so far; `RunFinished` sets its outcome.
    file: RunFile,
    /// Failed tests' cause chains, by test id, until their suite finishes.
    chains: HashMap<String, Vec<String>>,
    /// Whether `RunFinished` arrived.
    finished: bool,
}

impl Recorder {
    /// A recorder for a run of `selection`.
    pub(crate) fn new(selection: RecordedSelection) -> Self {
        Self {
            file: RunFile {
                version: VERSION,
                reports: vec![],
                outcome: RunOutcome::Crashed {
                    message: "stream ended without RunFinished".into(),
                },
                dropped: Dropped::default(),
                selection,
                suites: BTreeSet::new(),
                requests: vec![],
                mode: Mode::InProcess,
                compiled: BTreeSet::new(),
                cargo_targets: vec![],
                build_profile: None,
                target: None,
                rustflags_env: BTreeMap::new(),
                fingerprint: None,
                fingerprint_inputs: vec![],
                host: None,
                fingerprints: BTreeMap::new(),
                hosts: BTreeMap::new(),
                chains: BTreeMap::new(),
                dropped_exact: true,
                truncated: false,
                git_revision: None,
            },
            chains: HashMap::new(),
            finished: false,
        }
    }

    /// Folds `event` in. Its strings are already redacted: the sink masks
    /// every event before it is queued.
    pub(crate) fn on_event(&mut self, event: &Event) {
        let f = &mut self.file;
        match event {
            Event::RunStarted {
                fingerprint,
                fingerprint_inputs,
                host,
                suites,
                ..
            } => {
                f.fingerprint = Some(fingerprint.clone());
                f.fingerprint_inputs.clone_from(fingerprint_inputs);
                f.host = Some(host.clone());
                // A merged `--cargo` run sends one per test process.
                f.suites.extend(suites.iter().map(|s| s.suite.clone()));
            }
            Event::Request(r) => f.requests.push(RequestEvent {
                capture: None,
                ..r.clone()
            }),
            Event::TestFinished { report, chain } if !chain.is_empty() => {
                self.chains.insert(report.id.clone(), chain.clone());
            }
            Event::SuiteFinished {
                report,
                setup_chain,
            } => {
                let mut chains = SuiteChains {
                    setup: setup_chain.clone(),
                    tests: BTreeMap::new(),
                };
                for t in &report.tests {
                    if let Some(c) = self.chains.remove(&t.id) {
                        chains.tests.insert(t.id.clone(), c);
                    }
                }

                if chains != SuiteChains::default() {
                    f.chains.insert(report.suite.clone(), chains);
                }
                f.reports.push(report.clone());
            }
            Event::Dropped {
                requests,
                logs,
                lifecycle,
            } => {
                f.dropped = Dropped {
                    requests: *requests,
                    logs: *logs,
                    lifecycle: *lifecycle,
                };
            }
            Event::Truncated { .. } => f.truncated = true,
            Event::RunFinished { outcome, .. } => {
                f.outcome = outcome.clone();
                self.finished = true;
            }
            _ => {}
        }
    }

    /// The run's file, if its stream ended with `RunFinished`.
    pub(crate) fn finish(self) -> Option<RunFile> {
        self.finished.then_some(self.file)
    }
}

/// A history directory.
#[derive(Debug, Clone)]
pub(crate) struct History {
    /// Where the run files are.
    pub(crate) dir: PathBuf,
}

/// What [`History::record`] did.
#[derive(Debug)]
pub(crate) struct Written {
    /// The new run file's name.
    pub(crate) name: String,
    /// Whether the directory had to be created, on the first run.
    pub(crate) created: bool,
}

impl History {
    /// Writes `run`, finished `now`, as a new run file with the checkout's
    /// git revision, then prunes the oldest files down to [`KEEP`].
    ///
    /// # Errors
    ///
    /// Fails when the directory can't be created or listed, or the file
    /// can't be written or a pruned one deleted; names the path.
    pub(crate) fn record(&self, mut run: RunFile, now: SystemTime) -> io::Result<Written> {
        let dir = &self.dir;
        let created = !dir.exists();
        fs::create_dir_all(dir).map_err(|e| at(dir, &e))?;
        run.git_revision = git_revision(dir);

        let json = serde_json::to_vec_pretty(&run).map_err(io::Error::other)?;
        // Another process may have taken the name; a new salt avoids it.
        let mut tries = 0;
        let name = loop {
            let name = file_name(now, salt(now));
            match write_new(dir, &name, &json) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 8 => tries += 1,
                Err(e) => return Err(at(&dir.join(&name), &e)),
                Ok(()) => break name,
            }
        };

        prune(dir, KEEP).map_err(|e| at(dir, &e))?;
        Ok(Written { name, created })
    }

    /// The directory as shown: relative to the current directory where it
    /// is below it.
    pub(crate) fn shown(&self) -> &Path {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| self.dir.strip_prefix(cwd).ok())
            .unwrap_or(&self.dir)
    }
}

/// `e`, with the path it happened at.
fn at(path: &Path, e: &io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// The run-file name for `now` in UTC, with `salt` as its 8 hex digits:
/// `20261119T145306.123Z-3f9a0c1e.json`. The fixed width makes the names
/// sort by time.
fn file_name(now: SystemTime, salt: u32) -> String {
    let since = now.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (y, m, d) = civil(secs / 86_400);
    let s = secs % 86_400;
    format!(
        "{y:04}{m:02}{d:02}T{:02}{:02}{:02}.{:03}Z-{salt:08x}.json",
        s / 3600,
        s / 60 % 60,
        s % 60,
        since.subsec_millis()
    )
}

/// The Gregorian date `days` after 1970-01-01, as year, month and day
/// (Howard Hinnant's `civil_from_days`, for days on or after the epoch).
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + u64::from(m <= 2), m, d)
}

/// A salt for a file name: the low 32 bits of a hash keyed from the OS's
/// randomness, so two processes that finish a run in the same millisecond
/// are unlikely to pick the same name. [`write_new`] refuses a clash
/// anyway, so uniqueness doesn't rest on it.
fn salt(now: SystemTime) -> u32 {
    // Each `RandomState` gets new keys, from a per-thread random seed.
    let h = RandomState::new().hash_one((now, std::process::id()));
    u32::try_from(h % (1 << 32)).unwrap_or_default()
}

/// Whether `name` is a run file's name; the history ignores every other
/// file, `pinned` and temporary files included.
pub(crate) fn is_run_file(name: &str) -> bool {
    name.len() == PATTERN.len()
        && name.bytes().zip(PATTERN.bytes()).all(|(c, p)| match p {
            b'9' => c.is_ascii_digit(),
            b'f' => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
            _ => c == p,
        })
}

/// Writes `bytes` as the new file `dir/name`, through a temporary file in
/// `dir`: the file appears whole or not at all, and never replaces an
/// existing one, on Unix and Windows alike. A temporary file left by a
/// failure is removed.
///
/// # Errors
///
/// `AlreadyExists` if `dir/name` exists; else why writing failed.
fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    // Its name starts with `.tmp`, so it never looks like a run file.
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.persist_noclobber(dir.join(name))
        .map(drop)
        .map_err(|e| e.error)
}

/// The run files in `dir`, oldest first.
///
/// # Errors
///
/// Fails when `dir` can't be listed.
pub(crate) fn run_files(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = vec![];
    for entry in fs::read_dir(dir)? {
        if let Ok(name) = entry?.file_name().into_string()
            && is_run_file(&name)
        {
            names.push(name);
        }
    }

    names.sort();
    Ok(names)
}

/// The pinned run's file name, if `dir/pinned` names a run file.
pub(crate) fn pinned(dir: &Path) -> Option<String> {
    let name = fs::read_to_string(dir.join(PINNED)).ok()?;
    let name = name.trim();
    is_run_file(name).then(|| name.to_string())
}

/// Deletes the oldest run files in `dir` until `keep` are left, never the
/// pinned one. Returns the names deleted.
///
/// # Errors
///
/// Fails when `dir` can't be listed or a file can't be deleted; a file
/// that is already gone is not an error.
fn prune(dir: &Path, keep: usize) -> io::Result<Vec<String>> {
    let names = run_files(dir)?;
    let excess = names.len().saturating_sub(keep);
    let pinned = pinned(dir);
    let oldest = names
        .into_iter()
        .filter(|n| Some(n) != pinned.as_ref())
        .take(excess);
    remove_all(dir, oldest)
}

/// Deletes the run files `names` in `dir`; one that is already gone, by
/// another process pruning the same directory, counts as deleted.
fn remove_all(dir: &Path, names: impl Iterator<Item = String>) -> io::Result<Vec<String>> {
    let mut removed = vec![];
    for name in names {
        match fs::remove_file(dir.join(&name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => removed.push(name),
        }
    }

    Ok(removed)
}

/// Reads the run file at `path`.
///
/// # Errors
///
/// Says why the file is unreadable: it can't be read, isn't JSON, has no
/// version or a newer one than [`VERSION`], or lacks a required field.
pub(crate) fn read(path: &Path) -> Result<RunFile, String> {
    let bytes = fs::read(path).map_err(|e| format!("can't be read: {e}"))?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("not JSON: {e}"))?;
    // The version first: a newer file may lack fields this build needs.
    match value.get("version").map(serde_json::Value::as_u64) {
        None => return Err("no version".into()),
        Some(None) => return Err("the version is not a number".into()),
        Some(Some(v)) if v > u64::from(VERSION) => {
            return Err(format!("version {v}, this build reads up to {VERSION}"));
        }
        Some(Some(_)) => {}
    }

    serde_json::from_value(value).map_err(|e| e.to_string())
}

/// Pins the run file `name` as the baseline, or unpins with `None`, by
/// writing or deleting `dir/pinned`.
///
/// # Errors
///
/// Fails when the file can't be written or deleted; names the path.
pub(crate) fn pin(dir: &Path, name: Option<&str>) -> io::Result<()> {
    let path = dir.join(PINNED);
    let done = match name {
        // Through a temporary file, so a reader never sees half a name.
        Some(name) => tempfile::NamedTempFile::new_in(dir).and_then(|mut tmp| {
            tmp.write_all(name.as_bytes())?;
            tmp.persist(&path).map(drop).map_err(|e| e.error)
        }),
        None => fs::remove_file(&path).or_else(|e| match e.kind() {
            io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        }),
    };
    done.map_err(|e| at(&path, &e))
}

/// One run file, as listed.
#[derive(Debug)]
pub(crate) struct Entry {
    /// Its file name.
    pub(crate) name: String,
    /// Its display number, `#14`; nothing stores it.
    pub(crate) number: u32,
    /// Its contents, or why it can't be read.
    pub(crate) run: Result<RunFile, String>,
}

/// The run files of a history directory, with their display numbers, and
/// the pinned one.
#[derive(Debug, Default)]
pub(crate) struct Runs {
    /// The run files, oldest first.
    pub(crate) entries: Vec<Entry>,
    /// The name of the pinned run file.
    pub(crate) pinned: Option<String>,
    /// The display number the next new file gets.
    next: u32,
}

impl Runs {
    /// The run files in `dir`, numbered from 1 in name order; none if it
    /// doesn't exist yet.
    pub(crate) fn load(dir: &Path) -> Self {
        let mut runs = Self {
            next: 1,
            ..Self::default()
        };
        runs.refresh(dir);
        runs
    }

    /// Catches up with `dir`: new run files are read and take the next
    /// numbers in name order, files gone (pruned) are dropped, and a
    /// number stays with its file.
    pub(crate) fn refresh(&mut self, dir: &Path) {
        let names = run_files(dir).unwrap_or_default();
        self.entries
            .retain(|e| names.binary_search(&e.name).is_ok());
        for name in names {
            if self.get(&name).is_none() {
                let run = read(&dir.join(&name));
                self.entries.push(Entry {
                    name,
                    number: self.next,
                    run,
                });
                self.next += 1;
            }
        }

        self.entries.sort_by(|a, b| a.name.cmp(&b.name));
        self.pinned = pinned(dir);
    }

    /// The display number the next new run file gets.
    pub(crate) fn next_number(&self) -> u32 {
        self.next
    }

    /// The run file `name`.
    pub(crate) fn get(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

/// The git revision of the checkout `dir` is in, if any.
fn git_revision(dir: &Path) -> Option<String> {
    // stderr stays off the full-screen UI: outside a checkout git complains.
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let rev = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !rev.is_empty()).then_some(rev)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Duration;

    use apitest::Outcome;
    use apitest::events::{Capture, Validation};

    use super::*;

    /// The time `secs` and `ms` after the epoch.
    fn time(secs: u64, ms: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(ms)
    }

    /// A run file of `outcome` with no suites.
    pub(crate) fn run_file(outcome: RunOutcome) -> RunFile {
        let mut r = Recorder::new(RecordedSelection::All);
        r.on_event(&Event::RunFinished {
            run: RunId("r".into()),
            outcome,
            ms: 1.0,
        });
        r.finish().unwrap()
    }

    #[test]
    fn names_are_utc_times_with_a_salt() {
        let name = file_name(time(1_795_099_986, 123), 0x3f9a_0c1e);
        assert_eq!(name, "20261119T145306.123Z-3f9a0c1e.json");
        assert!(is_run_file(&name));
        assert_eq!(
            file_name(time(951_868_799, 7), 1),
            "20000229T235959.007Z-00000001.json"
        );
        assert_eq!(
            file_name(time(4_107_542_400, 0), u32::MAX),
            "21000301T000000.000Z-ffffffff.json"
        );
        assert_eq!(
            file_name(UNIX_EPOCH, 0),
            "19700101T000000.000Z-00000000.json"
        );
    }

    #[test]
    fn only_run_file_names_count() {
        for other in [
            PINNED,
            ".20261119T145306.123Z-3f9a0c1e.json.tmp",
            "20261119T145306.123Z-3F9A0C1E.json",
            "20261119T145306.123Z-3f9a0c1g.json",
            "20261119T145306.123Z-3f9a0c1e.jsonx",
            "20261119-145306.123Z-3f9a0c1e.json",
            "",
        ] {
            assert!(!is_run_file(other), "{other}");
        }
    }

    /// Two names made the same millisecond differ; the salt is random.
    #[test]
    fn salts_differ() {
        let now = SystemTime::now();
        let salts: BTreeSet<u32> = (0..8).map(|_| salt(now)).collect();
        assert!(salts.len() > 1, "{salts:?}");
    }

    #[test]
    fn a_record_writes_the_file_whole_and_says_when_it_created_the_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let history = History {
            dir: tmp.path().join("runs"),
        };
        let at = SystemTime::now();
        assert!(
            history
                .record(run_file(RunOutcome::Passed), at)
                .unwrap()
                .created
        );
        let later = at + Duration::from_millis(1);
        let second = history.record(run_file(RunOutcome::Failed), later).unwrap();
        assert!(!second.created);

        // Both runs, oldest first, and no temporary file.
        let listed: Vec<String> = fs::read_dir(&history.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let names = run_files(&history.dir).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(names.len(), 2);
        assert_eq!(names[1], second.name);
        let back = read(&history.dir.join(&names[0])).unwrap();
        assert_eq!(back.outcome, RunOutcome::Passed);
        assert_eq!(back.version, VERSION);
    }

    #[test]
    fn a_failed_write_leaves_no_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        // The name is taken, by a directory here.
        let name = "20261119T145306.123Z-3f9a0c1e.json";
        fs::create_dir_all(tmp.path().join(name).join("x")).unwrap();
        assert!(write_new(tmp.path(), name, b"{}").is_err());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);

        let history = History {
            dir: tmp.path().join(name).join("x").join("file"),
        };
        fs::write(&history.dir, "").unwrap();
        let err = history
            .record(run_file(RunOutcome::Passed), SystemTime::now())
            .unwrap_err();
        assert!(err.to_string().contains("file"), "{err}");
    }

    /// A file of the same name, as another process could have written in
    /// the same millisecond, is never replaced.
    #[test]
    fn a_new_file_never_replaces_another() {
        let tmp = tempfile::tempdir().unwrap();
        let name = file_name(UNIX_EPOCH, 0);
        write_new(tmp.path(), &name, b"first").unwrap();
        let err = write_new(tmp.path(), &name, b"second").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(tmp.path().join(&name)).unwrap(), b"first");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    /// 53 runs, the oldest pinned, and two files that aren't runs: the
    /// three oldest unpinned runs go, the pin and the other files stay.
    #[test]
    fn pruning_keeps_the_newest_and_the_pinned() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let names: Vec<String> = (0..53).map(|i| file_name(time(i, 0), 1)).collect();
        for n in &names {
            fs::write(dir.join(n), "{}").unwrap();
        }
        fs::write(dir.join(PINNED), format!("{}\n", names[0])).unwrap();
        fs::write(dir.join("notes.txt"), "").unwrap();

        let pruned = prune(dir, KEEP).unwrap();
        assert_eq!(pruned, names[1..4]);
        let left = run_files(dir).unwrap();
        assert_eq!(left.len(), KEEP);
        assert_eq!(left[0], names[0]);
        assert_eq!(left[1], names[4]);
        assert!(dir.join("notes.txt").exists() && dir.join(PINNED).exists());
        assert_eq!(prune(dir, KEEP).unwrap(), Vec::<String>::new());
    }

    /// A file another process pruned first is not an error; another
    /// failure to delete is.
    #[test]
    fn an_already_gone_file_counts_as_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = file_name(UNIX_EPOCH, 0);
        let removed = remove_all(tmp.path(), [gone.clone()].into_iter()).unwrap();
        assert_eq!(removed, [gone]);

        fs::create_dir_all(tmp.path().join("full").join("x")).unwrap();
        assert!(remove_all(tmp.path(), ["full".to_string()].into_iter()).is_err());
    }

    #[test]
    fn a_pin_must_name_a_run_file() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(pinned(tmp.path()), None);
        fs::write(tmp.path().join(PINNED), "#13").unwrap();
        assert_eq!(pinned(tmp.path()), None);
        let name = file_name(UNIX_EPOCH, 0);
        fs::write(tmp.path().join(PINNED), &name).unwrap();
        assert_eq!(pinned(tmp.path()), Some(name));
    }

    /// The reason `read` gives for a file holding `json`.
    fn unreadable(json: &str) -> String {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run.json");
        fs::write(&path, json).unwrap();
        read(&path).unwrap_err()
    }

    /// The smallest readable file: only the required fields.
    const MINIMAL: &str = r#"{"version": 1, "reports": [], "outcome": {"status": "passed"},
        "dropped": {}, "selection": "all", "suites": ["billing"]}"#;

    /// Without the optional fields, each takes its documented default.
    #[test]
    fn optional_fields_have_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("run.json");
        fs::write(&path, MINIMAL).unwrap();
        let run = read(&path).unwrap();
        assert_eq!(run.mode, Mode::InProcess);
        assert!(run.dropped_exact && !run.truncated);
        assert_eq!(run.dropped, Dropped::default());
        assert!(run.fingerprint.is_none() && run.host.is_none() && run.git_revision.is_none());
        assert!(run.fingerprint_inputs.is_empty() && run.chains.is_empty());
        assert!(run.requests.is_empty());
        assert_eq!(run.suites, BTreeSet::from(["billing".to_string()]));
        assert!(run.compiled.is_empty() && run.cargo_targets.is_empty());
        assert!(run.build_profile.is_none() && run.target.is_none());
        assert!(run.rustflags_env.is_empty());

        // Fields a later version adds are ignored; a cargo run reads.
        let later = MINIMAL.replace(
            r#""version": 1,"#,
            r#""version": 1, "mode": "cargo", "compiled": ["a"], "#,
        );
        fs::write(&path, later).unwrap();
        let cargo = read(&path).unwrap();
        assert_eq!(cargo.mode, Mode::Cargo);
        assert_eq!(cargo.compiled, BTreeSet::from(["a".to_string()]));
    }

    /// Each required field missing, a newer or no version, and no JSON at
    /// all each give their reason.
    #[test]
    fn unreadable_files_say_why() {
        for field in ["reports", "outcome", "dropped", "selection", "suites"] {
            let value: serde_json::Value = serde_json::from_str(MINIMAL).unwrap();
            let mut map = value.as_object().unwrap().clone();
            map.remove(field);
            let reason = unreadable(&serde_json::Value::Object(map).to_string());
            assert_eq!(reason, format!("missing field `{field}`"));
        }

        let newer = MINIMAL.replace(r#""version": 1"#, r#""version": 2"#);
        assert_eq!(unreadable(&newer), "version 2, this build reads up to 1");
        let text = MINIMAL.replace(r#""version": 1"#, r#""version": "1""#);
        assert_eq!(unreadable(&text), "the version is not a number");
        assert_eq!(unreadable("[]"), "no version");
        assert!(unreadable("{").starts_with("not JSON: "));

        let tmp = tempfile::tempdir().unwrap();
        let reason = read(&tmp.path().join("gone.json")).unwrap_err();
        assert!(reason.starts_with("can't be read: "), "{reason}");
    }

    /// Files present at the start are numbered in name order; a later one
    /// takes the next number, a pruned one leaves a hole, and unreadable
    /// files are listed with their reason.
    #[test]
    fn runs_keep_their_numbers() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let name = |s| file_name(time(s, 0), 0);
        fs::write(dir.join(name(2)), "{").unwrap();
        fs::write(dir.join(name(1)), MINIMAL).unwrap();
        fs::write(dir.join(PINNED), name(1)).unwrap();
        let mut runs = Runs::load(dir);
        let numbers: Vec<(u32, bool)> = runs
            .entries
            .iter()
            .map(|e| (e.number, e.run.is_ok()))
            .collect();
        assert_eq!(numbers, [(1, true), (2, false)]);
        assert_eq!(runs.pinned, Some(name(1)));
        assert_eq!(runs.next_number(), 3);

        fs::remove_file(dir.join(name(1))).unwrap();
        fs::write(dir.join(name(3)), MINIMAL).unwrap();
        pin(dir, None).unwrap();
        pin(dir, None).unwrap();
        runs.refresh(dir);
        let numbers: Vec<u32> = runs.entries.iter().map(|e| e.number).collect();
        assert_eq!(numbers, [2, 3]);
        assert_eq!(runs.pinned, None);

        pin(dir, Some(&name(3))).unwrap();
        assert_eq!(pinned(dir), Some(name(3)));
        assert_eq!(Runs::load(&dir.join("missing")).entries.len(), 0);
    }

    /// A replayed run shows every step with its duration and error: steps
    /// with ids nest by their parent, and a report whose steps have no ids
    /// (written without an event sink) shows them from the report.
    #[test]
    fn a_replayed_run_keeps_its_steps() {
        use apitest::events::StepId;

        use crate::tui::tree::{Row, Tree};

        let step = |name: &str, id: Option<u64>, parent: Option<u64>| StepReport {
            name: name.into(),
            duration_ms: 2.0,
            error: Some(format!("{name} broke")),
            id: id.map(StepId),
            parent: parent.map(StepId),
            verdict: None,
        };
        for (steps, depths) in [
            (
                vec![
                    step("inner", Some(2), Some(1)),
                    step("outer", Some(1), None),
                ],
                vec![0, 1],
            ),
            (
                vec![step("a", None, None), step("b", None, None)],
                vec![0, 0],
            ),
        ] {
            let mut file = run_file(RunOutcome::Failed);
            let mut t = failed_test();
            t.steps = steps;
            file.reports = vec![SuiteReport {
                suite: "s".into(),
                tests: vec![t],
                setup_error: None,
                setup_chain: vec![],
                teardown_errors: vec![],
                drift: vec![],
                notes: vec![],
                duration_ms: 4.0,
                not_run: false,
            }];

            let mut tree = Tree::default();
            let at = std::time::Instant::now();
            tree.start(at);
            for e in file.events() {
                tree.on_event(&e, at);
            }
            assert_eq!(tree.rows(""), [Row::Suite(0), Row::Test(0, 0)]);
            let shown = &tree.suites[0].tests[0].steps;
            assert_eq!(shown.len(), 2);
            assert!(shown.iter().all(|s| s.ms == Some(2.0) && s.error.is_some()));
            assert_eq!(shown.iter().map(|s| s.depth).collect::<Vec<_>>(), depths);
        }
    }

    /// A failed test of suite `s` with its chain.
    fn failed_test() -> TestReport {
        TestReport {
            name: "t".into(),
            id: "s::t".into(),
            outcome: Outcome::Failed {
                message: "a: b".into(),
                chain: vec![],
            },
            duration_ms: 3.0,
            paused_ms: 0.0,
            teardown_errors: vec![],
            steps: vec![],
        }
    }

    /// The events of a run of suite `s` with one failed test, before its
    /// `RunFinished`: a request with a captured body, drops, truncation.
    fn events() -> Vec<Event> {
        let report = SuiteReport {
            suite: "s".into(),
            tests: vec![failed_test()],
            setup_error: None,
            setup_chain: vec![],
            teardown_errors: vec![],
            drift: vec![],
            notes: vec![],
            duration_ms: 4.0,
            not_run: false,
        };
        let request = RequestEvent {
            test: Some("s::t".into()),
            step: None,
            method: "GET".into(),
            path_template: "/x".into(),
            operation: None,
            status: Some(200),
            ms: 2.0,
            at_ms: Some(1.0),
            trace_id: None,
            validation: Validation::NotValidated,
            capture: Some(Capture {
                request_headers: vec![],
                response_headers: vec![],
                request_body: None,
                response_body: Some("body".into()),
            }),
        };
        vec![
            Event::RunStarted {
                version: 1,
                run: RunId("r".into()),
                fingerprint: "f".into(),
                fingerprint_inputs: vec![("max_parallel".into(), "4".into())],
                host: "h".into(),
                suites: vec![SuitePlan {
                    suite: "s".into(),
                    tests: vec![],
                }],
            },
            Event::Request(request),
            Event::TestFinished {
                report: failed_test(),
                chain: vec!["a".into(), "b".into()],
            },
            Event::SuiteFinished {
                report,
                setup_chain: vec![],
            },
            Event::Dropped {
                requests: 1,
                logs: 2,
                lifecycle: 3,
            },
            Event::Truncated { lifecycle_bytes: 9 },
        ]
    }

    /// The recorder keeps the run's identity, reports, chains next to them,
    /// request timings without captures, drops and the outcome; a stream
    /// without `RunFinished` yields no file.
    #[test]
    fn the_recorder_keeps_what_a_run_file_needs() {
        let mut r = Recorder::new(RecordedSelection::of(&Selection::All, None));
        for e in events() {
            r.on_event(&e);
        }

        let unfinished = Recorder::new(RecordedSelection::All);
        assert!(unfinished.finish().is_none());
        r.on_event(&Event::RunFinished {
            run: RunId("r".into()),
            outcome: RunOutcome::Cancelled,
            ms: 5.0,
        });
        let f = r.finish().unwrap();
        assert_eq!(f.fingerprint.as_deref(), Some("f"));
        assert_eq!(f.host.as_deref(), Some("h"));
        assert_eq!(f.suites, BTreeSet::from(["s".to_string()]));
        assert_eq!(f.chains["s"].tests["s::t"], ["a", "b"]);
        assert_eq!(f.requests.len(), 1);
        assert!(f.requests[0].capture.is_none());
        assert_eq!(f.dropped.lifecycle, 3);
        assert!(f.truncated);
        assert_eq!(f.outcome, RunOutcome::Cancelled);
        assert_eq!(f.reports.len(), 1);
    }

    #[test]
    fn a_tag_filter_records_the_selection_as_external() {
        let exact = Selection::Exact(["s::t".to_string()].into());
        assert_eq!(
            RecordedSelection::of(&exact, None),
            RecordedSelection::Exact(["s::t".to_string()].into())
        );
        assert_eq!(
            RecordedSelection::of(&Selection::Matching(vec!["t".into()]), None),
            RecordedSelection::Matching(vec!["t".into()])
        );
        assert_eq!(
            RecordedSelection::of(&exact, Some("@smoke")),
            RecordedSelection::Exact(["s::t".to_string()].into()),
            "a rerun under --tags records what it reran"
        );
        assert_eq!(
            RecordedSelection::of(&Selection::All, Some("@smoke")),
            RecordedSelection::External {
                filter: Some("--tags @smoke".into()),
                partition: None
            }
        );
    }
}
