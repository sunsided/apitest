//! `cargo apitest`: the real `cargo-apitest` binary, with a script in
//! cargo's place that runs this test binary's [`a_test_process`] as the
//! test process, and with real cargo for `--help`.

#![cfg(feature = "tui")]

use std::path::{Path, PathBuf};
use std::process::Output;

/// A temporary directory, removed when the test ends.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A fresh temporary directory for test `name`.
fn dir(name: &str) -> Dir {
    let dir = std::env::temp_dir().join(format!("apitest-cargo-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Dir(dir)
}

/// The process's stdout and stderr as text.
fn text(o: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// Runs `cargo-apitest <args>` in `dir` with `cargo` as `$CARGO`, without
/// colours.
fn cargo_apitest(dir: &Path, cargo: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_cargo-apitest"))
        .current_dir(dir)
        .args(args)
        .env("CARGO", cargo)
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// Stands in for a test process when started with `APITEST_EVENTS`, as
/// `apitest::harness` would: connects, sends the token, then the events
/// of a run of suite `fake` (one passing, one failing test; with
/// `STAND_IN_PASSES` set only the passing one). Without the variable it
/// does nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_test_process() {
    use apitest::events::{EventSink, observe_run, write_ndjson};
    use apitest::runner::{RunConfig, RunFixtures, run_suite_in};
    use std::io::Write as _;

    let Ok(value) = std::env::var("APITEST_EVENTS") else {
        return;
    };
    let (addr, token) = value.rsplit_once('#').unwrap();
    let path = addr.strip_prefix("unix:").unwrap();
    let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
    writeln!(stream, "{token}").unwrap();

    let (sink, rx) = EventSink::new();
    let writer = std::thread::spawn(move || write_ndjson(rx, stream));
    let cfg = RunConfig {
        events: Some(sink),
        ..RunConfig::default()
    };
    let mut suite = apitest::suite::Suite::new("fake").test("ok", |_cx| async { Ok(()) });
    if std::env::var_os("STAND_IN_PASSES").is_none() {
        suite = suite.test("bad", |_cx| async { anyhow::bail!("boom") });
    }
    let suites = vec![suite];
    let (owned, c) = (suites.clone(), cfg.clone());
    observe_run(&suites, &cfg, async move {
        let r = run_suite_in(&owned[0], &c, &RunFixtures::none()).await;
        let passed = r.passed();
        (r, passed)
    })
    .await;
    drop(cfg);
    writer.join().unwrap().unwrap();
}

/// A script in cargo's place in `dir`: it writes its arguments to
/// `dir/args`, one per line, then runs `body`.
#[cfg(unix)]
fn fake_cargo(dir: &Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let path = dir.join("cargo");
    let args = dir.join("args");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n{body}\n",
        args.display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// [`fake_cargo`] that runs [`a_test_process`].
#[cfg(unix)]
fn standing_in(dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    fake_cargo(
        dir,
        &format!("exec '{}' a_test_process --exact", exe.display()),
    )
}

/// The arguments the [`fake_cargo`] in `dir` got.
#[cfg(unix)]
fn args_of(dir: &Path) -> Vec<String> {
    let args = std::fs::read_to_string(dir.join("args")).unwrap();
    args.lines().map(String::from).collect()
}

/// `cargo apitest run` end to end: cargo gets the selection, the test
/// process's events become the printed suite and summary and the JSON
/// report, and the failed test makes the exit code 1.
#[cfg(unix)]
#[test]
fn run_reports_the_events_of_the_test_processes() {
    let d = dir("run");
    let cargo = standing_in(&d.0);
    let json = d.0.join("out/report.json");
    let o = cargo_apitest(
        &d.0,
        &cargo,
        &[
            "apitest",
            "run",
            "-p",
            "app",
            "--test",
            "api",
            "--features",
            "f",
            "--all-features",
            "--release",
            "--manifest-path",
            "m/Cargo.toml",
            "--json",
            json.to_str().unwrap(),
            "create",
            "--",
            "--include-ignored",
        ],
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}");

    assert_eq!(
        args_of(&d.0),
        [
            "test",
            "--test",
            "api",
            "--package",
            "app",
            "--features",
            "f",
            "--all-features",
            "--release",
            "--manifest-path",
            "m/Cargo.toml",
            "--no-fail-fast",
            "--",
            "create",
            "--include-ignored"
        ]
    );

    assert!(out.contains("suite fake"), "{out}");
    assert!(
        out.contains("Summary: 2 tests (1 passed, 1 failed"),
        "{out}"
    );
    assert_the_report(&json);
}

/// The JSON report at `path` holds suite `fake` of [`a_test_process`]: `ok`
/// passed, `bad` failed.
#[cfg(unix)]
fn assert_the_report(path: &Path) {
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(report[0]["suite"], "fake", "{report}");
    let tests = report[0]["tests"].as_array().unwrap();
    let names: Vec<&str> = tests.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["ok", "bad"]);
    assert_eq!(tests[0]["outcome"]["status"], "passed", "{report}");
    assert_eq!(tests[1]["outcome"]["status"], "failed", "{report}");
}

/// `--nextest` runs `cargo nextest run`.
#[cfg(unix)]
#[test]
fn nextest_runs_cargo_nextest() {
    let d = dir("nextest");
    let cargo = standing_in(&d.0);
    let o = cargo_apitest(&d.0, &cargo, &["apitest", "run", "--nextest"]);
    assert_eq!(o.status.code(), Some(1), "{:?}", text(&o));
    assert_eq!(args_of(&d.0), ["nextest", "run", "--no-fail-fast"]);
}

/// Cargo failing while every apitest test passed (say a unit test of the
/// crate failed) fails the run with exit code 1, shows cargo's output, and
/// fails the test `[cargo]::exit` in the reports.
#[cfg(unix)]
#[test]
fn cargo_failing_after_passing_suites_shows_its_output() {
    let d = dir("unit");
    let exe = std::env::current_exe().unwrap();
    let body = format!(
        "STAND_IN_PASSES=1 '{}' a_test_process --exact >/dev/null\necho 'unit test boom'\nexit 101",
        exe.display()
    );
    let cargo = fake_cargo(&d.0, &body);
    let json = d.0.join("report.json");
    let o = cargo_apitest(
        &d.0,
        &cargo,
        &["apitest", "run", "--json", json.to_str().unwrap()],
    );
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(1), "{out}\n{err}");
    assert!(
        out.contains("Summary: 2 tests (1 passed, 1 failed"),
        "{out}"
    );
    assert!(err.contains("unit test boom"), "{err}");
    assert!(err.contains("no apitest test did"), "{err}");
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    let exit = &report[1]["tests"][0];
    assert_eq!(report[1]["suite"], "[cargo]", "{report}");
    assert_eq!(exit["id"], "[cargo]::exit", "{report}");
    assert_eq!(exit["outcome"]["status"], "failed", "{report}");
}

/// A build that fails before a test process connects exits 2 with cargo's
/// output; a cargo run without an apitest test process too, with a hint.
#[cfg(unix)]
#[test]
fn a_run_without_a_test_process_fails_with_exit_code_2() {
    let d = dir("none");
    let run = ["apitest", "run"];

    let cargo = fake_cargo(&d.0, "echo 'error[E0425]: no foo here' >&2\nexit 101");
    let o = cargo_apitest(&d.0, &cargo, &run);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("error[E0425]: no foo here"), "{err}");
    assert!(
        err.contains("the run failed before a test process"),
        "{err}"
    );

    let cargo = fake_cargo(&d.0, "exit 0");
    let o = cargo_apitest(&d.0, &cargo, &run);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("apitest::harness::main"), "{err}");
}

