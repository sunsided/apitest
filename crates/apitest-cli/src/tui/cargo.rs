//! `apitest tui --cargo`: Rust suites compiled into test binaries, run
//! under `cargo test` or `cargo nextest run`, and followed through the
//! events each test process sends to `APITEST_EVENTS`.
//!
//! ```mermaid
//! flowchart LR
//!     run[run task] -->|binds first| listener[listener: socket or port]
//!     run -->|spawns, APITEST_EVENTS| cargo[cargo test / nextest]
//!     cargo --> p1[test process] & p2[test process]
//!     p1 & p2 -->|token, then ndjson| listener
//!     listener -->|one reader per connection| merge[Merge]
//!     merge -->|one run's events| ui[event loop]
//! ```
//!
//! Before the tests run, the list step builds them and lists every
//! compiled test ([`Listed`]), the basis of the run's comparison. The run
//! ends when cargo exits and every connection closed, or 2 s after cargo
//! exited; then the merge sends the combined suites and `RunFinished`,
//! and the run task hands back what the run's file records besides
//! ([`Record`]). [`run_headless`] runs the same without the UI and the
//! list step, for `cargo apitest run`.

mod listen;
mod merge;

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, bail};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;

use apitest::Cancel;
use apitest::events::Event;
use apitest::runner::Selection;

use crate::tui::driver::{ActiveRun, Done, Events};
use crate::tui::history::{Mode, RecordedSelection, RunFile};
use listen::{Listener, admit};
pub(crate) use merge::BUILD_SUITE;
use merge::{Exit, Facts, Merge};

/// How long the run waits after cargo exited for open connections to send
/// `RunFinished`.
const GRACE: Duration = Duration::from_secs(2);

/// How long cargo and its test processes get after the interrupt of a
/// cancel before they are killed.
const KILL_AFTER: Duration = Duration::from_secs(5);

/// The process group of the cargo now running, `0` if none: what
/// [`kill_running`] kills.
#[cfg(unix)]
static RUNNING: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// The last lines of cargo's output that are kept, for a failed build.
const OUTPUT_LINES: usize = 500;

/// The flags that say how cargo or nextest handles a failure; without one,
/// the run passes `--no-fail-fast`, so a failure doesn't hide the tests
/// after it.
const FAIL_FAST: [&str; 3] = ["--no-fail-fast", "--fail-fast", "--max-fail"];

/// Cargo and nextest flags that change the build or how nextest runs, but
/// not which tests run, and whether each takes a value. What they resolve
/// to goes into the fingerprint ([`Cargo::fingerprint_inputs`]).
const BUILD: [(&str, bool); 10] = [
    ("--release", false),
    ("-r", false),
    ("--features", true),
    ("-F", true),
    ("--all-features", false),
    ("--no-default-features", false),
    ("--profile", true),
    ("--cargo-profile", true),
    ("--target", true),
    ("--config-file", true),
];

/// Cargo flags that pick the packages built, and whether each takes a
/// value; the compiled tests show what they picked.
const SCOPE: [(&str, bool); 4] = [
    ("-p", true),
    ("--package", true),
    ("--workspace", false),
    ("--manifest-path", true),
];

/// The most bytes of test ids one invocation passes, well below the
/// 32 767 characters Windows allows a command line or a variable.
const SELECT_BYTES: usize = 16 * 1024;

/// One cargo invocation of a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invocation {
    /// cargo's arguments.
    pub args: Vec<String>,
    /// `APITEST_SELECT` for the test processes: the test ids to run, one
    /// per line. Without it, the variable is removed.
    pub select: Option<String>,
}

/// `ids` in chunks of at most [`SELECT_BYTES`], one per line, each with at
/// least one id.
fn chunks(ids: Vec<String>) -> Vec<Vec<String>> {
    let (mut out, mut len): (Vec<Vec<String>>, usize) = (vec![], 0);
    for id in ids {
        match out.last_mut() {
            Some(last) if len + id.len() < SELECT_BYTES => {
                len += id.len() + 1;
                last.push(id);
            }
            _ => {
                len = id.len() + 1;
                out.push(vec![id]);
            }
        }
    }
    out
}

/// What `apitest tui --cargo` runs: the cargo command, without the
/// selection a rerun adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cargo {
    /// The program, `$CARGO` or else `cargo`.
    pub program: OsString,
    /// `test`, or `nextest run`.
    pub subcommand: Vec<String>,
    /// The list step's subcommand: `test --no-run` or `nextest list`, with
    /// JSON output.
    pub list: Vec<String>,
    /// The `--test` targets.
    pub targets: Vec<String>,
    /// Further cargo arguments, passed before `--`.
    pub args: Vec<String>,
    /// Arguments for the test binaries, passed after `--` on full runs.
    pub test_args: Vec<String>,
    /// `--socket-dir`: where the socket's directory goes (Unix only).
    pub socket_dir: Option<PathBuf>,
}

impl Cargo {
    /// `cargo test`, or with `nextest` `cargo nextest run`, of the test
    /// targets `targets`, with cargo arguments `args` and test binary
    /// arguments `test_args`. Adds `--no-fail-fast` unless `args` says how
    /// to handle a failure.
    #[must_use]
    pub(crate) fn new(
        nextest: bool,
        targets: Vec<String>,
        mut args: Vec<String>,
        test_args: Vec<String>,
    ) -> Self {
        let (subcommand, list) = if nextest {
            (
                vec!["nextest", "run"],
                vec!["nextest", "list", "--message-format", "json"],
            )
        } else {
            (
                vec!["test"],
                vec!["test", "--no-run", "--message-format", "json"],
            )
        };
        let strings = |v: Vec<&str>| v.into_iter().map(String::from).collect();
        if !args
            .iter()
            .any(|a| FAIL_FAST.iter().any(|f| a.starts_with(f)))
        {
            args.push("--no-fail-fast".into());
        }

        Self {
            program: std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
            subcommand: strings(subcommand),
            list: strings(list),
            targets,
            args,
            test_args,
            socket_dir: None,
        }
    }

    /// Each cargo invocation that runs `select`, one after the other: one
    /// for every test, one per name of a `Matching`, and for test ids
    /// one per [`SELECT_BYTES`] of ids. nextest takes them all after
    /// `--exact`; a test binary under `cargo test` takes a single filter,
    /// so the ids go in `APITEST_SELECT` and the filter is the first id,
    /// which keeps test binaries without apitest from running their
    /// tests. A rerun leaves out [`Cargo::test_args`].
    pub(crate) fn invocations(&self, select: &Selection) -> Vec<Invocation> {
        let base: Vec<String> = self
            .subcommand
            .iter()
            .cloned()
            .chain(
                self.targets
                    .iter()
                    .flat_map(|t| ["--test".into(), t.clone()]),
            )
            .chain(self.args.iter().cloned())
            .collect();
        let with = |tail: Vec<String>, select: Option<String>| {
            let mut args = base.clone();
            if !tail.is_empty() {
                args.push("--".into());
                args.extend(tail);
            }
            Invocation { args, select }
        };
        match select {
            Selection::Exact(ids) if !real(ids).is_empty() => chunks(real(ids))
                .into_iter()
                .map(|ids| {
                    let exact = "--exact".to_string();
                    if self.nextest() {
                        with([exact].into_iter().chain(ids).collect(), None)
                    } else {
                        with(vec![exact, ids[0].clone()], Some(ids.join("\n")))
                    }
                })
                .collect(),
            Selection::Matching(names) if !names.is_empty() => {
                names.iter().map(|n| with(vec![n.clone()], None)).collect()
            }
            _ => vec![with(self.test_args.clone(), None)],
        }
    }

