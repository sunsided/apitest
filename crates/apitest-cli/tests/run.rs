//! `apitest run` with variables: the real binary on a Rhai suite that sends no requests.

use std::path::{Path, PathBuf};
use std::process::Output;

/// A temporary project directory, removed when the test ends.
struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A project with a `monitor` actor whose API key header is `${KEY}`, and a Rhai
/// suite that prints and logs that variable.
fn project(name: &str) -> Project {
    let dir = std::env::temp_dir().join(format!("apitest-run-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("apitest.nova"),
        "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\nsuites:\n  - leak.rhai\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("leak.rhai"),
        r#"
        let s = suite("leak");
        s.test("prints the key", |cx| {
            print("printed " + cx.env("KEY"));
            cx.log("logged " + cx.env("KEY"));
        });
        s
        "#,
    )
    .unwrap();

    Project(dir)
}

/// Runs `apitest run <args>` in `dir`, without colours or `KEY` from the environment.
fn apitest_run(dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .arg("run")
        .args(args)
        .env_remove("KEY")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

/// The process's stderr as text.
fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn script_print_and_log_mask_actor_secrets() {
    let p = project("mask");
    let o = apitest_run(&p.0, &["--var", "KEY=k-secret-123"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert!(err.contains("[rhai] printed ***"), "{err}");
    assert!(err.contains("logged ***"), "{err}");
    assert!(!err.contains("k-secret-123"), "{err}");
}

#[test]
fn unresolved_variables_stop_the_run_before_any_suite() {
    let p = project("missing");
    let o = apitest_run(&p.0, &[]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(
        err.contains("KEY (used by actors.monitor.headers.X-Api-Key)"),
        "{err}"
    );
    assert!(!err.contains("printed"), "{err}");
}

/// `--tags` that match no scenario are reported even when a script suite of
/// the same run has tests, and so is a run without any `.feature` file.
#[test]
fn tags_that_select_nothing_are_reported() {
    let project = project("tags");
    std::fs::write(
        project.0.join("login.feature"),
        "Feature: login\n  @smoke\n  Scenario: nothing\n    Given \"u\" is an actor on \"svc\" with the bearer token \"t\"\n",
    )
    .unwrap();

    let mixed = apitest_run(
        &project.0,
        &[
            "login.feature",
            "leak.rhai",
            "--tags",
            "@nope",
            "--var",
            "KEY=k-12345678",
        ],
    );
    assert!(
        stderr(&mixed).contains("--tags \"@nope\" selected no scenario"),
        "{}",
        stderr(&mixed)
    );

    let scripts = apitest_run(
        &project.0,
        &["leak.rhai", "--tags", "@nope", "--var", "KEY=k-12345678"],
    );
    assert!(
        stderr(&scripts).contains("none was loaded"),
        "{}",
        stderr(&scripts)
    );
}

/// Two `.feature` files with one `Feature:` title stop the run before any
/// suite, naming both files; one file named twice runs once.
#[test]
fn suites_of_one_name_stop_the_run() {
    let project = project("dupes");
    let feature = "Feature: checkout\n  Scenario: nothing\n    Given \"u\" is an actor on \"svc\" with the bearer token \"t\"\n";
    for file in ["a.feature", "b.feature"] {
        std::fs::write(project.0.join(file), feature).unwrap();
    }

    let both = apitest_run(
        &project.0,
        &["a.feature", "b.feature", "--var", "KEY=k-12345678"],
    );
    let err = stderr(&both);
    assert_eq!(both.status.code(), Some(2), "{err}");
    assert!(
        err.contains("two suites are named 'checkout', in a.feature and b.feature"),
        "{err}"
    );
    assert!(err.contains("rename one"), "{err}");

    let twice = apitest_run(
        &project.0,
        &["a.feature", "a.feature", "--var", "KEY=k-12345678"],
    );
    assert_eq!(twice.status.code(), Some(0), "{}", stderr(&twice));
}

/// `--color always` colours output that is not a terminal, and `--color never`
/// wins over `CLICOLOR_FORCE`.
#[test]
fn color_flag_overrides_the_environment() {
    let project = project("color");
    let stdout = |o: &Output| String::from_utf8_lossy(&o.stdout).into_owned();

    let always = apitest_run(
        &project.0,
        &["--var", "KEY=k-12345678", "--color", "always"],
    );
    assert!(
        stdout(&always).contains("\x1b[32m✓\x1b[0m"),
        "{}",
        stdout(&always)
    );

    let never = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(&project.0)
        .args(["run", "--var", "KEY=k-12345678", "--color", "never"])
        .env("CLICOLOR_FORCE", "1")
        .output()
        .unwrap();
    assert!(!stdout(&never).contains('\x1b'), "{}", stdout(&never));
    assert!(stdout(&never).contains("✓"), "{}", stdout(&never));
}

/// A run fixture declared in one script suite is set up once and seen by
/// every suite of the run; its teardown runs after the last one.
#[test]
fn run_fixtures_reach_every_suite() {
    let p = project("run-fixture");
    std::fs::write(
        p.0.join("a.rhai"),
        r#"
        let s = suite("a");
        s.fixture("shared", "run", |cx| { print("set up shared"); "v1" }, |cx| { print("tore down shared"); });
        s.test("sees it", |cx| { assert_eq(cx.get("shared"), "v1"); });
        s
        "#,
    )
    .unwrap();
    std::fs::write(
        p.0.join("b.rhai"),
        r#"
        let s = suite("b");
        s.test("sees it too", |cx| { assert_eq(cx.get("shared"), "v1"); });
        s
        "#,
    )
    .unwrap();

    let o = apitest_run(&p.0, &["a.rhai", "b.rhai", "--var", "KEY=k"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert_eq!(err.matches("set up shared").count(), 1, "{err}");
    assert_eq!(err.matches("tore down shared").count(), 1, "{err}");
}

/// The `--events ndjson` lines on stderr, parsed; other lines are skipped.
fn events(stderr: &str) -> Vec<serde_json::Value> {
    stderr
        .lines()
        .filter(|l| l.starts_with('{'))
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

/// `--events ndjson` streams the run to stderr: script output and `cx.log`
/// become `Log` events, masked like the console.
#[test]
fn events_stream_to_stderr_with_secrets_masked() {
    let p = project("events");
    let o = apitest_run(&p.0, &["--var", "KEY=k-secret-123", "--events", "ndjson"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert!(!err.contains("k-secret-123"), "{err}");

    let ev = events(&err);
    assert_eq!(ev[0]["event"], "run_started", "{err}");
    assert_eq!(ev.last().unwrap()["event"], "run_finished", "{err}");
    assert_eq!(ev.last().unwrap()["outcome"]["status"], "passed", "{err}");
    let lines: Vec<&str> = ev
        .iter()
        .filter(|e| e["event"] == "log")
        .filter_map(|e| e["line"].as_str())
        .collect();
    assert_eq!(lines, ["[rhai] printed ***", "logged ***"], "{err}");
}

/// `--events ndjson=PATH` writes a file; `--quiet` silences `cx.log` there
/// too, but not script `print`.
#[test]
fn events_go_to_a_file_and_quiet_drops_cx_log() {
    let p = project("events-file");
    let o = apitest_run(
        &p.0,
        &[
            "--var",
            "KEY=k-secret-456",
            "--quiet",
            "--events",
            "ndjson=out/ev.ndjson",
        ],
    );
    assert_eq!(o.status.code(), Some(0), "{}", stderr(&o));
    let text = std::fs::read_to_string(p.0.join("out/ev.ndjson")).unwrap();
    let ev = events(&text);
    assert_eq!(text.lines().count(), ev.len(), "only events in the file");
    let logs: Vec<&serde_json::Value> = ev.iter().filter(|e| e["event"] == "log").collect();
    assert_eq!(logs.len(), 1, "{text}");
    assert_eq!(logs[0]["line"], "[rhai] printed ***");
    assert_eq!(ev.last().unwrap()["event"], "run_finished");
}

/// Runs `apitest <args>` in `dir`, sends it SIGINT once its stderr shows
/// `[rhai] started`, and returns its exit code, stdout and stderr.
///
/// # Panics
///
/// Kills the child and panics if its stderr is still open after a minute,
/// so a cancel that hangs fails the test instead of the whole test run.
#[cfg(unix)]
fn run_until_sigint(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut child = Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .env("APITEST_TRUST_COMMANDS", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Lines come through a channel, so waiting for one can time out.
    let (tx, rx) = mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let mut err = String::new();
    let mut signalled = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = match rx.recv_timeout(left) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("apitest did not exit within a minute\n{err}");
            }
        };
        err.push_str(&line);
        err.push('\n');
        if !signalled && line.contains("[rhai] started") {
            let pid = child.id().to_string();
            let kill = Command::new("kill").args(["-INT", &pid]).status();
            assert!(kill.unwrap().success());
            signalled = true;
        }
    }

    // Stderr closed: the child is exiting; its little stdout fits the pipe.
    let o = child.wait_with_output().unwrap();
    assert!(signalled, "{err}");
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    (o.status.code(), out, err)
}

/// Ctrl-C (SIGINT) cancels the run: the running test's cleanup still runs,
/// the running test and the later one report `cancelled`, the event stream
/// ends with a cancelled `RunFinished` and the exit code is 1.
#[cfg(unix)]
#[test]
fn sigint_cancels_the_run_and_still_runs_cleanups() {
    let p = project("sigint");
    std::fs::write(
        p.0.join("leak.rhai"),
        r#"
        let s = suite("cancel");
        s.test("long", |cx| {
            cx.defer(|cx| { print("cleaned up"); });
            print("started");
            sleep(60000);
        });
        s.test("later", |cx| { print("later ran"); });
        s
        "#,
    )
    .unwrap();

    let (code, _, err) = run_until_sigint(&p.0, &["run", "--var", "KEY=k", "--events", "ndjson"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("finishing cleanups"), "{err}");
    let ev = events(&err);
    let logs: Vec<&str> = ev
        .iter()
        .filter(|e| e["event"] == "log")
        .filter_map(|e| e["line"].as_str())
        .collect();
    assert!(logs.contains(&"[rhai] cleaned up"), "{err}");
    assert!(!logs.contains(&"[rhai] later ran"), "{err}");
    let skipped: Vec<&str> = ev
        .iter()
        .filter(|e| e["event"] == "test_finished")
        .filter_map(|e| e["report"]["outcome"]["reason"].as_str())
        .collect();
    assert_eq!(skipped, ["cancelled", "cancelled"], "{err}");
    assert_eq!(
        ev.last().unwrap()["outcome"]["status"],
        "cancelled",
        "{err}"
    );
}

/// Typed answers to an asking run (`APITEST_INTERACTIVE=ask`) on stdin, each
/// sent once its question shows on stderr: the terminal prompter drops
/// lines typed before its prompt. Returns the exit code, stdout and stderr.
///
/// # Panics
///
/// Kills the child and panics if it is still running after a minute.
fn run_answering(
    dir: &Path,
    args: &[&str],
    answers: &[(&str, &str)],
) -> (Option<i32>, String, String) {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut child = Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .arg("run")
        .args(args)
        .env("APITEST_INTERACTIVE", "ask")
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    let stderr = child.stderr.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let (mut stdin, mut err, mut answers) = (child.stdin.take(), String::new(), answers.iter());
    let mut next = answers.next();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let line = match rx.recv_timeout(left) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("apitest did not exit within a minute\n{err}");
            }
        };
        err.push_str(&line);
        err.push('\n');
        if let Some((question, answer)) = next
            && line.contains(question)
        {
            let pipe = stdin.as_mut().unwrap();
            writeln!(pipe, "{answer}").unwrap();
            pipe.flush().unwrap();
            next = answers.next();
        }
        if next.is_none() {
            // Every answer given: end of input from here on.
            stdin = None;
        }
    }

    // Stderr closed: the child is exiting; its little stdout fits the pipe.
    let o = child.wait_with_output().unwrap();
    assert!(next.is_none(), "not every question was asked\n{err}");
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    (o.status.code(), out, err)
}

/// `ask_secret` answers, long and too short to mask, go through the terminal
/// prompter and appear on no output, report, event stream or log; `ask`
/// answers are recorded.
#[test]
fn secret_answers_appear_in_no_output_or_report() {
    let (long, short) = ("Zebra-Quokka-77", "q7Z");
    let p = project("ask");
    std::fs::write(
        p.0.join("leak.rhai"),
        format!(
            r#"
            let s = suite("ask");
            s.test("signs in", #{{ interactive: true }}, |cx| {{
                let password = cx.ask_secret("password?");
                let pin = cx.ask_secret("pin?");
                let code = cx.ask("code?");
                if password != "{long}" || pin != "{short}" {{ throw "wrong answers"; }}
                cx.log("code " + code + ", password " + password);
            }});
            s
            "#
        ),
    )
    .unwrap();

    let args = [
        "--var",
        "KEY=k",
        "--json",
        "out/report.json",
        "--junit",
        "out/junit.xml",
        "--events",
        "ndjson=out/events.ndjson",
    ];
    let answers = [("password?", long), ("pin?", short), ("code?", "c-42")];
    let (code, out, err) = run_answering(&p.0, &args, &answers);
    assert_eq!(code, Some(0), "{err}");

    let read = |f: &str| std::fs::read_to_string(p.0.join("out").join(f)).unwrap();
    let events = read("events.ndjson");
    assert!(events.contains("code c-42, password ***"), "{events}");
    let report = read("report.json");
    assert!(report.contains("\"provided\""), "{report}");
    assert!(report.contains("answer: c-42"), "{report}");
    for text in [out, err, report, read("junit.xml"), events] {
        assert!(!text.contains(long) && !text.contains(short), "{text}");
    }
}

/// After the last suite, `apitest run` prints the run summary: the counts
/// over all suites, the mean time per test and the slowest tests first;
/// `-q` keeps the headline only.
#[test]
fn run_summary_follows_the_last_suite() {
    let dir = std::env::temp_dir().join(format!("apitest-run-summary-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = Project(dir);
    std::fs::write(
        p.0.join("apitest.nova"),
        "suites:\n  - a.rhai\n  - b.rhai\n",
    )
    .unwrap();
    std::fs::write(
        p.0.join("a.rhai"),
        r#"
        let s = suite("a");
        s.test("waits", |cx| { sleep(300); });
        s.test("fails", |cx| { throw "boom"; });
        s
        "#,
    )
    .unwrap();
    std::fs::write(
        p.0.join("b.rhai"),
        r#"
        let s = suite("b");
        s.test("quick", |cx| {});
        s
        "#,
    )
    .unwrap();

    let o = apitest_run(&p.0, &[]);
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(1), "{out}{}", stderr(&o));
    let summary: Vec<&str> = out
        .lines()
        .skip_while(|l| !l.starts_with("Summary: "))
        .collect();
    assert!(
        summary[0].starts_with("Summary: 3 tests (2 passed, 1 failed, 0 skipped) in "),
        "{out}"
    );
    assert!(
        summary[1].starts_with("  per test: ") && summary[1].contains(" ± "),
        "{out}"
    );
    assert_eq!(summary[2], "  slowest:", "{out}");
    assert!(
        summary[3].starts_with("    1. ") && summary[3].ends_with("  a::waits"),
        "{out}"
    );
    assert_eq!(summary.len(), 6, "{out}");
    assert!(!out.contains('\x1b'), "{out}");

    let quiet = apitest_run(&p.0, &["-q"]);
    let out = String::from_utf8_lossy(&quiet.stdout).into_owned();
    let tail: Vec<&str> = out
        .lines()
        .skip_while(|l| !l.starts_with("Summary: "))
        .collect();
    assert_eq!(tail.len(), 1, "{out}");
}

/// `--markdown` and `reports.html` write both summaries from the redacted
/// reports: the failure is there with its secret masked, and the odd test
/// name is escaped in each.
#[test]
fn html_and_markdown_reports_are_escaped_and_redacted() {
    let p = project("html-md");
    std::fs::write(
        p.0.join("apitest.nova"),
        "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\nsuites:\n  - leak.rhai\n\
         reports:\n  html: out/report.html\n",
    )
    .unwrap();
    std::fs::write(
        p.0.join("leak.rhai"),
        r#"
        let s = suite("leak");
        s.test("<script> | `x`", |cx| { throw "denied for " + cx.env("KEY") + "\nsecond line"; });
        s.test("passes", |cx| {});
        s
        "#,
    )
    .unwrap();

    let o = apitest_run(
        &p.0,
        &["--var", "KEY=k-secret-123", "--markdown", "out/summary.md"],
    );
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(1), "{err}");

    let read = |f: &str| std::fs::read_to_string(p.0.join("out").join(f)).unwrap();
    let (html, md) = (read("report.html"), read("summary.md"));
    for text in [&html, &md] {
        assert!(!text.contains("k-secret-123"), "{text}");
    }

    assert!(html.contains("denied for ***"), "{html}");
    assert!(md.contains("denied for \\*\\*\\*"), "{md}");

    assert!(
        html.contains("&lt;script&gt; | `x`") && !html.contains("<script"),
        "{html}"
    );
    assert!(md.starts_with("## apitest: failed\n"), "{md}");
    assert!(
        md.contains("- **leak::\\<script\\> \\| \\`x\\`**: "),
        "{md}"
    );
    assert!(!md.contains("second line"), "{md}");
    assert!(
        md.contains("### Slowest tests\n\n| # | Test | Time |"),
        "{md}"
    );
}

/// A project that declares `API_TOKEN_APITEST` for the whole run and
/// `ADMIN_TOKEN_APITEST` for `admin.rhai`, next to the `leak.rhai` suite.
fn requiring(name: &str) -> Project {
    let p = project(name);
    std::fs::write(
        p.0.join("apitest.nova"),
        "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\nrequires:\n  vars: [API_TOKEN_APITEST]\n  hint: run through task test\nsuites:\n  - leak.rhai\n  - path: admin.rhai\n    requires: { vars: [ADMIN_TOKEN_APITEST], hint: \"ask the vault\" }\n",
    )
    .unwrap();
    std::fs::write(
        p.0.join("admin.rhai"),
        r#"
        let s = suite("admin");
        s.test("uses the admin token", |cx| { print("admin ran " + cx.env("ADMIN_TOKEN_APITEST")); });
        s
        "#,
    )
    .unwrap();
    p
}

/// A declared variable that is missing stops the run before any suite, with
/// the project's hint and the exit code of an unresolved variable.
#[test]
fn missing_required_variables_stop_the_run_with_the_hint() {
    let p = requiring("required");
    let o = apitest_run(&p.0, &["--var", "KEY=k-12345678"]);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(
        err.contains("missing required variables: API_TOKEN_APITEST; hint: run through task test"),
        "{err}"
    );
    assert!(!err.contains("printed"), "{err}");
}

/// A declared variable that is present but not valid UTF-8 is named as such,
/// not as unset.
#[cfg(unix)]
#[test]
fn a_required_variable_that_is_not_utf8_is_named_as_such() {
    use std::os::unix::ffi::OsStrExt;

    let p = requiring("required-utf8");
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(&p.0)
        .args(["run", "--var", "KEY=k-12345678"])
        .env("API_TOKEN_APITEST", std::ffi::OsStr::from_bytes(b"t\xff"))
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(2), "{err}");
    assert!(
        err.contains("missing required variables: API_TOKEN_APITEST (not valid UTF-8); hint:"),
        "{err}"
    );
}

/// A suite file whose own variables are missing is skipped with their names
/// and its hint; the other suite runs, and so does all of it once they are set.
#[test]
fn missing_suite_variables_skip_only_that_suite() {
    let p = requiring("suite-required");
    let json = p.0.join("report.json");
    let base = [
        "--var",
        "KEY=k-12345678",
        "--var",
        "API_TOKEN_APITEST=t-12345678",
    ];
    let o = apitest_run(&p.0, &[&base[..], &["--json", "report.json"]].concat());
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert!(err.contains("printed"), "{err}");
    assert!(!err.contains("admin ran"), "{err}");
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
    let admin = &report[1];
    assert_eq!(admin["suite"], "admin", "{report}");
    assert_eq!(
        admin["tests"][0]["outcome"]["status"], "skipped",
        "{report}"
    );
    assert_eq!(
        admin["tests"][0]["outcome"]["reason"],
        "missing required variables: ADMIN_TOKEN_APITEST; hint: ask the vault"
    );
    assert_eq!(
        report[0]["tests"][0]["outcome"]["status"], "passed",
        "{report}"
    );

    let all = [&base[..], &["--var", "ADMIN_TOKEN_APITEST=a-12345678"]].concat();
    let o = apitest_run(&p.0, &all);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert!(
        err.contains("printed") && err.contains("admin ran"),
        "{err}"
    );
}

/// A `requiring` project whose `admin.rhai` also declares `EXTRA_APITEST`
/// itself, with a JS suite `vault.js` that declares `VAULT_TOKEN_APITEST`.
fn declaring(name: &str) -> Project {
    let p = requiring(name);
    let nova = std::fs::read_to_string(p.0.join("apitest.nova")).unwrap();
    std::fs::write(p.0.join("apitest.nova"), format!("{nova}  - vault.js\n")).unwrap();
    std::fs::write(
        p.0.join("admin.rhai"),
        r#"
        let s = suite("admin");
        s.requires(["EXTRA_APITEST", "ADMIN_TOKEN_APITEST"]);
        s.test("uses the admin token", |cx| { print("admin ran"); });
        s
        "#,
    )
    .unwrap();
    std::fs::write(
        p.0.join("vault.js"),
        r#"suite("vault").requires(["VAULT_TOKEN_APITEST"]).test("reads", (cx) => console.log("vault ran"));"#,
    )
    .unwrap();
    p
}

/// The reason each suite's only test was skipped for, by suite name, or
/// its status when it was not skipped.
fn outcomes(report: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(report).unwrap()).unwrap();
    let suites = report.as_array().unwrap();
    suites
        .iter()
        .map(|s| {
            let outcome = &s["tests"][0]["outcome"];
            let text = outcome["reason"].as_str().or(outcome["status"].as_str());
            (s["suite"].as_str().unwrap().into(), text.unwrap().into())
        })
        .collect()
}

/// Variables a Rhai or JS suite file declares itself skip only that suite,
/// with the project's hint unless its `suites:` entry has one. Those of the
/// file and of the entry are merged, and a suite that declares nothing runs.
#[test]
fn suite_files_declare_their_own_variables() {
    let p = declaring("suite-file-required");
    let base = [
        "--var",
        "KEY=k-12345678",
        "--var",
        "API_TOKEN_APITEST=t-12345678",
        "--json",
        "report.json",
    ];
    let o = apitest_run(&p.0, &base);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    let by_suite = outcomes(&p.0.join("report.json"));
    assert_eq!(by_suite["leak"], "passed", "{by_suite:?}");
    assert_eq!(
        by_suite["admin"],
        "missing required variables: ADMIN_TOKEN_APITEST, EXTRA_APITEST; hint: ask the vault"
    );
    assert_eq!(
        by_suite["vault"],
        "missing required variables: VAULT_TOKEN_APITEST; hint: run through task test"
    );

    let all = [
        &base[..],
        &[
            "--var",
            "ADMIN_TOKEN_APITEST=a-12345678",
            "--var",
            "EXTRA_APITEST=x",
        ],
        &["--var", "VAULT_TOKEN_APITEST=v-12345678"],
    ]
    .concat();
    let o = apitest_run(&p.0, &all);
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(0), "{err}");
    assert!(
        err.contains("admin ran") && err.contains("vault ran"),
        "{err}"
    );
}

/// Runs `apitest load FILE -t TEST --iterations 1 --json load.json` in `dir`
/// with `KEY`, `API_TOKEN_APITEST` and `vars` set; the exit code and stdout.
fn load(dir: &Path, file: &str, test: &str, vars: &[&str]) -> (Option<i32>, String) {
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args([
            "load",
            file,
            "-t",
            test,
            "--iterations",
            "1",
            "--json",
            "load.json",
        ])
        .args([
            "--var",
            "KEY=k-12345678",
            "--var",
            "API_TOKEN_APITEST=t-12345678",
        ])
        .args(vars.iter().flat_map(|v| ["--var", v]))
        .env("NO_COLOR", "1")
        .env("APITEST_TRUST_COMMANDS", "1")
        .output()
        .unwrap();
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
    )
}