/// `--help` works as cargo passes it (`cargo-apitest apitest --help`) and
/// through real cargo (`cargo apitest --help`), with `cargo-apitest` on
/// `PATH`.
#[test]
fn help_works_in_both_forms() {
    let d = dir("help");
    let o = cargo_apitest(&d.0, Path::new("cargo"), &["apitest", "--help"]);
    let (out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert!(out.contains("Usage: cargo apitest"), "{out}");
    assert!(out.contains("run"), "{out}");

    let bin = Path::new(env!("CARGO_BIN_EXE_cargo-apitest"));
    let path = std::env::join_paths(std::iter::once(bin.parent().unwrap().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let o = std::process::Command::new(env!("CARGO"))
        .current_dir(&d.0)
        .args(["apitest", "--help"])
        .env("PATH", path)
        // No `cargo-apitest` installed in the real CARGO_HOME gets in the way.
        .env("CARGO_HOME", &d.0)
        .output()
        .unwrap();
    let (cargo_out, err) = text(&o);
    assert!(o.status.success(), "{err}");
    assert_eq!(cargo_out, out);
}

/// Without a subcommand `cargo apitest` opens the TUI, which refuses to
/// start without a terminal: exit code 2, before cargo runs.
#[test]
fn the_tui_needs_a_terminal() {
    let d = dir("tui");
    let o = cargo_apitest(&d.0, &d.0.join("no-cargo"), &["apitest"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}\n{err}");
    assert!(err.contains("cargo apitest run"), "{err}");
}
