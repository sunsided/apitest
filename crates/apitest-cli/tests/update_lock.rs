//! `apitest run --update-lock`: the real binary on a project whose lockfile
//! is out of date, as after a spec change. A failing run leaves the lockfile
//! alone, and a partial run keeps the usage of what it did not run.

use std::path::{Path, PathBuf};

/// The recorded usage the lockfile starts with: an operation no test of the
/// project calls, so only the old lockfile knows it.
const RECORDED: &str = "op: createInvoice";

/// The outdated pin's hash.
const OLD_PIN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// A temporary project directory, removed when the test ends.
struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Project {
    /// The lockfile's current content.
    fn lock(&self) -> String {
        std::fs::read_to_string(self.0.join("apitest.lock.nova")).unwrap()
    }
}

/// A project with the demo's billing spec as `spec.yaml`, the Rhai suite
/// `suite` in `s.rhai`, and an [`outdated_lock`].
fn project(name: &str, suite: &str) -> Project {
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo");
    let dir = std::env::temp_dir().join(format!("apitest-lock-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(demo.join("specs/billing-1.0.yaml"), dir.join("spec.yaml")).unwrap();
    std::fs::write(dir.join("apitest.nova"), "suites:\n  - s.rhai\n").unwrap();
    std::fs::write(
        dir.join("s.rhai"),
        format!("let s = suite(\"demo\");\ns.contract(\"billing\", \"spec.yaml\");\n{suite}\ns\n"),
    )
    .unwrap();
    outdated_lock(&dir);

    Project(dir)
}

/// Writes a lockfile into `dir` whose pin has an outdated hash and recorded
/// usage of `createInvoice`, as after a spec change.
fn outdated_lock(dir: &Path) {
    std::fs::write(
        dir.join("apitest.lock.nova"),
        format!(
            "contract:\n  billing:\n    spec: spec.yaml\n    version: 1.0.0\n    sha256: {OLD_PIN}\n    used:\n      - {RECORDED}\n        request_fields: [amount, currency]\n        statuses: [201]\n"
        ),
    )
    .unwrap();
}

/// Runs `apitest run --update-lock <args>` in `dir`; returns the exit code
/// and stderr.
fn update_lock(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args(["run", "--update-lock"])
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    (
        o.status.code(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

/// The issue's scenario: one failing test after a spec change. The run fails
/// as it would without `--update-lock`, and the recorded usage survives.
#[test]
fn a_failing_test_leaves_the_lockfile_alone() {
    let p = project(
        "test",
        "s.test(\"fails\", |cx| { assert(false, \"server not ready\"); });\ns.test(\"passes\", |cx| {});",
    );
    let before = p.lock();

    let (code, err) = update_lock(&p.0, &[]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("lockfile not updated: 1 test failed"), "{err}");
    assert!(!err.contains("updated "), "{err}");
    assert_eq!(p.lock(), before);
}

/// A suite whose setup fails runs no test, and its run does not touch the
/// lockfile either.
#[test]
fn a_failed_suite_setup_leaves_the_lockfile_alone() {
    let p = project(
        "setup",
        "s.before_all(|cx| { throw \"server not ready\"; });\ns.test(\"never runs\", |cx| {});",
    );
    let before = p.lock();

    let (code, err) = update_lock(&p.0, &[]);
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("lockfile not updated: 1 suite setup failed"),
        "{err}"
    );
    assert_eq!(p.lock(), before);
}

/// After a spec change, a passing run of part of the tests moves the pin but
/// keeps the recorded usage; only a passing full run starts it over.
#[test]
fn a_partial_run_after_a_spec_change_keeps_the_recorded_usage() {
    let p = project(
        "partial",
        "s.test(\"one\", |cx| {});\ns.test(\"two\", |cx| {});",
    );
    for args in [&["--only", "one"][..], &["s.rhai"]] {
        outdated_lock(&p.0);
        let (code, err) = update_lock(&p.0, args);
        assert_eq!(code, Some(0), "{args:?}: {err}");
        assert!(err.contains("updated "), "{args:?}: {err}");
        let lock = p.lock();
        assert!(!lock.contains(OLD_PIN), "{args:?}: {lock}");
        assert!(lock.contains(RECORDED), "{args:?}: {lock}");
    }

    outdated_lock(&p.0);
    let (code, err) = update_lock(&p.0, &[]);
    assert_eq!(code, Some(0), "{err}");
    let lock = p.lock();
    assert!(!lock.contains(OLD_PIN), "{lock}");
    assert!(!lock.contains(RECORDED), "{lock}");
}