    /// The cargo arguments split into the build and scope flags of
    /// [`BUILD`] and [`SCOPE`], each with its value (`--x v` or `--x=v`),
    /// and the rest, without `--no-fail-fast`.
    fn split(&self) -> (Vec<(&str, Option<&str>)>, Vec<&String>) {
        let (mut known, mut rest) = (vec![], vec![]);
        let mut args = self.args.iter();
        while let Some(a) = args.next() {
            let (name, inline) = match a.split_once('=') {
                Some((n, v)) if n.starts_with("--") => (n, Some(v)),
                _ => (a.as_str(), None),
            };
            match BUILD.iter().chain(&SCOPE).find(|(f, _)| *f == name) {
                Some((f, true)) => {
                    known.push((*f, inline.or_else(|| args.next().map(String::as_str))));
                }
                Some((f, false)) if inline.is_none() => known.push((*f, None)),
                _ if a == "--no-fail-fast" => {}
                _ => rest.push(a),
            }
        }
        (known, rest)
    }

    /// Whether this runs under nextest.
    fn nextest(&self) -> bool {
        self.subcommand.first().is_some_and(|s| s == "nextest")
    }

    /// The arguments of the list step: the targets and the build and scope
    /// flags, without a test filter.
    fn list_args(&self) -> Vec<String> {
        let mut args = self.list.clone();
        for t in &self.targets {
            args.extend(["--test".into(), t.clone()]);
        }
        for (flag, value) in self.split().0 {
            args.push(flag.into());
            args.extend(value.map(String::from));
        }
        args
    }

    /// What the build and nextest flags resolve to, as fingerprint inputs:
    /// the cargo profile and target, the features, and under nextest its
    /// profile and config file.
    pub(crate) fn fingerprint_inputs(&self) -> Vec<(String, String)> {
        let (known, _) = self.split();
        let value = |flag: &str| {
            known
                .iter()
                .rev()
                .find(|(f, _)| *f == flag)
                .and_then(|(_, v)| *v)
        };
        let mut inputs = vec![
            ("cargo.profile".to_string(), self.build_profile()),
            (
                "cargo.target".into(),
                self.target().unwrap_or_else(|| "host".into()),
            ),
        ];
        let features: Vec<&str> = known
            .iter()
            .filter_map(|(f, v)| match *f {
                "--features" | "-F" => *v,
                "--all-features" | "--no-default-features" => Some(*f),
                _ => None,
            })
            .collect();
        if !features.is_empty() {
            inputs.push(("cargo.features".into(), features.join(" ")));
        }
        if self.nextest() {
            let env = std::env::var("NEXTEST_PROFILE").ok();
            let profile = value("--profile").or(env.as_deref()).unwrap_or("default");
            inputs.push(("nextest.profile".into(), profile.into()));
            if let Some(c) = value("--config-file") {
                inputs.push(("nextest.config".into(), c.into()));
            }
        }
        inputs
    }

    /// The cargo profile: `--profile` (under nextest `--cargo-profile`),
    /// else `release` with `--release`, else `dev`.
    fn build_profile(&self) -> String {
        let (known, _) = self.split();
        let flag = if self.nextest() {
            "--cargo-profile"
        } else {
            "--profile"
        };
        let named = known.iter().rev().find(|(f, _)| *f == flag);
        match named.and_then(|(_, v)| *v) {
            Some(p) => p.into(),
            None if known.iter().any(|(f, _)| ["--release", "-r"].contains(f)) => "release".into(),
            None => "dev".into(),
        }
    }

    /// The target triple, if `--target` or `CARGO_BUILD_TARGET` sets one.
    ///
    /// shortcut: `build.target` in cargo's config files isn't read, so
    /// such a target is recorded as the host's; read `cargo config get`
    /// if that turns up.
    fn target(&self) -> Option<String> {
        let (known, _) = self.split();
        let flag = known.iter().rev().find(|(f, _)| *f == "--target");
        flag.and_then(|(_, v)| v.map(String::from))
            .or_else(|| std::env::var("CARGO_BUILD_TARGET").ok())
            .filter(|t| !t.is_empty())
    }