/// `apitest load` skips a scenario whose suite misses a variable, from the
/// suite file or its `suites:` entry: nothing runs, not even the project's
/// setup, and the run says `SKIPPED` with the reason and fails.
#[test]
fn load_skips_a_scenario_whose_suite_misses_a_variable() {
    let p = declaring("load-required");
    let nova = std::fs::read_to_string(p.0.join("apitest.nova")).unwrap();
    std::fs::write(
        p.0.join("apitest.nova"),
        format!("{nova}setup:\n  - run: echo setup>>log.txt\n"),
    )
    .unwrap();

    let (code, out) = load(
        &p.0,
        "admin.rhai",
        "uses the admin token",
        &["EXTRA_APITEST=x"],
    );
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains(
            "- skipped: missing required variables: ADMIN_TOKEN_APITEST; hint: ask the vault"
        ),
        "{out}"
    );
    assert!(out.contains("SKIPPED"), "{out}");
    assert!(!out.contains("scenario "), "{out}");
    assert!(!p.0.join("log.txt").exists());
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(p.0.join("load.json")).unwrap()).unwrap();
    assert!(
        json["skipped"]
            .as_str()
            .unwrap()
            .contains("ADMIN_TOKEN_APITEST"),
        "{json}"
    );

    let (code, out) = load(&p.0, "vault.js", "reads", &[]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("VAULT_TOKEN_APITEST; hint: run through task test"),
        "{out}"
    );

    let (code, out) = load(
        &p.0,
        "vault.js",
        "reads",
        &["VAULT_TOKEN_APITEST=v-12345678"],
    );
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("PASSED") && !out.contains("skipped"), "{out}");
}

