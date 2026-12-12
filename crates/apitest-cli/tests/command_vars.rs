//! `vars:` commands through the real binary: trust, `APITEST_TRUST_COMMANDS`
//! and precedence, with the trust file in a temporary config directory.
#![cfg(unix)]

use std::path::Path;
use std::process::Output;

/// A project whose `CV_TOKEN` comes from `./mint`, which leaves a `ran`
/// file, and a Rhai suite that prints the variable; plus a config directory.
fn project() -> (tempfile::TempDir, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let nova = "vars:\n  CV_TOKEN:\n    command: [sh, ./mint]\nsuites:\n  - s.rhai\n";
    std::fs::write(dir.path().join("apitest.nova"), nova).unwrap();
    std::fs::write(
        dir.path().join("mint"),
        "touch ran\necho tok-from-command-1\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("s.rhai"),
        r#"
        let s = suite("s");
        s.test("prints", |cx| { print("token=" + cx.env("CV_TOKEN")); });
        s
        "#,
    )
    .unwrap();
    (dir, tempfile::tempdir().unwrap())
}

/// Runs `apitest <args>` in `dir` with `config` as the config directory,
/// `CV_TOKEN` and `APITEST_TRUST_COMMANDS` unset unless `env` sets them.
fn apitest(dir: &Path, config: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_apitest"))
        .current_dir(dir)
        .args(args)
        .env("XDG_CONFIG_HOME", config)
        .env_remove("CV_TOKEN")
        .env_remove("APITEST_TRUST_COMMANDS")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

/// The process's stderr and stdout as text.
fn text(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned() + &String::from_utf8_lossy(&o.stdout)
}

/// Untrusted, the command does not run and the run stops with the hint;
/// `apitest trust --yes` lets it run, and its value is masked.
#[test]
fn untrusted_until_trusted() {
    let (p, config) = project();
    let o = apitest(p.path(), config.path(), &["run"], &[]);
    let out = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}");
    assert!(
        out.contains("CV_TOKEN (untrusted command: run `apitest trust`)"),
        "{out}"
    );
    assert!(!p.path().join("ran").exists());

    let o = apitest(p.path(), config.path(), &["trust"], &[]);
    assert!(text(&o).contains("--yes"), "{}", text(&o));
    let o = apitest(p.path(), config.path(), &["trust", "--yes"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    assert!(config.path().join("apitest/trust.json").is_file());

    let o = apitest(p.path(), config.path(), &["run"], &[]);
    let out = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(p.path().join("ran").exists());
    assert!(out.contains("token=***"), "{out}");
    assert!(!out.contains("tok-from-command-1"), "{out}");
}

/// `APITEST_TRUST_COMMANDS=1` runs the command without a trust file.
#[test]
fn trust_env_runs_every_command() {
    let (p, config) = project();
    let o = apitest(
        p.path(),
        config.path(),
        &["run"],
        &[("APITEST_TRUST_COMMANDS", "1")],
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    assert!(p.path().join("ran").exists());
    assert!(!config.path().join("apitest").exists());
}

/// An exported variable wins, and the command never runs.
#[test]
fn exported_variable_overrides_the_command() {
    let (p, config) = project();
    let env = [("APITEST_TRUST_COMMANDS", "1"), ("CV_TOKEN", "from-env")];
    let o = apitest(p.path(), config.path(), &["run"], &env);
    let out = text(&o);
    assert_eq!(o.status.code(), Some(0), "{out}");
    assert!(out.contains("token=from-env"), "{out}");
    assert!(!p.path().join("ran").exists());
}

/// `apitest call` ignores `requires:`, so an untrusted command's variable is
/// only missing there: the call goes on (and fails to connect).
#[test]
fn call_is_not_stopped_by_an_untrusted_command() {
    let (p, config) = project();
    let nova = std::fs::read_to_string(p.path().join("apitest.nova")).unwrap();
    let nova = format!("{nova}services:\n  hub: http://127.0.0.1:9\n");
    std::fs::write(p.path().join("apitest.nova"), nova).unwrap();
    let o = apitest(p.path(), config.path(), &["call", "hub", "GET", "/"], &[]);
    let out = text(&o);
    assert!(!out.contains("untrusted command"), "{out}");
    assert!(!out.contains("missing required"), "{out}");
    assert!(!p.path().join("ran").exists());
}

/// A trust file from an older apitest, whose pins covered more, is no crash:
/// the command is untrusted with the hint, and trusting again fixes it.
#[test]
fn older_trust_file_asks_for_trust_again() {
    let (p, config) = project();
    let root = std::fs::canonicalize(p.path()).unwrap();
    // Through serde_json: a Windows path's backslashes need escaping.
    let old = serde_json::json!({ root.to_string_lossy(): ["ab".repeat(32)] }).to_string();
    std::fs::create_dir_all(config.path().join("apitest")).unwrap();
    std::fs::write(config.path().join("apitest/trust.json"), old).unwrap();
    let o = apitest(p.path(), config.path(), &["run"], &[]);
    let out = text(&o);
    assert_eq!(o.status.code(), Some(2), "{out}");
    assert!(
        out.contains("CV_TOKEN (untrusted command: run `apitest trust`)"),
        "{out}"
    );

    let o = apitest(p.path(), config.path(), &["trust", "--yes"], &[]);
    assert!(o.status.success(), "{}", text(&o));
    let o = apitest(p.path(), config.path(), &["run"], &[]);
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
}

/// `apitest trust --help` says what trust does not pin.
#[test]
fn trust_help_says_scripts_are_not_pinned() {
    let (p, config) = project();
    let o = apitest(p.path(), config.path(), &["trust", "--help"], &[]);
    // Clap wraps the help to the terminal width.
    let out = text(&o).split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        out.contains("Scripts and programs the commands call are not pinned"),
        "{out}"
    );
}