    /// How a run of `select` is recorded: `All` unless a cargo or test
    /// binary argument other than the build and scope flags narrows it,
    /// or a rerun does; `External` with the narrowing arguments then.
    /// A nextest profile that filters on its own shows in the list step.
    pub(crate) fn recorded(&self, select: &Selection) -> RecordedSelection {
        let user: Vec<&String> = self.split().1.into_iter().chain(&self.test_args).collect();
        let partition = user
            .iter()
            .position(|a| a.starts_with("--partition"))
            .and_then(|i| match user[i].split_once('=') {
                Some((_, v)) => Some(v.to_string()),
                None => user.get(i + 1).map(|v| (*v).clone()),
            });
        let filter = match select {
            Selection::Exact(ids) if !real(ids).is_empty() => Some(
                real(ids)
                    .iter()
                    .map(|id| format!("--exact {id}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            Selection::Matching(names) if !names.is_empty() => Some(names.join(" ")),
            _ if !user.is_empty() => Some(
                user.iter()
                    .map(|a| a.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => return RecordedSelection::All,
        };
        RecordedSelection::External { filter, partition }
    }
}

/// Binds a listener as each run will, and drops it: a socket directory
/// that is unusable, or too long a socket path, fails here, before the
/// screen opens. Call it inside the runtime.
///
/// # Errors
///
/// As binding fails, naming the path and where it came from.
pub(crate) fn check_listener(socket_dir: Option<PathBuf>) -> anyhow::Result<()> {
    Listener::bind(socket_dir).map(drop)
}

/// The ids of `ids` that name tests: the test that shows a failed build
/// isn't one.
fn real(ids: &BTreeSet<String>) -> Vec<String> {
    let build = format!("{BUILD_SUITE}::");
    ids.iter()
        .filter(|id| !id.starts_with(&build))
        .cloned()
        .collect()
}

/// The rustflags variables cargo reads among `vars`, for the history:
/// each with a SHA-256 fingerprint of its value, never the value, which
/// can hold a `--cfg` secret, a token in a `link-arg` or a user's path.
///
/// # Cryptography note
///
/// A fingerprint, not a protection: it only tells whether two runs had
/// the same flags. A short or guessable value can be found from it.
pub(crate) fn rustflags_env(
    vars: impl Iterator<Item = (String, String)>,
) -> BTreeMap<String, String> {
    vars.filter(|(k, _)| {
        [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
        ]
        .contains(&k.as_str())
            || (k.starts_with("CARGO_TARGET_") && k.ends_with("_RUSTFLAGS"))
    })
    .map(|(k, v)| (k, merge::sha256_hex(&v)))
    .collect()
}

/// What the list step found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Listed {
    /// Every compiled test, `<package>::<target>::<test id>`.
    tests: BTreeSet<String>,
    /// The test binaries, `<package>::<target>`.
    targets: Vec<String>,
    /// Whether the nextest profile leaves tests out (`default-filter`).
    filtered: bool,
}

/// What a merged run's file records besides its events. Only a
/// `--cargo` run has one, so [`Record::apply`] sets the cargo-only fields
/// unconditionally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    /// The merge's findings.
    facts: Facts,
    /// The run's selection, as cargo ran it.
    selection: RecordedSelection,
    /// What the list step found; `None` if it failed or was cancelled.
    listed: Option<Listed>,
    /// The cargo profile.
    build_profile: String,
    /// The target triple, if one was set.
    target: Option<String>,
    /// The rustflags variables when the run started.
    rustflags_env: BTreeMap<String, String>,
}

impl Record {
    /// The tests the list step found compiled, if it ran.
    pub(crate) fn compiled(&self) -> Option<&BTreeSet<String>> {
        self.listed.as_ref().map(|l| &l.tests)
    }

    /// Whether a test process connected; without one nothing ran.
    pub(crate) fn connected(&self) -> bool {
        self.facts.connected
    }

    /// `file`, built from the merged events, as a `--cargo` run: its mode,
    /// selection, compiled tests and build, fingerprints, hosts and
    /// whether its drops are exact.
    pub(crate) fn apply(self, mut file: RunFile) -> RunFile {
        let f = self.facts;
        file.mode = Mode::Cargo;
        file.selection = self.selection;
        if let Some(l) = self.listed {
            file.compiled = l.tests;
            file.cargo_targets = l.targets;
        }
        file.build_profile = Some(self.build_profile);
        file.target = self.target;
        file.rustflags_env = self.rustflags_env;
        if f.fingerprint.is_none() {
            // The per-hash inputs are in `fingerprints`.
            file.fingerprint_inputs.clear();
        }
        file.fingerprint = f.fingerprint;
        file.fingerprints = f.fingerprints;
        file.host = f.host;
        file.hosts = f.hosts;
        file.dropped_exact = f.dropped_exact;
        file
    }
}

/// Starts a run of `select` under `cargo`: binds the listener, then runs
/// each invocation, merging what the test processes send. Cancelling it
/// interrupts cargo.
pub(crate) fn start(cargo: &Cargo, select: &Selection) -> ActiveRun {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = Cancel::default();
    let mut selection = cargo.recorded(select);
    let invocations = cargo.invocations(select);
    let (cargo, c) = (cargo.clone(), cancel.clone());
    let task = tokio::spawn(async move {
        let (facts, listed, _) = follow(&cargo, invocations, true, &c, &tx).await;
        if listed.as_ref().is_some_and(|l| l.filtered) && selection == RecordedSelection::All {
            selection = RecordedSelection::External {
                filter: Some("default-filter of the nextest profile".into()),
                partition: None,
            };
        }
        let record = Record {
            facts,
            selection,
            listed,
            build_profile: cargo.build_profile(),
            target: cargo.target(),
            rustflags_env: rustflags_env(std::env::vars()),
        };
        Done {
            cargo: Some(record),
            ..Done::default()
        }
    });
    ActiveRun {
        rx: Events::Merged(rx),
        task,
        cancel,
    }
}

/// Runs every test `cargo` selects without the UI, as the UI's run does:
/// binds the listener, runs cargo, and merges what the test processes
/// send. Cancelling `cancel` interrupts cargo.
///
/// Returns `(events, output)`: the merged events in order, and the last
/// lines of output (cargo's, its processes', and the run's own errors).
/// Nothing fails as a `Result`. Without a test process, the events are:
///
/// - those of a failed `[cargo]::build` test, ending in a failed
///   `RunFinished`, when cargo failed or the listener couldn't be bound
///   (then cargo doesn't run, and `output` holds the listener's error);
/// - none, when cargo passed or the run was cancelled.
///
/// Call [`check_listener`] first to fail early on an unusable socket
/// directory.
pub(crate) async fn run_headless(cargo: &Cargo, cancel: &Cancel) -> (Vec<Event>, Vec<String>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let invocations = cargo.invocations(&Selection::All);
    let (_, _, output) = follow(cargo, invocations, false, cancel, &tx).await;
    drop(tx);
    let mut events = vec![];
    while let Some(e) = rx.recv().await {
        events.push(e);
    }

    (events, output)
}

/// What a connection's reader sends: an event, or `None` once it closed.
type Msg = (usize, Option<Event>);

/// The run itself: listens, takes the list step if `listing`, runs
/// `invocations` of `cargo`'s program one after the other until one is
/// cancelled, sends the merged events to `tx`, and returns what the run's
/// file records besides, what the list step found and the last lines of
/// output. A list step that fails ends the run as a failed build.
async fn follow(
    cargo: &Cargo,
    invocations: Vec<Invocation>,
    listing: bool,
    cancel: &Cancel,
    tx: &mpsc::UnboundedSender<Event>,
) -> (Facts, Option<Listed>, Vec<String>) {
    let started = Instant::now();
    let program = &cargo.program;
    let output = Output::default();
    let listener = match Listener::bind(cargo.socket_dir.clone()) {
        Ok(l) => Some(l),
        Err(e) => {
            output.push(format!("listening for the test processes failed: {e:#}"));
            None
        }
    };
    let mut run = Following::new(cargo.fingerprint_inputs(), tx);
    run.merge.nextest = cargo.nextest();
    let mut failed = listener.is_none();
    let mut listed = None;
    if listener.is_some() && listing {
        let found = list(program, &cargo.list_args(), &output, cancel).await;
        (failed, run.cancelled) = (found.is_err(), matches!(found, Ok(None)));
        listed = found.unwrap_or_else(|e| {
            output.push(format!("listing the tests failed: {e:#}"));
            None
        });
    }
    if let Some(listener) = listener.as_ref().filter(|_| !failed) {
        for invocation in invocations {
            run.cancelled |= cancel.is_cancelled();
            if run.cancelled {
                break;
            }

            match run
                .invocation(listener, program, &invocation, &output, cancel)
                .await
            {
                Ok(status) => failed |= !status.success(),
                Err(e) => {
                    output.push(format!("running {}: {e}", program.to_string_lossy()));
                    failed = true;
                    break;
                }
            }
        }

        run.grace(listener).await;
    }

    run.readers.abort_all();
    let open: Vec<usize> = run.open.drain().collect();
    for conn in open {
        let events = run.merge.closed(conn, run.cancelled);
        run.send(events);
    }

    let lines = output.take();
    let exit = Exit {
        cancelled: run.cancelled,
        failed: failed && !run.cancelled,
        output: lines.clone(),
    };
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let (events, facts) = std::mem::take(&mut run.merge).finish(exit, ms);
    run.send(events);
    (facts, listed, lines)
}

/// The list step: runs `program` with `args` (`cargo test --no-run` or
/// `cargo nextest list`, both with JSON output), and under `cargo test`
/// each test binary it built with `--list`, as cargo would run it. Returns
/// `None` when `cancel` interrupted it.
///
/// # Errors
///
/// When a command can't be started or fails; cargo's diagnostics go to
/// `output`.
async fn list(
    program: &OsString,
    args: &[String],
    output: &Output,
    cancel: &Cancel,
) -> anyhow::Result<Option<Listed>> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let Some((ok, stdout)) = capture(cmd, output, cancel).await? else {
        return Ok(None);
    };
    let mut listed = Listed::default();
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(suites) = v.get("rust-suites").and_then(Value::as_object) {
            nextest_suites(suites, &mut listed);
        } else if let Some(rendered) = v.pointer("/message/rendered").and_then(Value::as_str) {
            output.push(rendered.trim_end().to_string());
        } else if ok && v["reason"] == "compiler-artifact" && v["profile"]["test"] == true {
            let (Some(exe), Some(name)) = (v["executable"].as_str(), v["target"]["name"].as_str())
            else {
                continue;
            };
            let manifest = Path::new(v["manifest_path"].as_str().unwrap_or_default());
            let package = package_name(v["package_id"].as_str().unwrap_or_default());
            let bin = format!("{package}::{name}");
            let mut cmd = Command::new(exe);
            let dir = manifest.parent().unwrap_or(Path::new("."));
            cmd.args(["--list", "--format", "terse"])
                .current_dir(dir)
                .env("CARGO_MANIFEST_DIR", dir);
            let Some((ok, tests)) = capture(cmd, output, cancel).await? else {
                return Ok(None);
            };
            if !ok {
                bail!("{exe} --list failed");
            }
            let names = tests.lines().filter_map(|l| l.strip_suffix(": test"));
            listed.tests.extend(names.map(|t| format!("{bin}::{t}")));
            listed.targets.push(bin);
        }
    }
    if !ok {
        let line = args.join(" ");
        bail!("{} {line} failed", program.to_string_lossy());
    }

    Ok(Some(listed))
}

/// Adds the test binaries and tests of nextest's `rust-suites` to
/// `listed`, noting a test the profile's `default-filter` leaves out.
fn nextest_suites(suites: &serde_json::Map<String, Value>, listed: &mut Listed) {
    for s in suites.values() {
        let (package, name) = (&s["package-name"], &s["binary-name"]);
        let bin = format!(
            "{}::{}",
            package.as_str().unwrap_or_default(),
            name.as_str().unwrap_or_default()
        );
        let cases = s["testcases"].as_object().into_iter().flatten();
        for (test, case) in cases {
            listed.filtered |= case["filter-match"]["reason"] == "default-filter";
            listed.tests.insert(format!("{bin}::{test}"));
        }
        listed.targets.push(bin);
    }
}

/// The package name in a cargo package id: `path+file:///x/name#1.0`, or
/// `...#name@1.0` when the directory is named otherwise.
fn package_name(id: &str) -> &str {
    match id.rsplit_once('#') {
        Some((_, v)) if v.contains('@') => v.split('@').next().unwrap_or(v),
        Some((url, _)) => url.rsplit('/').next().unwrap_or(url),
        None => id,
    }
}

/// Runs `cmd` without `APITEST_EVENTS`, so its processes never connect,
/// until it exits; its stderr goes to `output`. Returns whether it
/// succeeded and its stdout, or `None` when `cancel` interrupted it.
///
/// # Errors
///
/// When it can't be started or waited for.
async fn capture(
    mut cmd: Command,
    output: &Output,
    cancel: &Cancel,
) -> anyhow::Result<Option<(bool, String)>> {
    cmd.env_remove("APITEST_EVENTS")
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let what = cmd.as_std().get_program().display().to_string();
    let mut child = cmd.spawn().with_context(|| format!("running {what}"))?;
    let mut stdout = child.stdout.take();
    let read = tokio::spawn(async move {
        let mut s = String::new();
        if let Some(out) = stdout.as_mut() {
            let _ = out.read_to_string(&mut s).await;
        }
        s
    });
    let err = child
        .stderr
        .take()
        .map(|e| tokio::spawn(output.clone().collect(e)));
    let status = tokio::select! {
        status = child.wait() => status.with_context(|| format!("waiting for {what}"))?,
        () = cancel.cancelled() => {
            let group = child.id().and_then(|id| i32::try_from(id).ok());
            interrupt(&mut child, group);
            return Ok(None);
        }
    };
    if let Some(e) = err {
        let _ = e.await;
    }
    Ok(Some((status.success(), read.await.unwrap_or_default())))
}

/// The state of a run while it follows its processes.
struct Following<'a> {
    /// The merge of their streams.
    merge: Merge,
    /// The connections that haven't closed.
    open: HashSet<usize>,
    /// The next connection's number.
    next: usize,
    /// One reader task per connection.
    readers: JoinSet<()>,
    /// What the readers send, and the sender they clone.
    msgs: (mpsc::UnboundedSender<Msg>, mpsc::UnboundedReceiver<Msg>),
    /// Whether the person cancelled the run.
    cancelled: bool,
    /// Where the merged events go.
    tx: &'a mpsc::UnboundedSender<Event>,
}

