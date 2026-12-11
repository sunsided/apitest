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
//! The run ends when cargo exits and every connection closed, or 2 s
//! after cargo exited; then the merge sends the combined suites and
//! `RunFinished`, and the run task hands back what the run's file records
//! besides ([`Record`]). [`run_headless`] runs the same without the UI,
//! for `cargo apitest run`.

mod listen;
mod merge;

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};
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

/// How long cargo gets after the interrupt of a cancel before it is killed.
const KILL_AFTER: Duration = Duration::from_secs(5);

/// The last lines of cargo's output that are kept, for a failed build.
const OUTPUT_LINES: usize = 500;

/// The flags that say how cargo or nextest handles a failure; without one,
/// the run passes `--no-fail-fast`, so a failure doesn't hide the tests
/// after it.
const FAIL_FAST: [&str; 3] = ["--no-fail-fast", "--fail-fast", "--max-fail"];

/// What `apitest tui --cargo` runs: the cargo command, without the
/// selection a rerun adds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cargo {
    /// The program, `$CARGO` or else `cargo`.
    pub program: OsString,
    /// `test`, or `nextest run`.
    pub subcommand: Vec<String>,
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
        let subcommand = if nextest {
            vec!["nextest", "run"]
        } else {
            vec!["test"]
        };
        if !args
            .iter()
            .any(|a| FAIL_FAST.iter().any(|f| a.starts_with(f)))
        {
            args.push("--no-fail-fast".into());
        }

        Self {
            program: std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()),
            subcommand: subcommand.into_iter().map(String::from).collect(),
            targets,
            args,
            test_args,
            socket_dir: None,
        }
    }

    /// The arguments of each cargo invocation that runs `select`, one
    /// after the other: one for every test, or one per test id with
    /// `--exact <id>`, since a test binary takes a single filter. A
    /// rerun leaves out [`Cargo::test_args`].
    pub(crate) fn invocations(&self, select: &Selection) -> Vec<Vec<String>> {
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
        let with = |tail: Vec<String>| {
            let mut args = base.clone();
            if !tail.is_empty() {
                args.push("--".into());
                args.extend(tail);
            }
            args
        };
        match select {
            Selection::Exact(ids) if !real(ids).is_empty() => real(ids)
                .into_iter()
                .map(|id| with(vec!["--exact".into(), id]))
                .collect(),
            Selection::Matching(names) if !names.is_empty() => {
                names.iter().map(|n| with(vec![n.clone()])).collect()
            }
            _ => vec![with(self.test_args.clone())],
        }
    }

    /// How a run of `select` is recorded: `All` only for `cargo test` of
    /// whole targets without other arguments; `External` with the
    /// narrowing arguments otherwise.
    ///
    /// shortcut: nextest's profile may filter on its own (`default-filter`)
    /// and is not read, so every nextest run is `External`; read the
    /// profile to record `All` there too.
    pub(crate) fn recorded(&self, select: &Selection) -> RecordedSelection {
        let user: Vec<&String> = self
            .args
            .iter()
            .filter(|a| *a != "--no-fail-fast")
            .chain(&self.test_args)
            .collect();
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
            _ if self.subcommand.iter().any(|s| s == "nextest") => None,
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

/// What a merged run's file records besides its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    /// The merge's findings.
    facts: Facts,
    /// The run's selection, as cargo ran it.
    selection: RecordedSelection,
}

impl Record {
    /// Whether a test process connected; without one nothing ran.
    pub(crate) fn connected(&self) -> bool {
        self.facts.connected
    }

