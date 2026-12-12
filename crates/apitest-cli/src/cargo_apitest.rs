//! `cargo apitest`: the Rust suites of a crate (`apitest::harness` test
//! targets) in the TUI, as `apitest tui --cargo` runs them, or headless
//! with `run`, printed and reported as `apitest run` does.
//!
//! Cargo runs a subcommand `cargo-apitest` as `cargo-apitest apitest
//! <args>`; the leading `apitest` is dropped, so the binary also works
//! when called directly.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use clap::{ColorChoice, Parser, Subcommand};

use crate::tui::cargo::{BUILD_SUITE, Cargo};
use apitest::Cancel;
use apitest::SuiteReport;
use apitest::events::{Event, RunOutcome};

use crate::tui::{CargoUi, History, run_cargo};
use crate::{ReportArgs, cancel_on_ctrl_c, execute, print_summary, use_color, write_reports};

/// The command line of `cargo apitest`.
#[derive(Parser)]
#[command(
    name = "cargo-apitest",
    bin_name = "cargo apitest",
    version,
    about = "Run a crate's apitest Rust suites under cargo: in the TUI, or headless with `run`",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// What to do; the TUI without one.
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// The TUI's arguments, when no subcommand is given.
    #[command(flatten)]
    tui: TuiArgs,
}

/// Subcommands of `cargo apitest`.
#[derive(Subcommand)]
enum Cmd {
    /// Run the suites in the full-screen UI (the default), as `apitest tui --cargo`.
    Tui(TuiArgs),
    /// Run the suites without the UI, print their results and a summary, and
    /// write reports.
    Run(RunArgs),
}

/// Arguments of `cargo apitest tui`.
#[derive(clap::Args)]
struct TuiArgs {
    /// What cargo runs.
    #[command(flatten)]
    select: Select,
    /// The filter and the test binaries' arguments.
    #[command(flatten)]
    tests: TestArgs,
    /// Where runs are kept.
    #[command(flatten)]
    history: History,
    /// Start in watch mode: rerun when a `.rs` file or `Cargo.toml` changes.
    #[arg(long)]
    watch: bool,
    /// Leave the mouse to the terminal.
    #[arg(long)]
    no_mouse: bool,
}

/// Arguments of `cargo apitest run`.
#[derive(clap::Args)]
struct RunArgs {
    /// What cargo runs.
    #[command(flatten)]
    select: Select,
    /// The filter and the test binaries' arguments.
    #[command(flatten)]
    tests: TestArgs,
    /// Report files to write.
    #[command(flatten)]
    reports: ReportArgs,
}

/// Cargo's selection, passed through to `cargo test` or `cargo nextest
/// run`; shared by `cargo apitest` and `apitest tui --cargo`.
#[derive(clap::Args, Clone)]
pub(crate) struct Select {
    /// Package to test (repeatable).
    #[arg(short = 'p', long = "package", value_name = "SPEC")]
    packages: Vec<String>,
    /// Test target to run (repeatable).
    #[arg(long = "test", value_name = "NAME")]
    targets: Vec<String>,
    /// Features to activate (repeatable).
    #[arg(short = 'F', long)]
    features: Vec<String>,
    /// Activate all features.
    #[arg(long)]
    all_features: bool,
    /// Build in release mode.
    #[arg(long)]
    release: bool,
    /// Path to Cargo.toml. Its directory is the root watch mode watches and
    /// the runs are kept under.
    #[arg(long, value_name = "PATH")]
    manifest_path: Option<String>,
    /// Run under `cargo nextest run` instead of `cargo test`.
    #[arg(long)]
    nextest: bool,
    /// On Unix: the directory the event socket's private directory goes in.
    /// Default: `$XDG_RUNTIME_DIR`, else `$TMPDIR`, else /tmp.
    #[arg(long, value_name = "DIR")]
    socket_dir: Option<PathBuf>,
}

/// The ids of [`Select`]'s arguments, for `apitest tui` to require
/// `--cargo` with them.
pub(crate) const SELECT_IDS: [&str; 8] = [
    "packages",
    "targets",
    "features",
    "all_features",
    "release",
    "manifest_path",
    "nextest",
    "socket_dir",
];

