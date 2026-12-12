//! `apitest tui`, the real binary: on pipes it loads and checks the suites
//! and runs the project's setup as `apitest run` does, then refuses to
//! start the UI and tears the setup down again; in a pseudo-terminal it
//! runs the UI.
#![cfg(feature = "tui")]

use std::path::{Path, PathBuf};
use std::process::Output;

/// A temporary project directory, removed when the test ends.
struct Project(PathBuf);

impl Drop for Project {
    /// Removes the directory.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Project {
    /// The lines the setup and teardown steps logged so far.
    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.0.join("log.txt"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .collect()
    }
}

/// A project with one passing Rhai suite and the given extra config lines.
fn project(name: &str, config: &str) -> Project {
    let dir = std::env::temp_dir().join(format!("apitest-tui-{name}-{}", std::process::id()));
    // A test that panicked leaves its directory, and its log, behind.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("apitest.nova"),
        format!("suites:\n  - ok.rhai\n{config}"),
    )
    .unwrap();
    write_suite(&dir, &["passes"]);
    Project(dir)
}

/// Writes `ok.rhai` in `dir`: suite `ok` with a passing test of each name.
fn write_suite(dir: &Path, tests: &[&str]) {
    let mut text = String::from("let s = suite(\"ok\");\n");
    for t in tests {
        text.extend(["s.test(\"", t, "\", |cx| {});\n"]);
    }

    text += "s\n";
    std::fs::write(dir.join("ok.rhai"), text).unwrap();
}

/// Steps that log `setup` and `teardown`. `echo x>>file` reads the same in
/// `sh` and `cmd`.
const STEPS: &str =
    "setup:\n  - run: echo setup>>log.txt\nteardown:\n  - run: echo teardown>>log.txt\n";

/// Runs `apitest tui <args>` in `dir` on pipes, without colours.
fn apitest_tui(dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .arg("tui")
        .args(args)
        .env_remove("KEY")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .env("APITEST_TRUST_COMMANDS", "1")
        .output()
        .unwrap()
}

/// The process's stderr as text.
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// On pipes the UI refuses and points to `apitest run`, after the setup
/// ran, and the setup is torn down again.
#[test]
fn without_a_terminal_it_refuses_and_tears_down_the_setup() {
    let p = project("pipes", STEPS);

    let o = apitest_tui(
        &p.0,
        &[
            "--only",
            "passes",
            "--max-parallel",
            "2",
            "--tags",
            "@smoke",
        ],
    );

    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("apitest tui needs a terminal"), "{err}");
    assert!(err.contains("use `apitest run`"), "{err}");
    assert_eq!(p.log(), ["setup", "teardown"]);
}

/// A selection without tests sets nothing up before the refusal, with
/// variables resolved or not; a selection with tests does.
#[test]
fn a_selection_without_tests_sets_nothing_up() {
    let actor = "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\n";
    let p = project("none", &format!("{STEPS}{actor}"));

    for args in [
        &["--var", "KEY=k", "--only", "no such test"][..],
        &["--only", "no such test"],
    ] {
        let o = apitest_tui(&p.0, args);
        let err = stderr(&o);
        assert!(
            err.contains("apitest tui needs a terminal"),
            "{args:?}: {err}"
        );
        assert_eq!(p.log(), [""; 0], "{args:?}");
    }

    let o = apitest_tui(&p.0, &["--var", "KEY=k"]);
    let err = stderr(&o);
    assert!(err.contains("apitest tui needs a terminal"), "{err}");
    assert_eq!(p.log(), ["setup", "teardown"]);
}

/// A failed setup is the error, and what it set up is torn down.
#[test]
fn a_failed_setup_is_torn_down_and_reported() {
    let p = project(
        "broken",
        "setup:\n  - run: echo setup>>log.txt\n  - run: exit 3\nteardown:\n  - run: echo teardown>>log.txt\n",
    );

    let o = apitest_tui(&p.0, &[]);

    let err = stderr(&o);
    assert!(!o.status.success(), "{err}");
    assert!(!err.contains("needs a terminal"), "{err}");
    assert_eq!(p.log(), ["setup", "teardown"]);
}