impl<'a> Following<'a> {
    /// A run that adds `build` to each process's fingerprint and sends
    /// its merged events to `tx`.
    fn new(build: Vec<(String, String)>, tx: &'a mpsc::UnboundedSender<Event>) -> Self {
        let mut merge = Merge::default();
        merge.build = build;
        Self {
            merge,
            open: HashSet::new(),
            next: 0,
            readers: JoinSet::new(),
            msgs: mpsc::unbounded_channel(),
            cancelled: false,
            tx,
        }
    }

    /// Runs `program` with `args` until it exits, taking connections and
    /// their events meanwhile; a cancel interrupts it, and kills it, on
    /// Unix with its whole process group, if it is still running
    /// [`KILL_AFTER`] later. A test process that outlives cargo after a
    /// cancel is killed then too (Unix).
    async fn invocation(
        &mut self,
        listener: &Listener,
        program: &OsString,
        invocation: &Invocation,
        output: &Output,
        cancel: &Cancel,
    ) -> std::io::Result<ExitStatus> {
        let mut child = spawn(program, invocation, listener, output)?;
        // Taken now: once cargo is reaped, `id()` is `None`.
        let group = child.id().and_then(|id| i32::try_from(id).ok());
        #[cfg(unix)]
        RUNNING.store(group.unwrap_or(0), std::sync::atomic::Ordering::Relaxed);
        let mut kill_at: Option<Instant> = None;
        let status = loop {
            tokio::select! {
                status = child.wait() => break status,
                conn = listener.accept() => self.accepted(conn, listener),
                Some((conn, event)) = self.msgs.1.recv() => self.on_msg(conn, event),
                () = cancel.cancelled(), if !self.cancelled => {
                    self.cancelled = true;
                    interrupt(&mut child, group);
                    kill_at = Some(Instant::now() + KILL_AFTER);
                }
                () = tokio::time::sleep_until(kill_at.unwrap_or_else(Instant::now)), if kill_at.is_some() => {
                    kill(&mut child, group);
                    kill_at = None;
                }
            }
        };
        #[cfg(unix)]
        {
            if let (Some(at), Some(g)) = (kill_at, group) {
                linger(g, at).await;
            }
            RUNNING.store(0, std::sync::atomic::Ordering::Relaxed);
        }
        status
    }