impl Select {
    /// The cargo command: the flags, then `extra`, go to cargo, and
    /// `test_args` to the test binaries.
    pub(crate) fn cargo(&self, extra: Vec<String>, test_args: Vec<String>) -> Cargo {
        let mut args = vec![];
        for p in &self.packages {
            args.extend(["--package".to_string(), p.clone()]);
        }
        for f in &self.features {
            args.extend(["--features".to_string(), f.clone()]);
        }
        if self.all_features {
            args.push("--all-features".into());
        }
        if self.release {
            args.push("--release".into());
        }
        if let Some(m) = &self.manifest_path {
            args.extend(["--manifest-path".to_string(), m.clone()]);
        }
        args.extend(extra);

        let mut cargo = Cargo::new(self.nextest, self.targets.clone(), args, test_args);
        cargo.socket_dir.clone_from(&self.socket_dir);
        cargo
    }
}

/// The test binaries' arguments of `cargo apitest`, as `cargo test` takes
/// them.
#[derive(clap::Args)]
struct TestArgs {
    /// Only run tests whose id contains this.
    filter: Option<String>,
    /// Arguments for the test binaries, after `--`.
    #[arg(last = true, value_name = "TEST ARGS")]
    test_args: Vec<String>,
}

impl TestArgs {
    /// The filter, then the arguments after `--`.
    fn args(&self) -> Vec<String> {
        self.filter.iter().chain(&self.test_args).cloned().collect()
    }
}

/// `args` without the `apitest` cargo puts after the program name.
fn strip(mut args: Vec<OsString>) -> Vec<OsString> {
    if args.get(1).is_some_and(|a| a == "apitest") {
        args.remove(1);
    }

    args
}

/// Parses the command line of `cargo-apitest`, runs it and maps the
/// outcome to the exit codes of `apitest`.
///
/// # Panics
///
/// Panics when the tokio runtime cannot be built.
pub fn main() -> ExitCode {
    let cli = Cli::parse_from(strip(std::env::args_os().collect()));
    execute(ColorChoice::Auto, |_| async move {
        match cli.cmd {
            Some(Cmd::Run(args)) => run(args).await,
            Some(Cmd::Tui(args)) => tui(args).await,
            None => tui(cli.tui).await,
        }
    })
}

impl TuiArgs {
    /// The cargo command and the UI's setup.
    ///
    /// # Errors
    ///
    /// Fails without a current directory to fall back on.
    fn ui(&self) -> Result<(Cargo, CargoUi)> {
        let cargo = self.select.cargo(vec![], self.tests.args());
        let ui = CargoUi::new(&cargo, &self.history, self.watch, !self.no_mouse)?;
        Ok((cargo, ui))
    }
}

/// `cargo apitest [tui]`: the UI of `apitest tui --cargo`.
///
/// # Errors
///
/// Fails without a terminal or under a coding agent, pointing to `run`,
/// and as [`run_cargo`] fails.
async fn tui(args: TuiArgs) -> Result<bool> {
    let (cargo, ui) = args.ui()?;
    crate::tui::preflight().context("`cargo apitest run` runs the suites without the TUI")?;
    run_cargo(cargo, ui).await
}