/// Under `skip` a setup with a `pause:` step stops the UI before it
/// starts, without a prompt, and the teardown still cleans up.
#[test]
fn a_paused_setup_under_skip_stops_it_without_a_prompt() {
    let p = project(
        "pause",
        "setup:\n  - run: echo setup>>log.txt\n  - pause: plug in the reader\nteardown:\n  - run: echo teardown>>log.txt\n",
    );

    let o = apitest_tui(&p.0, &["--skip-interactive"]);

    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("interactive setup skipped"), "{err}");
    assert!(!err.contains("[Enter] continue"), "{err}");
    assert_eq!(p.log(), ["teardown"]);
}

/// Bad `--tags` and conflicting arguments stop before any setup. So do
/// unresolved variables, which the UI would show on its Env tab: on pipes
/// it refuses to start.
#[test]
fn bad_arguments_stop_before_the_setup() {
    let p = project(
        "args",
        &format!("{STEPS}actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${{KEY}}\"\n"),
    );

    let o = apitest_tui(&p.0, &["--var", "KEY=k", "--tags", "@a and"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("--tags"), "{err}");

    let o = apitest_tui(&p.0, &[]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("apitest tui needs a terminal"), "{err}");

    let o = apitest_tui(&p.0, &["--max-parallel", "many"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("--max-parallel"), "{err}");

    let o = apitest_tui(&p.0, &["--history-dir", "runs", "--no-history"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(err.contains("cannot be used with"), "{err}");

    assert_eq!(p.log(), [""; 0]);
}

/// A child process, killed if the test ends before it exited.
#[cfg(target_os = "linux")]
struct Killed(std::process::Child);

#[cfg(target_os = "linux")]
impl Drop for Killed {
    /// Kills the process; a no-op once it exited.
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

/// `seen` without its escape sequences (`ESC [` up to a letter), so text
/// that styles or cursor moves split is whole again.
#[cfg(target_os = "linux")]
fn text(seen: &str) -> String {
    let mut out = String::new();
    let mut chars = seen.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.next() == Some('[') {
            chars.by_ref().find(char::is_ascii_alphabetic);
        } else {
            out.push(c);
        }
    }

    out
}

/// Waits until `out` contains `needle`, as written or with its escape
/// sequences removed, or fails the test after 60 s.
#[cfg(target_os = "linux")]
fn wait_for(out: &std::sync::Mutex<Vec<u8>>, needle: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let seen = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
        if seen.contains(needle) || text(&seen).contains(needle) {
            return;
        }

        assert!(
            std::time::Instant::now() < deadline,
            "no {needle:?} in {seen:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// The exit status of `child`, or fails the test after 60 s.
#[cfg(target_os = "linux")]
fn wait_exit(child: &mut Killed) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            return status;
        }

        assert!(
            std::time::Instant::now() < deadline,
            "apitest tui didn't quit"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// What the UI writes, as the reader thread collects it.
#[cfg(target_os = "linux")]
type Screen = std::sync::Arc<std::sync::Mutex<Vec<u8>>>;

/// `apitest tui <args>` in `dir`, in a pseudo-terminal of util-linux
/// `script`, 100 by 30: the process, its output so far, its input and the
/// thread that reads the output. `None`, with a note, without util-linux
/// `script`.
#[cfg(target_os = "linux")]
fn in_a_pty(
    dir: &Path,
    args: &str,
) -> Option<(
    Killed,
    Screen,
    std::process::ChildStdin,
    std::thread::JoinHandle<()>,
)> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    // `-e` and `-c` are util-linux's; other `script`s don't have them.
    let probe = Command::new("script").arg("--version").output();
    if !probe.is_ok_and(|o| o.status.success() && o.stdout.starts_with(b"script from util-linux")) {
        eprintln!("skipped: util-linux `script` is not installed");
        return None;
    }

    let shell = format!(
        "stty cols 100 rows 30; exec '{}' tui {args}",
        env!("CARGO_BIN_EXE_apitest")
    );
    let mut child = Killed(
        Command::new("script")
            .args(["-qec", &shell, "/dev/null"])
            .current_dir(dir)
            .env("VISUAL", "true")
            .env("APITEST_TRUST_COMMANDS", "1")
            .env_remove("APITEST_AGENT")
            .env_remove("KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let out = Screen::default();
    let mut stdout = child.0.stdout.take().unwrap();
    let sink = out.clone();
    let reader = std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = stdout.read(&mut buf) {
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let stdin = child.0.stdin.take().unwrap();
    Some((child, out, stdin, reader))
}

/// In a pseudo-terminal of util-linux `script`, 100 by 30, the UI runs
/// the suite, writes the run to the default history directory and says
/// where, reruns it in watch mode once the suite file changed, `e` hands
/// the terminal to `$VISUAL` and takes it back, and `q` quits; the setup is
/// torn down after.
#[cfg(target_os = "linux")]
#[test]
fn in_a_terminal_it_runs_opens_the_editor_and_quits() {
    use std::io::Write as _;

    let p = project("pty", STEPS);
    let Some((mut child, out, mut stdin, reader)) = in_a_pty(&p.0, "--watch") else {
        return;
    };

    wait_for(&out, "passed");
    write_suite(&p.0, &["passes", "added"]);
    // The new test's row: watch mode loaded the suite again and reran it.
    wait_for(&out, "added");
    stdin.write_all(b"e").unwrap();
    // Back from the editor: the alternate screen again, cleared.
    wait_for(&out, "\x1b[?1049h\x1b[2J");
    stdin.write_all(b"q").unwrap();
    let status = wait_exit(&mut child);
    reader.join().unwrap();

    let seen = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    assert!(status.success(), "{status}: {seen:?}");
    assert!(seen.contains("run #1"), "{seen:?}");
    assert!(seen.contains("w watch: on"), "{seen:?}");
    assert!(seen.contains("runs are kept in .apitest/runs"), "{seen:?}");
    assert_eq!(p.log(), ["setup", "teardown"]);
    // The runs' files, next to apitest.nova.
    let runs: Vec<_> = std::fs::read_dir(p.0.join(".apitest/runs"))
        .unwrap()
        .collect();
    assert_eq!(runs.len(), 2, "{runs:?}");
}

/// With a variable unresolved, the UI opens on the Env tab with nothing
/// set up or run. A `.env` that resolves it reloads in watch mode, but the
/// project has setup steps that were skipped, so the UI asks for a restart
/// instead of running without them.
#[cfg(target_os = "linux")]
#[test]
fn unresolved_variables_open_the_env_tab_and_ask_for_a_restart() {
    use std::io::Write as _;

    let config =
        format!("{STEPS}actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${{KEY}}\"\n");
    let p = project("env", &config);
    let Some((mut child, out, mut stdin, reader)) = in_a_pty(&p.0, "--watch") else {
        return;
    };

    wait_for(&out, "(missing)");
    std::fs::write(p.0.join(".env"), "KEY=k\n").unwrap();
    wait_for(&out, "not rerun: the variables resolve");
    stdin.write_all(b"q").unwrap();
    let status = wait_exit(&mut child);
    reader.join().unwrap();

    let seen = String::from_utf8_lossy(&out.lock().unwrap()).into_owned();
    assert!(status.success(), "{status}: {seen:?}");
    assert!(seen.contains("[Env]"), "{seen:?}");
    assert!(!seen.contains("run #"), "{seen:?}");
    assert_eq!(p.log(), [""; 0]);
}