    /// `file`, built from the merged events, as a `--cargo` run: its mode,
    /// selection, fingerprints, hosts and whether its drops are exact.
    pub(crate) fn apply(self, mut file: RunFile) -> RunFile {
        let f = self.facts;
        file.mode = Mode::Cargo;
        file.selection = self.selection;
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
    let selection = cargo.recorded(select);
    let (program, invocations) = (cargo.program.clone(), cargo.invocations(select));
    let (socket_dir, c) = (cargo.socket_dir.clone(), cancel.clone());
    let task = tokio::spawn(async move {
        let (facts, _) = follow(&program, invocations, socket_dir, &c, &tx).await;
        Done {
            cargo: Some(Record { facts, selection }),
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
    let socket_dir = cargo.socket_dir.clone();
    let (_, output) = follow(&cargo.program, invocations, socket_dir, cancel, &tx).await;
    drop(tx);
    let mut events = vec![];
    while let Some(e) = rx.recv().await {
        events.push(e);
    }

    (events, output)
}

/// What a connection's reader sends: an event, or `None` once it closed.
type Msg = (usize, Option<Event>);

/// The run itself: listens, runs `invocations` of `program` one after the
/// other until one is cancelled, sends the merged events to `tx`, and
/// returns what the run's file records besides and the last lines of
/// output.
async fn follow(
    program: &OsString,
    invocations: Vec<Vec<String>>,
    socket_dir: Option<PathBuf>,
    cancel: &Cancel,
    tx: &mpsc::UnboundedSender<Event>,
) -> (Facts, Vec<String>) {
    let started = Instant::now();
    let output = Output::default();
    let listener = match Listener::bind(socket_dir) {
        Ok(l) => Some(l),
        Err(e) => {
            output.push(format!("listening for the test processes failed: {e:#}"));
            None
        }
    };
    let mut run = Following {
        merge: Merge::default(),
        open: HashSet::new(),
        next: 0,
        readers: JoinSet::new(),
        msgs: mpsc::unbounded_channel(),
        cancelled: false,
        tx,
    };
    let mut failed = listener.is_none();
    if let Some(listener) = &listener {
        for args in invocations {
            run.cancelled |= cancel.is_cancelled();
            if run.cancelled {
                break;
            }

            match run
                .invocation(listener, program, &args, &output, cancel)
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
    (facts, lines)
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

impl Following<'_> {
    /// Runs `program` with `args` until it exits, taking connections and
    /// their events meanwhile; a cancel interrupts it, and kills it if it
    /// is still running [`KILL_AFTER`] later.
    async fn invocation(
        &mut self,
        listener: &Listener,
        program: &OsString,
        args: &[String],
        output: &Output,
        cancel: &Cancel,
    ) -> std::io::Result<ExitStatus> {
        let mut child = spawn(program, args, listener, output)?;
        let mut kill_at: Option<Instant> = None;
        loop {
            tokio::select! {
                status = child.wait() => return status,
                conn = listener.accept() => self.accepted(conn, listener),
                Some((conn, event)) = self.msgs.1.recv() => self.on_msg(conn, event),
                () = cancel.cancelled(), if !self.cancelled => {
                    self.cancelled = true;
                    interrupt(&mut child);
                    kill_at = Some(Instant::now() + KILL_AFTER);
                }
                () = tokio::time::sleep_until(kill_at.unwrap_or_else(Instant::now)), if kill_at.is_some() => {
                    let _ = child.start_kill();
                    kill_at = None;
                }
            }
        }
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

/// Spawns `program` with `args`, `APITEST_EVENTS` pointing to `listener`,
/// no colours and no terminal input; its output lines go to `output`. On
/// Unix it gets a process group of its own, so a cancel interrupts it and
/// its test processes together.
fn spawn(
    program: &OsString,
    args: &[String],
    listener: &Listener,
    output: &Output,
) -> std::io::Result<Child> {
    let value = listener.value().map_err(std::io::Error::other)?;
    let mut cmd = Command::new(program);
    cmd.args(args)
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

/// Interrupts `child`: on Unix its process group gets `SIGINT`, as from a
/// terminal's Ctrl-C; elsewhere it is killed.
fn interrupt(child: &mut Child) {
    #[cfg(unix)]
    {
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw);
        if let Some(g) = group
            && rustix::process::kill_process_group(g, rustix::process::Signal::INT).is_ok()
        {
            return;
        }
    }

    let _ = child.start_kill();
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
        let c = Cargo {
            program: std::env::current_exe().unwrap().into(),
            subcommand: vec![],
            targets: vec![],
            args: vec![TEST_PROCESS.into(), "--exact".into()],
            test_args: vec![],
            socket_dir: cfg!(unix).then(|| sockets.path().to_path_buf()),
        };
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

    /// `cargo test --test api` with `--no-fail-fast` added.
    fn api() -> Cargo {
        Cargo::new(false, vec!["api".into()], vec![], vec![])
    }

    /// A full run is one invocation; a rerun one per id with `--exact`,
    /// without the test binaries' own arguments and without the test that
    /// shows a failed build.
    #[test]
    fn reruns_pass_exact_ids() {
        let mut c = api();
        c.test_args = vec!["--include-ignored".into()];
        assert_eq!(
            c.invocations(&Selection::All),
            [[
                "test",
                "--test",
                "api",
                "--no-fail-fast",
                "--",
                "--include-ignored"
            ]]
        );

        let ids = ["s::a".to_string(), "s::b".into(), "[cargo]::build".into()];
        let exact = Selection::Exact(ids.into());
        assert_eq!(
            c.invocations(&exact),
            [
                [
                    "test",
                    "--test",
                    "api",
                    "--no-fail-fast",
                    "--",
                    "--exact",
                    "s::a"
                ],
                [
                    "test",
                    "--test",
                    "api",
                    "--no-fail-fast",
                    "--",
                    "--exact",
                    "s::b"
                ],
            ]
        );
        let build = Selection::Exact(["[cargo]::build".to_string()].into());
        assert_eq!(c.invocations(&build).len(), 1);
    }

    /// A fail-fast flag of the person's replaces `--no-fail-fast`.
    #[test]
    fn a_fail_fast_flag_is_kept() {
        let c = Cargo::new(true, vec![], vec!["--max-fail=3".into()], vec![]);
        assert_eq!(
            c.invocations(&Selection::All),
            [["nextest", "run", "--max-fail=3"]]
        );
    }

    /// Only `cargo test` of whole targets is `All`; arguments, reruns and
    /// nextest are `External`, with a partition picked out.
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
        assert_eq!(
            n.recorded(&Selection::All),
            RecordedSelection::External {
                filter: None,
                partition: None
            }
        );
    }
}