/// Ctrl-C (SIGINT) stops `apitest load` like `apitest run`: the running
/// iteration's cleanup and the project teardown still run, the partial
/// report says `CANCELLED` and the exit code is 1.
#[cfg(unix)]
#[test]
fn sigint_cancels_a_load_run_and_still_tears_down() {
    let p = project("load-sigint");
    std::fs::write(
        p.0.join("apitest.nova"),
        "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\nteardown:\n  - run: echo teardown>>log.txt\n",
    )
    .unwrap();
    std::fs::write(
        p.0.join("leak.rhai"),
        r#"
        let s = suite("cancel");
        s.test("long", |cx| {
            cx.defer(|cx| { print("cleaned up"); });
            print("started");
            sleep(60000);
        });
        s
        "#,
    )
    .unwrap();

    let args = [
        "load",
        "leak.rhai",
        "-t",
        "long",
        "--vus",
        "1",
        "--duration",
        "60s",
        "--var",
        "KEY=k",
        "--events",
        "ndjson",
    ];
    let (code, out, err) = run_until_sigint(&p.0, &args);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.contains("finishing cleanups"), "{err}");
    assert!(out.trim_end().ends_with("CANCELLED"), "{out}");
    let logs: Vec<String> = events(&err)
        .iter()
        .filter(|e| e["event"] == "log")
        .filter_map(|e| e["line"].as_str().map(String::from))
        .collect();
    assert!(logs.iter().any(|l| l == "[rhai] cleaned up"), "{err}");
    let ticks: Vec<serde_json::Value> = events(&err)
        .into_iter()
        .filter(|e| e["event"] == "load_tick")
        .collect();
    assert_eq!(ticks.last().unwrap()["cancelled"], true, "{err}");
    let log = std::fs::read_to_string(p.0.join("log.txt")).unwrap_or_default();
    assert_eq!(log.trim(), "teardown", "{out}{err}");
}

