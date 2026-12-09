//! `apitest check` and `apitest contract pin`: the real binary on a small
//! project in a temp directory, with no service anywhere.

use std::path::{Path, PathBuf};
use std::process::Output;

/// A fresh project directory with the demo's billing spec as `spec.yaml`, the
/// demo lockfile pointing at it (plus a recorded status 500 the spec does not
/// document), and one Rhai suite that calls an operation the spec does not have.
fn project(name: &str) -> PathBuf {
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo");
    let dir = std::env::temp_dir().join(format!("apitest-check-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(demo.join("specs/billing-1.0.yaml"), dir.join("spec.yaml")).unwrap();
    let lock = std::fs::read_to_string(demo.join("apitest.lock.nova"))
        .unwrap()
        .replace("specs/billing-1.0.yaml", "spec.yaml")
        .replace("statuses: [201]", "statuses: [201, 500]");
    std::fs::write(dir.join("apitest.lock.nova"), lock).unwrap();
    std::fs::write(
        dir.join("s.rhai"),
        r#"let s = suite("billing");
s.contract("billing", "spec.yaml");
s.test("create", |cx| {
    cx.op("billing", "createInvoices", #{ json: #{ amount: 1, currency: "EUR" } }).expect(201);
    cx.op("billing", "listInvoices").expect(200);
});
s
"#,
    )
    .unwrap();
    dir
}

/// Runs `apitest <args> --lockfile apitest.lock.nova` in `dir`.
fn apitest(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let mut all = args.to_vec();
    all.extend(["--lockfile", "apitest.lock.nova"]);
    apitest_bare(dir, &all)
}

/// Runs `apitest <args>` in `dir`, without a `--lockfile` flag.
fn apitest_bare(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let o: Output = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    (o.status.code(), text)
}

/// An unknown operation is reported with file, line and a suggestion, and so
/// is recorded usage the pinned spec does not document.
#[test]
fn check_finds_unknown_operations_and_stale_usage() {
    let dir = project("check");

    let (code, out) = apitest(&dir, &["check", "s.rhai"]);

    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("s.rhai:4  unknown operation 'createInvoices' in contract 'billing' (did you mean 'createInvoice'?)"),
        "{out}"
    );
    assert!(
        out.contains("contract 'billing': op 'createInvoice' records status 500, not documented in the pinned spec"),
        "{out}"
    );
    assert!(out.contains("FAILED: 2 problem(s)"), "{out}");

    std::fs::write(
        dir.join("broken.rhai"),
        "let s = suite(\"x\");\nlet case = 1;\ns\n",
    )
    .unwrap();
    let (code, out) = apitest(&dir, &["check", "broken.rhai"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("broken.rhai") && out.contains("reserved"),
        "{out}"
    );
}

/// Pinning moves version and hash to the spec file, keeps the recorded usage,
/// and refuses to write while the lockfile records something the spec lacks.
#[test]
fn pin_moves_the_lock_to_the_spec_without_a_run() {
    let dir = project("pin");
    let demo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo");
    std::fs::copy(demo.join("specs/billing-1.1.yaml"), dir.join("spec.yaml")).unwrap();
    let lock = || std::fs::read_to_string(dir.join("apitest.lock.nova")).unwrap();
    let before = lock();

    let (code, out) = apitest(&dir, &["contract", "pin"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("billing: op 'createInvoice' records status 500"),
        "{out}"
    );
    assert_eq!(lock(), before, "nothing is written on failure");

    let (code, out) = apitest(&dir, &["contract", "pin", "billing", "--prune"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("billing: v1.0.0 → v1.1.0"), "{out}");
    let after = lock();
    assert!(
        after.contains("version: 1.1.0") && !after.contains("500"),
        "{after}"
    );
    assert!(
        after.contains("request_fields: [amount, currency]"),
        "{after}"
    );
    assert!(after.contains("statuses: [200, 404]"), "{after}");

    let (code, out) = apitest(&dir, &["contract", "pin", "nope"]);
    assert_eq!(code, Some(2), "{out}");

    let (code, out) = apitest(&dir, &["check", "s.rhai"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("FAILED: 1 problem(s)"), "{out}");
}

/// Without `--lockfile`, both commands use the `lockfile:` the project config
/// names, resolved against the config, as `apitest run` does.
#[test]
fn check_and_pin_use_the_configured_lockfile() {
    let dir = project("configured");
    std::fs::create_dir_all(dir.join("locks")).unwrap();
    let lock = std::fs::read_to_string(dir.join("apitest.lock.nova"))
        .unwrap()
        .replace("spec.yaml", "../spec.yaml");
    std::fs::write(dir.join("locks/api.lock.nova"), lock).unwrap();
    std::fs::remove_file(dir.join("apitest.lock.nova")).unwrap();
    std::fs::write(dir.join("apitest.nova"), "lockfile: locks/api.lock.nova\n").unwrap();

    let (code, out) = apitest_bare(&dir, &["check", "s.rhai"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("op 'createInvoice' records status 500"),
        "{out}"
    );

    let (code, out) = apitest_bare(&dir, &["contract", "pin"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("billing: op 'createInvoice' records status 500"),
        "{out}"
    );
}