/// `cargo apitest run`: runs cargo, merges the events of its test
/// processes, prints each suite and the summary as `apitest run` does, and
/// writes the reports. `Ok(false)` when a test failed, a test process
/// crashed, cargo failed or the run was cancelled.
///
/// # Errors
///
/// Fails when the listener can't be bound, when the run failed before a
/// test process connected (a build error, or a listener that failed after
/// [`check_listener`](crate::tui::cargo::check_listener) passed; the
/// output, which says which, goes to stderr), and when none connected:
/// then nothing ran.
async fn run(args: RunArgs) -> Result<bool> {
    let cargo = args.select.cargo(vec![], args.tests.args());
    crate::tui::cargo::check_listener(cargo.socket_dir.clone())?;
    let cancel = Cancel::default();
    // A second Ctrl-C exits at once: its test processes must not outlive it.
    cancel_on_ctrl_c(cancel.clone(), crate::tui::cargo::kill_running);
    let color = use_color(ColorChoice::Auto, &std::io::stdout());

    eprintln!("running cargo {}", cargo.subcommand.join(" "));
    let started = Instant::now();
    let (events, output) = crate::tui::cargo::run_headless(&cargo, &cancel).await;
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let print_output = || output.iter().for_each(|l| eprintln!("{l}"));

    let mut reports: Vec<SuiteReport> = vec![];
    let mut outcome = None;
    for e in events {
        match e {
            Event::SuiteFinished { report, .. } => reports.push(report),
            Event::RunFinished { outcome: o, .. } => outcome = Some(o),
            _ => {}
        }
    }

    let Some(outcome) = outcome else {
        if cancel.is_cancelled() {
            return Ok(false);
        }

        bail!(
            "no test process reported to apitest: cargo ran no apitest Rust suite (a `harness = false` test target whose main calls `apitest::harness::main`)"
        );
    };
    if reports.is_empty() && outcome != RunOutcome::Passed && !cancel.is_cancelled() {
        print_output();
        bail!(
            "the run failed before a test process reported to apitest; the output above says why"
        );
    }

    for r in &reports {
        print!("{}", r.render_terminal(color));
    }
    print_summary(&reports, wall_ms, false, color);
    let passed = reports.iter().all(SuiteReport::passed);
    match &outcome {
        RunOutcome::Crashed { message } => eprintln!("{message}"),
        // The merge adds a failed `[cargo]::exit` test then.
        RunOutcome::Failed
            if reports
                .iter()
                .any(|r| r.suite == BUILD_SUITE && r.tests.iter().any(|t| t.name == "exit")) =>
        {
            print_output();
            eprintln!(
                "cargo failed although no apitest test did: a test binary whose setup failed (it never reports to apitest), or a test target that doesn't report to apitest, may have failed (its output is above); --test runs only the targets named"
            );
        }
        _ => {}
    }

    write_reports(&reports, wall_ms, args.reports, None)?;
    Ok(outcome == RunOutcome::Passed && passed)
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::{Cli, Cmd, strip};

    /// The cargo command of a `cargo apitest run` command line, as cargo
    /// passes it.
    fn cargo(args: &[&str]) -> crate::tui::cargo::Cargo {
        let line = ["cargo-apitest", "apitest", "run"].iter().chain(args);
        let line = strip(line.map(Into::into).collect());
        match Cli::try_parse_from(line).map(|cli| cli.cmd) {
            Ok(Some(Cmd::Run(args))) => args.select.cargo(vec![], args.tests.args()),
            Ok(_) => panic!("not a run command"),
            Err(e) => panic!("{e}"),
        }
    }

    /// Cargo's selection goes to cargo; the filter and the arguments after
    /// `--` go to the test binaries.
    #[test]
    fn the_selection_is_passed_through() {
        let c = cargo(&[
            "-p",
            "app",
            "--package",
            "lib",
            "--test",
            "api",
            "--features",
            "a,b",
            "-F",
            "c",
            "--all-features",
            "--release",
            "--manifest-path",
            "x/Cargo.toml",
            "create",
            "--",
            "--include-ignored",
        ]);
        assert_eq!(c.subcommand, ["test"]);
        assert_eq!(c.targets, ["api"]);
        assert_eq!(
            c.args,
            [
                "--package",
                "app",
                "--package",
                "lib",
                "--features",
                "a,b",
                "--features",
                "c",
                "--all-features",
                "--release",
                "--manifest-path",
                "x/Cargo.toml",
                "--no-fail-fast"
            ]
        );
        assert_eq!(c.test_args, ["create", "--include-ignored"]);

        let c = cargo(&["--nextest", "--socket-dir", "/s"]);
        assert_eq!(c.subcommand, ["nextest", "run"]);
        assert_eq!(c.socket_dir.as_deref(), Some(std::path::Path::new("/s")));
    }

    /// Without a subcommand, or called without cargo's `apitest`, the
    /// flags still parse: `tui` is the default.
    #[test]
    fn tui_is_the_default() {
        let line = strip(
            ["cargo-apitest", "--test", "api", "--watch"]
                .map(Into::into)
                .into(),
        );
        let cli = Cli::try_parse_from(line).unwrap();
        assert!(cli.cmd.is_none());
        assert_eq!(cli.tui.select.targets, ["api"]);
        assert!(cli.tui.watch);
    }

    /// `--manifest-path` sets the root and the default history location;
    /// `--history-dir` and `--no-history` win.
    #[test]
    fn the_manifest_path_sets_root_and_history() {
        use std::path::Path;

        let ui = |args: &[&str]| {
            let line = ["cargo-apitest", "apitest"].iter().chain(args);
            let cli = Cli::try_parse_from(strip(line.map(Into::into).collect())).unwrap();
            cli.tui.ui().unwrap().1
        };
        let u = ui(&["--manifest-path", "x/Cargo.toml", "filter"]);
        assert_eq!(u.root, Path::new("x"));
        assert_eq!(u.history.as_deref(), Some(Path::new("x/.apitest/runs")));

        let u = ui(&["--manifest-path", "x/Cargo.toml", "--history-dir", "h"]);
        assert_eq!(u.root, Path::new("x"));
        assert_eq!(u.history.as_deref(), Some(Path::new("h")));

        assert_eq!(ui(&["--no-history"]).history, None);
        assert!(
            Cli::try_parse_from(["cargo-apitest", "--no-history", "--history-dir", "h"]).is_err()
        );
    }
}
