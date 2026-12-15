//! Checks `Plan::setup` and `Plan::teardown`: once per run with `cargo test`,
//! once per nextest run across its processes, and on their own with
//! `APITEST_PHASE`.
//!
//! The target plays two parts. Started by cargo, its tests start the same
//! binary again as a child (`RUN_HOOKS_DIR` set) in a scratch directory. The
//! child has run hooks and one test, and each of them appends a line to
//! `log.txt` there.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail, ensure};
use apitest::harness::Plan;
use apitest::prelude::*;

/// Appends `line` to the log of the scratch directory `dir`.
fn log(dir: &Path, line: &str) -> Result<()> {
    use std::io::Write as _;

    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("log.txt"))?;
    writeln!(f, "{line}")?;
    Ok(())
}

/// The child's plan: a setup and a teardown hook and one test, all logging.
/// `RUN_HOOKS_FAIL` makes the setup fail after it logged. `RUN_HOOKS_HOLD`
/// makes the test wait after it logged, until [`release`] exists.
fn child(dir: &Path) -> Plan {
    let (setup, teardown, test) = (dir.to_path_buf(), dir.to_path_buf(), dir.to_path_buf());
    let suite = Suite::new("child").test("runs", move |_cx| {
        let dir = test.clone();
        async move {
            log(&dir, "test")?;
            if std::env::var_os("RUN_HOOKS_HOLD").is_some() {
                wait_for(|| dir.join("release").exists())?;
            }

            Ok(())
        }
    });

    Plan::new(RunConfig::new("http://127.0.0.1:1"))
        .state_dir(dir.join("state"))
        .setup("seed", move || {
            let dir = setup.clone();
            async move {
                log(&dir, "setup")?;
                if std::env::var_os("RUN_HOOKS_FAIL").is_some() {
                    bail!("no database");
                }

                Ok(())
            }
        })
        .teardown("unseed", move || {
            let dir = teardown.clone();
            async move { log(&dir, "teardown") }
        })
        .suite(suite)
}

/// Polls `done` every 20 ms for at most 30 s.
///
/// # Errors
///
/// Fails when `done` is still false after 30 s.
fn wait_for(done: impl Fn() -> bool) -> Result<()> {
    for _ in 0..1500 {
        if done() {
            return Ok(());
        }

        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    bail!("gave up waiting after 30 s")
}

/// A scratch directory, removed when the test ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Scratch {
    /// A new, empty scratch directory for the test `name`.
    fn new(name: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("apitest-hooks-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Scratch(dir))
    }

    /// Runs the child with the extra environment `env` and returns whether it
    /// succeeded. Variables of an outer nextest run don't reach it.
    fn run(&self, env: &[(&str, &str)]) -> Result<bool> {
        Ok(self.child(env)?.output()?.status.success())
    }

    /// The child command with the extra environment `env`, not started yet.
    fn child(&self, env: &[(&str, &str)]) -> Result<Command> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.env("RUN_HOOKS_DIR", &self.0)
            .env_remove("NEXTEST_RUN_ID")
            .env_remove("APITEST_JUNIT")
            .envs(env.iter().copied())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        Ok(cmd)
    }

    /// What the child logged so far, lines joined with a space.
    fn log(&self) -> String {
        std::fs::read_to_string(self.0.join("log.txt"))
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Whether a setup is recorded.
    fn has_state(&self) -> bool {
        self.0.join("state/state.json").exists()
    }
}

/// While a process of nextest run `one` still runs a test, run `two` must
/// not tear down the setup of `one`. Once `one` has ended, it does.
fn live_nextest_run() -> Result<()> {
    let s = Scratch::new("live")?;
    let mut live = s
        .child(&[("NEXTEST_RUN_ID", "one"), ("RUN_HOOKS_HOLD", "1")])?
        .spawn()?;
    let checked = (|| {
        wait_for(|| s.log() == "setup test")?;
        ensure!(!s.run(&[("NEXTEST_RUN_ID", "two")])?);
        ensure!(s.log() == "setup test", "{}", s.log());
        Ok(())
    })();
    std::fs::write(s.0.join("release"), "")?;
    ensure!(live.wait()?.success());
    checked?;

    ensure!(s.run(&[("NEXTEST_RUN_ID", "two")])?);
    ensure!(s.log() == "setup test teardown setup test", "{}", s.log());
    Ok(())
}

/// The tests of the driving part.
fn driver() -> Suite {
    Suite::new("run_hooks")
        .test("cargo test sets up and tears down once", |_cx| async {
            let s = Scratch::new("plain")?;
            ensure!(s.run(&[])?);
            ensure!(s.log() == "setup test teardown", "{}", s.log());
            ensure!(!s.has_state());
            Ok(())
        })
        .test(
            "a failed setup skips the tests and tears down",
            |_cx| async {
                let s = Scratch::new("fail")?;
                ensure!(!s.run(&[("RUN_HOOKS_FAIL", "1")])?);
                ensure!(s.log() == "setup teardown", "{}", s.log());
                ensure!(!s.has_state());
                Ok(())
            },
        )
        .test("a nextest run sets up in its first process", |_cx| async {
            let s = Scratch::new("nextest")?;
            ensure!(s.run(&[("NEXTEST_RUN_ID", "one")])?);
            ensure!(s.run(&[("NEXTEST_RUN_ID", "one")])?);
            ensure!(s.log() == "setup test test", "{}", s.log());
            ensure!(s.has_state());

            // The next run finds the setup of the last one and cleans up first.
            ensure!(s.run(&[("NEXTEST_RUN_ID", "two")])?);
            ensure!(
                s.log() == "setup test test teardown setup test",
                "{}",
                s.log()
            );

            ensure!(s.run(&[("APITEST_PHASE", "teardown")])?);
            ensure!(s.log().ends_with("test teardown"), "{}", s.log());
            ensure!(!s.has_state());
            Ok(())
        })
        .test(
            "a second run does not tear down under a live nextest run",
            |_cx| async { live_nextest_run() },
        )
        .test("a setup phase is reused and left alone", |_cx| async {
            let s = Scratch::new("phase")?;
            ensure!(s.run(&[("APITEST_PHASE", "setup")])?);
            ensure!(s.run(&[])?);
            ensure!(s.log() == "setup test", "{}", s.log());
            ensure!(s.has_state());
            ensure!(!s.run(&[("APITEST_PHASE", "sideways")])?);
            Ok(())
        })
}

fn main() {
    apitest::harness::main(|| async {
        Ok(match std::env::var_os("RUN_HOOKS_DIR") {
            Some(dir) => child(Path::new(&dir)),
            None => Plan::new(RunConfig::new("http://127.0.0.1:1")).suite(driver()),
        })
    })
}
