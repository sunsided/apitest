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