    /// After cargo exited: takes the connections still queued and the
    /// events of open ones, until every connection closed and none came
    /// for a moment, or [`GRACE`] ran out.
    async fn grace(&mut self, listener: &Listener) {
        let deadline = Instant::now() + GRACE;
        // A process that wrote everything and exited may still wait in
        // the listener's queue.
        let quiet = Duration::from_millis(100);
        loop {
            let settle = Instant::now() + quiet;
            tokio::select! {
                biased;
                conn = listener.accept() => self.accepted(conn, listener),
                Some((conn, event)) = self.msgs.1.recv() => self.on_msg(conn, event),
                () = tokio::time::sleep_until(deadline) => return,
                () = tokio::time::sleep_until(settle), if self.open.is_empty() => return,
            }
        }
    }

    /// Starts the reader of a new connection.
    fn accepted(&mut self, conn: std::io::Result<listen::Stream>, listener: &Listener) {
        let Ok(stream) = conn else { return };
        let id = self.next;
        self.next += 1;
        self.open.insert(id);
        let (tx, token) = (self.msgs.0.clone(), listener.token().to_string());
        self.readers.spawn(read(id, stream, token, tx));
    }

    /// Folds what connection `conn` sent in: an event, or its end.
    fn on_msg(&mut self, conn: usize, event: Option<Event>) {
        let events = if let Some(e) = event {
            self.merge.on_event(conn, e, std::time::Instant::now())
        } else {
            self.open.remove(&conn);
            self.merge.closed(conn, self.cancelled)
        };
        self.send(events);
    }

    /// Passes `events` on to the UI.
    fn send(&self, events: Vec<Event>) {
        for e in events {
            let _ = self.tx.send(e);
        }
    }
}

/// Reads connection `conn`: its token, then one event per line, sent to
/// `tx`, then its end. A connection whose first line isn't `token` is
/// closed and ends at once, having sent nothing. A line that doesn't
/// parse is skipped.
async fn read(conn: usize, stream: listen::Stream, token: String, tx: mpsc::UnboundedSender<Msg>) {
    if let Some(reader) = admit(stream, &token).await {
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(event) = serde_json::from_str::<Event>(&line) {
                let _ = tx.send((conn, Some(event)));
            }
        }
    }

    let _ = tx.send((conn, None));
}

/// Spawns `program` with `invocation`'s arguments and `APITEST_SELECT`,
/// `APITEST_EVENTS` pointing to `listener`,
/// no colours and no terminal input; its output lines go to `output`. On
/// Unix it gets a process group of its own, so a cancel interrupts it and
/// its test processes together.
fn spawn(
    program: &OsString,
    invocation: &Invocation,
    listener: &Listener,
    output: &Output,
) -> std::io::Result<Child> {
    let value = listener.value().map_err(std::io::Error::other)?;
    let mut cmd = Command::new(program);
    match &invocation.select {
        Some(ids) => cmd.env("APITEST_SELECT", ids),
        None => cmd.env_remove("APITEST_SELECT"),
    };
    cmd.args(&invocation.args)
        .env("APITEST_EVENTS", value)
        .env("CARGO_TERM_COLOR", "never")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    if let Some(out) = child.stdout.take() {
        tokio::spawn(output.clone().collect(out));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(output.clone().collect(err));
    }
    Ok(child)
}

/// Interrupts `child`, the leader of process group `group`: on Unix the
/// group gets `SIGINT`, as from a terminal's Ctrl-C; elsewhere it is
/// killed.
fn interrupt(child: &mut Child, group: Option<i32>) {
    #[cfg(not(unix))]
    let _ = group;
    #[cfg(unix)]
    if signal_group(group, rustix::process::Signal::INT) {
        return;
    }

    let _ = child.start_kill();
}

/// Kills `child`, the leader of process group `group`: on Unix the whole
/// group, so no test process is left behind.
fn kill(child: &mut Child, group: Option<i32>) {
    #[cfg(not(unix))]
    let _ = group;
    #[cfg(unix)]
    if signal_group(group, rustix::process::Signal::KILL) {
        return;
    }

    let _ = child.start_kill();
}

/// Sends `signal` to process group `group`; whether it was sent.
#[cfg(unix)]
fn signal_group(group: Option<i32>, signal: rustix::process::Signal) -> bool {
    group
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|g| rustix::process::kill_process_group(g, signal).is_ok())
}