/// `apitest load --events` streams a `load_tick` about once a second, the
/// last one with the report's statistics, masked like every event.
#[test]
fn load_events_stream_ticks_with_secrets_masked() {
    let p = project("load-events");
    std::fs::write(
        p.0.join("leak.rhai"),
        r#"
        let s = suite("load");
        s.test("fails", |cx| {
            sleep(100);
            throw "denied " + cx.env("KEY");
        });
        s
        "#,
    )
    .unwrap();

    let o = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(&p.0)
        .args([
            "load",
            "leak.rhai",
            "-t",
            "fails",
            "--vus",
            "1",
            "--duration",
            "2s",
            "--var",
            "KEY=k-secret-789",
            "--json",
            "report.json",
            "--events",
            "ndjson=ev.ndjson",
        ])
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(o.status.code(), Some(0), "{out}{}", stderr(&o));
    let text = std::fs::read_to_string(p.0.join("ev.ndjson")).unwrap();
    assert!(!text.contains("k-secret-789"), "{text}");
    assert!(!out.contains("k-secret-789"), "{out}");

    let ticks: Vec<serde_json::Value> = events(&text)
        .into_iter()
        .filter(|e| e["event"] == "load_tick")
        .collect();
    assert!(ticks.len() >= 2, "{text}");
    let last = ticks.last().unwrap();
    assert!(last.get("cancelled").is_none(), "{text}");
    let error = last["errors"][0].as_str().unwrap_or_default();
    assert!(error.contains("denied ***"), "{text}");
    let report: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(p.0.join("report.json")).unwrap()).unwrap();
    let scenario = &report["scenarios"][0];
    assert_eq!(last["iteration_stats"], scenario["iterations"], "{text}");
    assert_eq!(last["http_stats"], scenario["http"], "{text}");
}

