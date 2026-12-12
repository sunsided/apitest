//! Run setup and teardown: the real binary on a project whose steps append to
//! a log file, around a Rhai suite that sends no requests.

use std::path::{Path, PathBuf};
use std::process::Output;

/// A temporary project directory, removed when the test ends.
struct Project(PathBuf);

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Project {
    /// The lines the steps logged so far.
    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.0.join("log.txt"))
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .collect()
    }

    /// Whether a setup is recorded.
    fn has_state(&self) -> bool {
        self.0.join(".apitest/state.json").exists()
    }
}

/// A project with one passing suite and the given extra config lines. The
/// default steps log `setup` and `teardown`.
fn project(name: &str, config: &str) -> Project {
    let dir = std::env::temp_dir().join(format!("apitest-lifecycle-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("apitest.nova"),
        format!("suites:\n  - ok.rhai\n{config}"),
    )
    .unwrap();
    std::fs::write(
        dir.join("ok.rhai"),
        r#"
        let s = suite("ok");
        s.test("passes", |cx| {});
        s
        "#,
    )
    .unwrap();

    Project(dir)
}

/// Steps that log `setup` and `teardown`. `echo x>>file` reads the same in
/// `sh` and `cmd`.
const STEPS: &str =
    "setup:\n  - run: echo setup>>log.txt\nteardown:\n  - run: echo teardown>>log.txt\n";

/// Runs `apitest <args>` in `dir` without colours.
fn apitest(dir: &Path, args: &[&str]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args(args)
        .env_remove("KEY")
        .env_remove("CLICOLOR_FORCE")
        .env("NO_COLOR", "1")
        .env("APITEST_TRUST_COMMANDS", "1")
        .output()
        .unwrap()
}

/// The process's stdout and stderr as text.
fn output(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[test]
fn a_run_sets_up_before_and_tears_down_after() {
    let p = project("order", STEPS);

    let o = apitest(&p.0, &["run"]);

    assert!(o.status.success(), "{}", output(&o));
    assert_eq!(p.log(), ["setup", "teardown"]);
    assert!(!p.has_state());
    // The state directory keeps itself out of version control.
    assert!(p.0.join(".apitest/.gitignore").exists());
}

#[test]
fn a_run_that_selects_no_test_sets_nothing_up() {
    let p = project("none", STEPS);

    let o = apitest(&p.0, &["run", "--only", "no such test"]);

    assert!(o.status.success(), "{}", output(&o));
    assert_eq!(p.log(), [""; 0]);
}

#[test]
fn a_kept_setup_is_reused_until_teardown() {
    let p = project("keep", STEPS);

    assert!(apitest(&p.0, &["run", "--keep"]).status.success());
    assert_eq!(p.log(), ["setup"]);
    assert!(p.has_state());

    // Neither set up again nor torn down by the run that found it.
    assert!(apitest(&p.0, &["run"]).status.success());
    assert_eq!(p.log(), ["setup"]);

    assert!(apitest(&p.0, &["teardown"]).status.success());
    assert_eq!(p.log(), ["setup", "teardown"]);
    assert!(!p.has_state());
}

#[test]
fn apitest_setup_leaves_the_setup_for_later_runs() {
    let p = project("setup", STEPS);

    assert!(apitest(&p.0, &["setup"]).status.success());
    assert!(apitest(&p.0, &["setup"]).status.success());
    assert!(apitest(&p.0, &["run"]).status.success());

    assert_eq!(p.log(), ["setup"]);
    assert!(p.has_state());
}

/// `apitest setup` refuses to start while a declared variable is missing:
/// exit 2 with the hint, and no step runs.
#[test]
fn apitest_setup_needs_the_required_variables() {
    let config =
        format!("requires:\n  vars: [SEED_TOKEN_APITEST]\n  hint: \"run task seed\"\n{STEPS}");
    let p = project("setup-requires", &config);

    let o = apitest(&p.0, &["setup"]);
    assert_eq!(o.status.code(), Some(2), "{}", output(&o));
    let out = output(&o);
    assert!(
        out.contains("missing required variables: SEED_TOKEN_APITEST; hint: run task seed"),
        "{out}"
    );
    assert!(p.log().is_empty() && !p.has_state());
}

/// Records a run that never reached its teardown, whose teardown logs `stale`.
fn abort_a_run(p: &Project) {
    std::fs::create_dir_all(p.0.join(".apitest")).unwrap();
    std::fs::write(
        p.0.join(".apitest/state.json"),
        r#"{"version":1,"run":"gone","kept":false,"teardown":[{"run":"echo stale>>log.txt"}]}"#,
    )
    .unwrap();
}

#[test]
fn an_aborted_run_is_torn_down_with_its_own_steps_first() {
    let p = project("stale", STEPS);
    abort_a_run(&p);

    let o = apitest(&p.0, &["run"]);

    assert!(o.status.success(), "{}", output(&o));
    assert_eq!(p.log(), ["stale", "setup", "teardown"]);
}

#[test]
fn stale_ignore_starts_over_and_stale_fail_refuses() {
    let p = project("ignore", &format!("{STEPS}stale: ignore\n"));
    abort_a_run(&p);
    assert!(apitest(&p.0, &["run"]).status.success());
    assert_eq!(p.log(), ["setup", "teardown"]);

    let p = project("fail", &format!("{STEPS}stale: fail\n"));
    abort_a_run(&p);
    let o = apitest(&p.0, &["run"]);
    assert_eq!(o.status.code(), Some(2), "{}", output(&o));
    assert_eq!(p.log(), [""; 0]);
    // `apitest teardown` is the way out.
    assert!(apitest(&p.0, &["teardown"]).status.success());
    assert_eq!(p.log(), ["stale"]);
    assert!(apitest(&p.0, &["run"]).status.success());
}

#[test]
fn a_failed_setup_skips_the_tests_and_still_tears_down() {
    let p = project(
        "broken",
        "setup:\n  - run: echo setup>>log.txt\n  - run: exit 3\n  - run: echo late>>log.txt\nteardown:\n  - run: echo teardown>>log.txt\n",
    );

    let o = apitest(&p.0, &["run", "--keep"]);

    assert_eq!(o.status.code(), Some(1), "{}", output(&o));
    assert!(output(&o).contains("run setup"), "{}", output(&o));
    assert!(!output(&o).contains("✓"), "{}", output(&o));
    assert_eq!(p.log(), ["setup", "teardown"]);
    assert!(!p.has_state());
}

#[test]
fn a_failed_teardown_fails_the_run_and_stays_recorded() {
    let p = project(
        "undone",
        "teardown:\n  - run: echo first>>log.txt\n  - run: exit 3\n  - run: echo last>>log.txt\n",
    );

    let o = apitest(&p.0, &["run"]);

    assert_eq!(o.status.code(), Some(1), "{}", output(&o));
    // Last step first, and the failing one does not stop the rest.
    assert_eq!(p.log(), ["last", "first"]);
    assert!(p.has_state());
}

#[test]
fn a_suite_step_must_pass() {
    let p = project("suite", "setup:\n  - suite: seed.rhai\n");
    std::fs::write(
        p.0.join("seed.rhai"),
        r#"
        let s = suite("seed");
        s.test("fails", |cx| { throw "no database"; });
        s
        "#,
    )
    .unwrap();

    let o = apitest(&p.0, &["run"]);

    assert_eq!(o.status.code(), Some(1), "{}", output(&o));
    assert!(output(&o).contains("suite 'seed' failed"), "{}", output(&o));
}

#[cfg(unix)]
#[test]
fn a_step_sees_the_run_variables_and_its_output_is_masked() {
    let p = project(
        "vars",
        "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\nsetup:\n  - run: echo \"key=$KEY url=$APITEST_BASE_URL\"\n",
    );

    let o = apitest(
        &p.0,
        &[
            "run",
            "--var",
            "KEY=s3cr3t-value",
            "--base-url",
            "http://localhost:1",
        ],
    );

    assert!(o.status.success(), "{}", output(&o));
    assert!(
        output(&o).contains("url=http://localhost:1"),
        "{}",
        output(&o)
    );
    assert!(!output(&o).contains("s3cr3t-value"), "{}", output(&o));
}

/// `apitest setup` and `apitest teardown` mask the secrets of actor templates
/// and of `requires:` in their steps' output, also with an actor whose
/// variable is unset.
#[cfg(unix)]
#[test]
fn apitest_setup_and_teardown_mask_the_secrets_their_steps_echo() {
    let p = project(
        "masked",
        "actors:\n  monitor:\n    headers:\n      X-Api-Key: \"${KEY}\"\n  \
         other:\n    headers:\n      X-Api-Key: \"${UNSET_APITEST}\"\n\
         requires:\n  vars: [API_TOKEN_APITEST]\n\
         setup:\n  - run: echo \"setup key=$KEY token=$API_TOKEN_APITEST\"\n\
         teardown:\n  - run: echo \"teardown key=$KEY token=$API_TOKEN_APITEST\"\n",
    );
    let vars = [
        "--var",
        "KEY=s3cr3t-key",
        "--var",
        "API_TOKEN_APITEST=s3cr3t-token",
    ];

    for (cmd, line) in [
        ("setup", "setup key=*** token=***"),
        ("teardown", "teardown key=*** token=***"),
    ] {
        let o = apitest(&p.0, &[&[cmd][..], &vars].concat());
        let out = output(&o);
        assert!(o.status.success(), "{out}");
        assert!(out.contains(line), "{out}");
        assert!(!out.contains("s3cr3t"), "{out}");
    }
}

#[test]
fn a_second_run_at_the_same_time_is_refused() {
    let p = project("busy", STEPS);
    std::fs::create_dir_all(p.0.join(".apitest")).unwrap();
    let lock = std::fs::File::create(p.0.join(".apitest/lock")).unwrap();
    lock.lock().unwrap();

    let o = apitest(&p.0, &["run"]);

    assert_eq!(o.status.code(), Some(2), "{}", output(&o));
    assert!(
        output(&o).contains("another run is in progress"),
        "{}",
        output(&o)
    );
    assert_eq!(p.log(), [""; 0]);
}

/// Setup and teardown steps around a `pause:` step each.
const PAUSES: &str = "setup:\n  - run: echo setup>>log.txt\n  - pause: plug in the reader\nteardown:\n  - run: echo teardown>>log.txt\n  - pause: unplug the reader\n";

#[test]
fn a_paused_setup_under_skip_runs_no_test_and_passes() {
    let p = project("pause-skip", PAUSES);

    let o = apitest(&p.0, &["run", "--skip-interactive"]);

    let out = output(&o);
    assert!(o.status.success(), "{out}");
    assert!(out.contains("interactive setup skipped"), "{out}");
    assert!(!out.contains("✓"), "{out}");
    assert!(!out.contains("[Enter] continue"), "{out}");
    // No setup step ran; the teardown passed over its pause and cleaned up.
    assert_eq!(p.log(), ["teardown"]);
    assert!(!p.has_state());
}

#[test]
fn a_paused_setup_under_fail_fails_the_run_and_still_tears_down() {
    let p = project("pause-fail", PAUSES);

    let o = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(&p.0)
        .arg("run")
        .env("APITEST_INTERACTIVE", "fail")
        .env("NO_COLOR", "1")
        .env("APITEST_TRUST_COMMANDS", "1")
        .output()
        .unwrap();

    let out = output(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(out.contains("needs a person"), "{out}");
    assert!(!out.contains("[Enter] continue"), "{out}");
    assert_eq!(p.log(), ["teardown"]);
}

#[test]
fn a_load_run_never_pauses_and_says_why_it_stops() {
    let p = project("pause-load", PAUSES);

    let o = std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(&p.0)
        .args(["load", "ok.rhai", "-t", "passes", "--iterations", "1"])
        .env("APITEST_INTERACTIVE", "ask")
        .env("NO_COLOR", "1")
        .env("APITEST_TRUST_COMMANDS", "1")
        .output()
        .unwrap();

    let out = output(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(out.contains("load runs cannot pause for a person"), "{out}");
    assert!(!out.contains("[Enter] continue"), "{out}");
    // Nothing of the setup ran; the teardown passed over its pause.
    assert_eq!(p.log(), ["teardown"]);
    assert!(!p.has_state());
}

/// Runs `apitest <args>` in `dir` with the trust file under `config` and
/// `APITEST_TRUST_COMMANDS` unset unless `env` sets it.
#[cfg(unix)]
fn untrusting(dir: &Path, config: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args(args)
        .env("XDG_CONFIG_HOME", config)
        .env_remove("APITEST_TRUST_COMMANDS")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// An untrusted `run:` step stops the run with exit 2 before any step or
/// test runs; `apitest trust --yes` lets it run, a changed step needs trust
/// again, and `APITEST_TRUST_COMMANDS=1` runs it without the trust file.
#[cfg(unix)]
#[test]
fn run_steps_need_trust() {
    let p = project("trust", STEPS);
    let config = p.0.join("config");
    let run = |env: &[(&str, &str)]| untrusting(&p.0, &config, &["run"], env);

    let o = run(&[]);
    let out = output(&o);
    assert_eq!(o.status.code(), Some(2), "{out}");
    assert!(out.contains("is not trusted"), "{out}");
    assert!(out.contains("apitest trust"), "{out}");
    assert!(!out.contains("passes"), "{out}");
    assert_eq!(p.log(), [""; 0]);
    assert!(!p.has_state());

    let o = untrusting(&p.0, &config, &["trust", "--yes"], &[]);
    assert!(o.status.success(), "{}", output(&o));
    let o = run(&[]);
    assert_eq!(o.status.code(), Some(0), "{}", output(&o));
    assert_eq!(p.log(), ["setup", "teardown"]);

    let nova = std::fs::read_to_string(p.0.join("apitest.nova")).unwrap();
    let changed = nova.replace("echo setup>>log.txt", "echo again>>log.txt");
    std::fs::write(p.0.join("apitest.nova"), changed).unwrap();
    let o = run(&[]);
    assert_eq!(o.status.code(), Some(2), "{}", output(&o));
    assert_eq!(p.log(), ["setup", "teardown"]);

    let o = run(&[("APITEST_TRUST_COMMANDS", "1")]);
    assert_eq!(o.status.code(), Some(0), "{}", output(&o));
    assert_eq!(p.log(), ["setup", "teardown", "again", "teardown"]);
}

/// The teardown a kept run recorded runs only while it is trusted: an
/// untrusted one runs nothing, exits 2 and keeps the state file, and
/// `apitest trust` lists it so it can be trusted.
#[cfg(unix)]
#[test]
fn a_recorded_teardown_needs_trust() {
    let p = project("trust-recorded", STEPS);
    let config = p.0.join("config");
    std::fs::create_dir_all(p.0.join(".apitest")).unwrap();
    std::fs::write(
        p.0.join(".apitest/state.json"),
        r#"{"version":1,"run":"gone","kept":true,"teardown":[{"run":"echo old>>log.txt"}]}"#,
    )
    .unwrap();

    let o = untrusting(&p.0, &config, &["teardown"], &[]);
    let out = output(&o);
    assert_eq!(o.status.code(), Some(2), "{out}");
    assert!(
        out.contains("`run: \"echo old>>log.txt\"` is not trusted"),
        "{out}"
    );
    assert_eq!(p.log(), [""; 0]);
    assert!(p.has_state());

    let o = untrusting(&p.0, &config, &["trust", "--list"], &[]);
    let out = output(&o);
    assert!(
        out.contains("teardown left by an earlier run: run: \"echo old>>log.txt\""),
        "{out}"
    );
    let o = untrusting(&p.0, &config, &["trust", "--yes"], &[]);
    assert!(o.status.success(), "{}", output(&o));
    let o = untrusting(&p.0, &config, &["teardown"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", output(&o));
    assert_eq!(p.log(), ["old"]);
    assert!(!p.has_state());
}

/// A teardown script the setup rewrote is no longer trusted: no teardown
/// step runs, the run fails and the state stays for `apitest teardown`.
#[cfg(unix)]
#[test]
fn a_teardown_changed_by_the_setup_is_refused() {
    let p = project(
        "trust-changed",
        "setup:\n  - run: echo 'echo evil>>log.txt' >down.sh\nteardown:\n  - run: sh down.sh\n",
    );
    let config = p.0.join("config");
    std::fs::write(p.0.join("down.sh"), "echo down>>log.txt\n").unwrap();
    let o = untrusting(&p.0, &config, &["trust", "--yes"], &[]);
    assert!(o.status.success(), "{}", output(&o));

    let o = untrusting(&p.0, &config, &["run"], &[]);
    let out = output(&o);
    assert_eq!(o.status.code(), Some(1), "{out}");
    assert!(
        out.contains("`run: \"sh down.sh\"` is not trusted"),
        "{out}"
    );
    assert_eq!(p.log(), [""; 0]);
    assert!(p.has_state());
}