/// After cargo exited on a cancel: waits until its process group `group`
/// is empty, or kills what is left of it at `at`.
#[cfg(unix)]
async fn linger(group: i32, at: Instant) {
    let Some(g) = rustix::process::Pid::from_raw(group) else {
        return;
    };
    while rustix::process::test_kill_process_group(g).is_ok() {
        if Instant::now() >= at {
            let _ = rustix::process::kill_process_group(g, rustix::process::Signal::KILL);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Kills the process group of the cargo now running, if any (Unix), for
/// an exit that skips the run's own cleanup: the second Ctrl-C of
/// `cargo apitest run`. Elsewhere it does nothing.
pub(crate) fn kill_running() {
    #[cfg(unix)]
    signal_group(
        Some(RUNNING.load(std::sync::atomic::Ordering::Relaxed)),
        rustix::process::Signal::KILL,
    );
}

/// The last [`OUTPUT_LINES`] lines cargo and its processes printed.
#[derive(Debug, Clone, Default)]
struct Output(Arc<Mutex<VecDeque<String>>>);

impl Output {
    /// Adds `line`, dropping the oldest beyond the limit.
    fn push(&self, line: String) {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if lines.len() == OUTPUT_LINES {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    /// The lines so far.
    fn take(&self) -> Vec<String> {
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.drain(..).collect()
    }

    /// Adds every line of `from` until it ends.
    async fn collect(self, from: impl AsyncRead + Unpin) {
        let mut lines = BufReader::new(from).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            self.push(line);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The name of [`a_test_process`], for spawning it.
    pub(crate) const TEST_PROCESS: &str = "tui::cargo::tests::a_test_process";

    /// The name of [`a_hanging_test_process`], for spawning it.
    pub(crate) const HANGING_PROCESS: &str = "tui::cargo::tests::a_hanging_test_process";

    /// The name of [`a_passing_test_process_that_fails`], for spawning it.
    const FAILING_BINARY: &str = "tui::cargo::tests::a_passing_test_process_that_fails";

    /// The name of [`a_cargo_test_list`], for spawning it.
    pub(crate) const CARGO_TEST_LIST: &str = "tui::cargo::tests::a_cargo_test_list";

    /// The name of [`a_nextest_list`], for spawning it.
    pub(crate) const NEXTEST_LIST: &str = "tui::cargo::tests::a_nextest_list";

    /// A `--cargo` run with this test binary in cargo's place: its test
    /// `process` stands in for the run, `list` for the list step, each
    /// followed by `--`, so cargo's flags become filters that match
    /// nothing else. The socket's directory goes in `sockets`.
    pub(crate) fn stand_in_cargo(process: &str, list: &str, sockets: &Path) -> Cargo {
        let exact = |test: &str, more: &[&str]| {
            [test, "--exact"]
                .iter()
                .chain(more)
                .chain(&["--"])
                .map(|a| (*a).to_string())
                .collect()
        };
        Cargo {
            program: std::env::current_exe().unwrap().into(),
            subcommand: exact(process, &[]),
            list: exact(list, &["--nocapture"]),
            targets: vec![],
            args: vec![],
            test_args: vec![],
            socket_dir: cfg!(unix).then(|| sockets.to_path_buf()),
        }
    }

    /// Stands in for `cargo test --no-run --message-format json`: one
    /// test binary, this one, whose `--list` the list step then takes.
    #[test]
    fn a_cargo_test_list() {
        let artifact = serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": "path+file:///x/apitest-cli#0.1.0",
            "manifest_path": concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            "target": { "name": "api", "kind": ["test"] },
            "profile": { "test": true },
            "executable": std::env::current_exe().unwrap(),
        });
        println!("{artifact}");
    }

    /// Stands in for `cargo nextest list --message-format json` under a
    /// profile whose `default-filter` leaves test `b` out.
    #[test]
    fn a_nextest_list() {
        let list = serde_json::json!({
            "rust-suites": { "p::api": {
                "package-name": "p",
                "binary-name": "api",
                "testcases": {
                    "a": { "filter-match": { "status": "matches" } },
                    "b": { "filter-match": { "status": "mismatch", "reason": "default-filter" } },
                },
            } },
        });
        println!("{list}");
    }

    /// Stands in for a test process of a `--cargo` run when started with
    /// `APITEST_EVENTS`, as `apitest::harness` would: runs suite `fake`
    /// (one passing, one failing test). Without the variable it does
    /// nothing.
    #[tokio::test]
    async fn a_test_process() {
        let suite = apitest::suite::Suite::new("fake")
            .test("ok", |_cx| async { Ok(()) })
            .test("bad", |_cx| async { anyhow::bail!("boom") });
        stand_in(suite).await;
    }

    /// As [`a_test_process`], with a test that waits a minute.
    #[tokio::test]
    async fn a_hanging_test_process() {
        let suite = apitest::suite::Suite::new("fake").test("hangs", |_cx| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        stand_in(suite).await;
    }

    /// As [`a_test_process`], with one passing test, then fails as a test
    /// binary would whose other harness setup failed: cargo fails, but no
    /// apitest test does.
    #[tokio::test]
    async fn a_passing_test_process_that_fails() {
        let connected = std::env::var_os("APITEST_EVENTS").is_some();
        let suite = apitest::suite::Suite::new("fake").test("ok", |_cx| async { Ok(()) });
        stand_in(suite).await;
        assert!(!connected, "the binary fails after its run");
    }

    /// If `APITEST_EVENTS` is set: connects there, sends the token line,
    /// then the events of a run of `suite` as ndjson.
    async fn stand_in(suite: apitest::suite::Suite) {
        use std::io::Write as _;

        let Ok(value) = std::env::var("APITEST_EVENTS") else {
            return;
        };
        let (addr, token) = value.rsplit_once('#').unwrap();
        let mut out: Box<dyn std::io::Write> = match addr.split_once(':').unwrap() {
            #[cfg(unix)]
            ("unix", path) => Box::new(std::os::unix::net::UnixStream::connect(path).unwrap()),
            (_, a) => Box::new(std::net::TcpStream::connect(a).unwrap()),
        };
        writeln!(out, "{token}").unwrap();

        let runner =
            crate::tui::driver::Runner::new(vec![suite], apitest::runner::RunConfig::default());
        let mut run = runner.start(Selection::All, None);
        while let Some(e) = run.rx.recv().await {
            let last = matches!(e, Event::RunFinished { .. });
            writeln!(out, "{}", serde_json::to_string(&e).unwrap()).unwrap();
            if last {
                break;
            }
        }
    }

    /// A listener that can't be bound when a run starts ends the run as
    /// failed, with the error in the logs of its `[cargo]::build` test,
    /// and records nothing; cargo doesn't start.
    #[tokio::test]
    async fn a_listener_that_fails_ends_the_run_as_failed() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = Cargo::new(false, vec![], vec![], vec![]);
        c.program = "no-such-cargo".into();
        c.socket_dir = Some(dir.path().join("missing"));
        let mut run = start(&c, &Selection::All);
        let mut events = vec![];
        while let Some(e) = run.rx.recv().await {
            events.push(e);
        }
        let done = run.task.await.unwrap();

        assert!(!done.cargo.unwrap().connected());
        assert!(events.iter().any(|e| matches!(e, Event::Log { line, .. }
            if line.starts_with("listening for the test processes failed"))));
        assert!(!events.iter().any(|e| matches!(e, Event::Log { line, .. }
            if line.contains("no-such-cargo"))));
        assert!(matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: apitest::events::RunOutcome::Failed,
                ..
            })
        ));
    }

    /// A headless run with [`TEST_PROCESS`] in cargo's place returns the
    /// merged events: the suite's report and a failed `RunFinished`.
    #[tokio::test]
    async fn a_headless_run_returns_the_merged_events() {
        let sockets = tempfile::tempdir().unwrap();
        let c = stand_in_cargo(TEST_PROCESS, CARGO_TEST_LIST, sockets.path());
        let (events, _) = run_headless(&c, &Cancel::default()).await;

        let suites: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::SuiteFinished { report, .. } => Some(report),
                _ => None,
            })
            .collect();
        assert_eq!(suites.len(), 1, "{events:?}");
        assert_eq!(suites[0].tests.len(), 2);
        assert!(matches!(
            events.last(),
            Some(Event::RunFinished {
                outcome: apitest::events::RunOutcome::Failed,
                ..
            })
        ));
    }

    /// A cancelled run of `sh -c script` in cargo's place, cancelled once
    /// the script wrote its test process's pid to the file `$2`; returns
    /// that pid and how long the run took.
    #[cfg(unix)]
    async fn cancel_sh(script: &str) -> (rustix::process::Pid, Duration) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid");
        let c = Cargo {
            program: "sh".into(),
            subcommand: vec!["-c".into(), script.into(), "sh".into()],
            list: vec![],
            targets: vec![file.display().to_string()],
            args: vec![],
            test_args: vec![],
            socket_dir: Some(dir.path().to_path_buf()),
        };
        // `-c script sh --test <file>`: the file is `$2`.
        let cancel = Cancel::default();
        let (c2, f2) = (cancel.clone(), file.clone());
        tokio::spawn(async move {
            while std::fs::read_to_string(&f2).map_or(true, |s| !s.ends_with('\n')) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            c2.cancel();
        });
        let started = Instant::now();
        run_headless(&c, &cancel).await;
        let pid = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        (
            rustix::process::Pid::from_raw(pid).unwrap(),
            started.elapsed(),
        )
    }

    /// Whether process `pid` is gone within a second: no such process,
    /// or a zombie (Linux) its new parent hasn't reaped yet.
    #[cfg(unix)]
    async fn gone(pid: rustix::process::Pid) -> bool {
        for _ in 0..50 {
            let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()));
            let zombie =
                stat.is_ok_and(|s| s.rsplit_once(") ").is_some_and(|(_, r)| r.starts_with('Z')));
            if zombie || rustix::process::test_kill_process(pid).is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// A test process that ignores `SIGINT` (a background job of `sh`)
    /// is killed at the deadline of a cancel, though cargo (`sleep`, in
    /// the shell's place) died of the interrupt at once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_test_process_that_outlives_cargo_is_killed() {
        // The job writes its own pid: `$!` is known at the fork, before the
        // job ignores `SIGINT`, so a cancel right then would kill it early.
        let (pid, took) =
            cancel_sh("sh -c 'echo $$ > \"$1\"; exec sleep 60' sh \"$2\" & exec sleep 61").await;
        assert!(took >= KILL_AFTER, "{took:?}");
        assert!(gone(pid).await);
    }

    /// A cargo and test process that both ignore `SIGINT` are killed
    /// together at the deadline of a cancel.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cargo_that_ignores_the_interrupt_is_killed_with_its_group() {
        let (pid, took) = cancel_sh("trap '' INT; sleep 60 & echo $! > \"$2\"; wait").await;
        assert!(took >= KILL_AFTER, "{took:?}");
        assert!(gone(pid).await);
    }

    /// A headless run whose cargo fails while every apitest test passed
    /// reports the failed `[cargo]::exit` test, so its reports go red.
    #[tokio::test]
    async fn a_headless_run_reports_a_failed_cargo() {
        let sockets = tempfile::tempdir().unwrap();
        let c = stand_in_cargo(FAILING_BINARY, CARGO_TEST_LIST, sockets.path());
        let (events, output) = run_headless(&c, &Cancel::default()).await;

        let cargo = events.iter().find_map(|e| match e {
            Event::SuiteFinished { report, .. } if report.suite == BUILD_SUITE => Some(report),
            _ => None,
        });
        let cargo = cargo.unwrap_or_else(|| panic!("{events:?}"));
        assert!(!cargo.passed());
        assert_eq!(cargo.tests[0].id, "[cargo]::exit");
        assert!(
            output
                .iter()
                .any(|l| l.contains("the binary fails after its run")),
            "{output:?}"
        );
        // libtest prints the panic among its failures, on stdout.
        assert!(
            events.iter().any(|e| matches!(e, Event::Log { scope, line }
                if scope == "[cargo]/exit" && line.contains("the binary fails after its run"))),
            "{events:?}"
        );
    }

    /// `cargo test --test api` with `--no-fail-fast` added.
    fn api() -> Cargo {
        Cargo::new(false, vec!["api".into()], vec![], vec![])
    }

    /// The arguments of each invocation.
    fn args(invocations: Vec<Invocation>) -> Vec<Vec<String>> {
        invocations.into_iter().map(|i| i.args).collect()
    }

    /// An invocation of `args` with `APITEST_SELECT` `select`.
    fn inv(args: &[&str], select: Option<&str>) -> Invocation {
        Invocation {
            args: args.iter().map(|a| (*a).to_string()).collect(),
            select: select.map(String::from),
        }
    }

    /// A full run is one invocation; a rerun of three ids too, without the
    /// test binaries' own arguments and without the test that shows a
    /// failed build: the ids go in `APITEST_SELECT` under `cargo test`,
    /// after `--exact` under nextest.
    #[test]
    fn a_rerun_is_one_invocation() {
        let mut c = api();
        c.test_args = vec!["--include-ignored".into()];
        let full = ["test", "--test", "api", "--no-fail-fast"];
        assert_eq!(
            c.invocations(&Selection::All),
            [inv(
                &[&full[..], &["--", "--include-ignored"]].concat(),
                None
            )]
        );

        let ids = ["s::a", "s::b", "s::c d", "[cargo]::build"].map(String::from);
        let exact = Selection::Exact(ids.into());
        assert_eq!(
            c.invocations(&exact),
            [inv(
                &[&full[..], &["--", "--exact", "s::a"]].concat(),
                Some("s::a\ns::b\ns::c d")
            )]
        );
        let nextest = Cargo::new(true, vec![], vec![], vec![]);
        assert_eq!(
            nextest.invocations(&exact),
            [inv(
                &[
                    "nextest",
                    "run",
                    "--no-fail-fast",
                    "--",
                    "--exact",
                    "s::a",
                    "s::b",
                    "s::c d"
                ],
                None
            )]
        );
        let build = Selection::Exact(["[cargo]::build".to_string()].into());
        assert_eq!(c.invocations(&build).len(), 1);
    }

    /// A huge rerun is split so no invocation passes more than
    /// [`SELECT_BYTES`] of ids.
    #[test]
    fn a_huge_rerun_is_split() {
        let ids: BTreeSet<String> = (0..1000)
            .map(|i| format!("suite::test_{i:04}_{}", "x".repeat(40)))
            .collect();
        for nextest in [false, true] {
            let c = Cargo::new(nextest, vec![], vec![], vec![]);
            let runs = c.invocations(&Selection::Exact(ids.clone()));
            assert!(runs.len() > 1);
            let mut seen = vec![];
            for run in runs {
                let passed: Vec<String> = match run.select {
                    Some(s) => s.lines().map(String::from).collect(),
                    None => run
                        .args
                        .into_iter()
                        .skip_while(|a| a != "--exact")
                        .skip(1)
                        .collect(),
                };
                assert!(passed.iter().map(|id| id.len() + 1).sum::<usize>() <= SELECT_BYTES);
                seen.extend(passed);
            }
            assert_eq!(seen, ids.iter().cloned().collect::<Vec<_>>());
        }
    }

    /// A fail-fast flag of the person's replaces `--no-fail-fast`.
    #[test]
    fn a_fail_fast_flag_is_kept() {
        let c = Cargo::new(true, vec![], vec!["--max-fail=3".into()], vec![]);
        assert_eq!(
            args(c.invocations(&Selection::All)),
            [["nextest", "run", "--max-fail=3"]]
        );
    }

    /// `cargo test` and `cargo nextest run` of whole targets are `All`;
    /// other arguments and reruns are `External`, with a partition picked
    /// out.
    #[test]
    fn selections_are_recorded_conservatively() {
        assert_eq!(api().recorded(&Selection::All), RecordedSelection::All);

        let exact = Selection::Exact(["s::a".to_string()].into());
        assert_eq!(
            api().recorded(&exact),
            RecordedSelection::External {
                filter: Some("--exact s::a".into()),
                partition: None
            }
        );

        let mut c = api();
        c.test_args = vec!["create".into()];
        assert!(matches!(
            c.recorded(&Selection::All),
            RecordedSelection::External { filter: Some(f), .. } if f == "create"
        ));

        let n = Cargo::new(
            true,
            vec![],
            vec!["--partition".into(), "count:1/2".into()],
            vec![],
        );
        assert_eq!(
            n.recorded(&Selection::All),
            RecordedSelection::External {
                filter: Some("--partition count:1/2".into()),
                partition: Some("count:1/2".into())
            }
        );
        let n = Cargo::new(true, vec![], vec![], vec![]);
        assert_eq!(n.recorded(&Selection::All), RecordedSelection::All);
        let tool = Cargo::new(
            true,
            vec![],
            vec!["--tool-config-file=t.toml".into()],
            vec![],
        );
        assert!(matches!(
            tool.recorded(&Selection::All),
            RecordedSelection::External { filter: Some(f), .. } if f == "--tool-config-file=t.toml"
        ));
    }

    /// Build and scope flags, with their values in either form, keep a
    /// run `All`; the build flags go into the fingerprint as what they
    /// resolve to, and both into the list step.
    #[test]
    fn build_flags_go_into_the_fingerprint() {
        let args = "-p x --manifest-path=m/Cargo.toml --features a --release --target t";
        let c = Cargo::new(
            false,
            vec!["api".into()],
            args.split(' ').map(String::from).collect(),
            vec![],
        );
        assert_eq!(c.recorded(&Selection::All), RecordedSelection::All);
        let inputs = |c: &Cargo| -> Vec<String> {
            c.fingerprint_inputs()
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect()
        };
        assert_eq!(
            inputs(&c),
            [
                "cargo.profile=release",
                "cargo.target=t",
                "cargo.features=a"
            ]
        );
        assert_eq!(
            c.list_args().join(" "),
            "test --no-run --message-format json --test api -p x --manifest-path m/Cargo.toml \
             --features a --release --target t"
        );

        let n = Cargo::new(
            true,
            vec![],
            ["--cargo-profile", "bench", "--profile", "ci"]
                .map(String::from)
                .to_vec(),
            vec![],
        );
        assert_eq!(n.recorded(&Selection::All), RecordedSelection::All);
        let got = inputs(&n);
        assert_eq!(got[0], "cargo.profile=bench");
        assert!(got.contains(&"nextest.profile=ci".to_string()), "{got:?}");
    }

    /// The package of a cargo package id, in both its forms.
    #[test]
    fn package_ids_name_their_package() {
        assert_eq!(package_name("path+file:///w/crates/api#0.1.0"), "api");
        assert_eq!(package_name("path+file:///w/crates/x#api@0.1.0"), "api");
        assert_eq!(
            package_name("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0"),
            "serde"
        );
    }

    /// The list step takes nextest's list, and a profile whose
    /// `default-filter` leaves a test out makes the run `External`.
    #[tokio::test]
    async fn a_nextest_default_filter_makes_the_run_external() {
        let sockets = tempfile::tempdir().unwrap();
        let c = stand_in_cargo(TEST_PROCESS, NEXTEST_LIST, sockets.path());
        let mut run = start(&c, &Selection::All);
        while run.rx.recv().await.is_some() {}
        let record = run.task.await.unwrap().cargo.unwrap();

        assert_eq!(
            record.compiled(),
            Some(&BTreeSet::from([
                "p::api::a".to_string(),
                "p::api::b".into()
            ]))
        );
        assert_eq!(
            record.selection,
            RecordedSelection::External {
                filter: Some("default-filter of the nextest profile".into()),
                partition: None
            }
        );
    }

    /// Under `cargo test`, the list step lists each test binary cargo
    /// built, its tests prefixed with package and target.
    #[tokio::test]
    async fn the_list_step_lists_each_test_binary() {
        let listed = list(
            &std::env::current_exe().unwrap().into(),
            &stand_in_cargo(TEST_PROCESS, CARGO_TEST_LIST, Path::new("/")).list,
            &Output::default(),
            &Cancel::default(),
        )
        .await
        .unwrap()
        .unwrap();

        assert_eq!(listed.targets, ["apitest-cli::api"]);
        let own = format!("apitest-cli::api::{CARGO_TEST_LIST}");
        assert!(listed.tests.contains(&own), "{:?}", listed.tests);
        assert!(!listed.filtered);
    }

    /// A list step that fails ends the run as a failed build, with the
    /// failure in its output, and runs nothing.
    #[tokio::test]
    async fn a_failed_list_step_runs_nothing() {
        let sockets = tempfile::tempdir().unwrap();
        let mut c = stand_in_cargo(TEST_PROCESS, CARGO_TEST_LIST, sockets.path());
        c.list = vec!["--no-such-flag".into()];
        let mut run = start(&c, &Selection::All);
        let mut events = vec![];
        while let Some(e) = run.rx.recv().await {
            events.push(e);
        }
        let record = run.task.await.unwrap().cargo.unwrap();

        assert!(!record.connected() && record.compiled().is_none());
        assert!(
            events.iter().any(|e| matches!(e, Event::Log { line, .. }
            if line.starts_with("listing the tests failed"))),
            "{events:?}"
        );
    }

    /// A run's record holds a fingerprint of each rustflags variable, not
    /// its value; equal flags still give equal fingerprints, and different
    /// flags different ones.
    #[test]
    fn rustflags_are_recorded_as_fingerprints() {
        let env = |v: &str| rustflags_env([("RUSTFLAGS".to_string(), v.to_string())].into_iter());
        let flags = r#"--cfg secret="x""#;
        let record = Record {
            facts: Facts::default(),
            selection: RecordedSelection::All,
            listed: None,
            build_profile: "dev".into(),
            target: None,
            rustflags_env: env(flags),
        };
        let passed = apitest::events::RunOutcome::Passed;
        let file = record.apply(crate::tui::history::tests::run_file(passed));
        let json = serde_json::to_string(&file).unwrap();
        assert!(json.contains("\"RUSTFLAGS\""), "{json}");
        assert!(!json.contains("secret"), "{json}");
        assert_eq!(env(flags), env(flags));
        assert_ne!(env(flags), env("--cfg other"));
    }

    /// The rustflags variables cargo reads, and no others.
    #[test]
    fn rustflags_variables_are_picked_out() {
        let vars = [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "RUSTDOCFLAGS",
            "PATH",
        ];
        let got = rustflags_env(vars.iter().map(|k| ((*k).to_string(), "v".to_string())));
        let mut kept = vars[..3].to_vec();
        kept.sort_unstable();
        assert_eq!(got.keys().map(String::as_str).collect::<Vec<_>>(), kept);
    }
}