/// `apitest load --events` that stops before the scenario, here on an
/// unresolved variable, exits at once with 2: the events writer does not
/// wait for a stream that never ends.
#[test]
fn a_load_run_that_stops_early_with_events_exits_at_once() {
    use std::time::{Duration, Instant};

    let p = project("load-unresolved");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(&p.0)
        .args([
            "load",
            "leak.rhai",
            "-t",
            "prints the key",
            "--events",
            "ndjson",
        ])
        .env_remove("KEY")
        .env("NO_COLOR", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("apitest load --events hung after an early error");
        }

        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(2));
}

/// A run fixture whose teardown fails fails the run: the last suite's report
/// carries the error in the JSON and `JUnit` reports and the event stream,
/// and the exit code is 1.
#[test]
fn a_failed_run_fixture_teardown_fails_the_reports() {
    let p = project("run-fixture-teardown");
    std::fs::write(
        p.0.join("a.rhai"),
        r#"
        let s = suite("a");
        s.fixture("shared", "run", |cx| { "v1" }, |cx| { throw "db gone"; });
        s.test("uses it", |cx| { assert_eq(cx.get("shared"), "v1"); });
        s
        "#,
    )
    .unwrap();

    let o = apitest_run(
        &p.0,
        &[
            "a.rhai", "--var", "KEY=k", "--json", "out.json", "--junit", "out.xml", "--events",
            "ndjson",
        ],
    );
    let err = stderr(&o);
    assert_eq!(o.status.code(), Some(1), "{err}");

    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(p.0.join("out.json")).unwrap()).unwrap();
    let teardown = json[0]["teardown_errors"].to_string();
    assert!(teardown.contains("db gone"), "{json}");

    let xml = std::fs::read_to_string(p.0.join("out.xml")).unwrap();
    assert!(
        xml.contains("<error type=\"TeardownError\"") && xml.contains("db gone"),
        "{xml}"
    );
    assert!(xml.contains("errors=\"1\""), "{xml}");

    let ev = events(&err);
    let finished: Vec<&serde_json::Value> = ev
        .iter()
        .filter(|e| e["event"] == "suite_finished")
        .collect();
    assert_eq!(finished.len(), 1, "{err}");
    let teardown = finished[0]["report"]["teardown_errors"].to_string();
    assert!(teardown.contains("db gone"), "{err}");
    assert_eq!(ev.last().unwrap()["outcome"]["status"], "failed", "{err}");
}
