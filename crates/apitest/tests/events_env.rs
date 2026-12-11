//! Checks `APITEST_EVENTS`: a harness process connects to the listener it
//! names, sends the token line and its events, masked, and runs on when the
//! listener goes away.
//!
//! The target plays two parts. Started by cargo, its tests listen on a
//! socket and start the same binary again as a child (`EVENTS_CHILD` set)
//! with `APITEST_EVENTS` pointing there.

use std::io::{BufRead as _, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use apitest::harness::Plan;
use apitest::prelude::*;

/// The token every test uses.
const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// A secret the child logs.
const SECRET: &str = "hunter2-secret-value";

/// The child's plan: one test logs a secret, one looks for the variable,
/// and with `EVENTS_WAIT` one logs on after the listener left.
fn child() -> Plan {
    let cfg = RunConfig::new("http://127.0.0.1:1");
    cfg.redactor.secret(SECRET);
    let mut suite = Suite::new("child")
        .test("logs a secret", |cx| async move {
            cx.log(format!("the secret is {SECRET}"));
            Ok(())
        })
        .test("sees no APITEST_EVENTS", |_cx| async {
            ensure!(std::env::var_os("APITEST_EVENTS").is_none());
            Ok(())
        });
    if let Some(closed) = std::env::var_os("EVENTS_WAIT") {
        let closed = PathBuf::from(closed);
        suite = suite.test("logs after the listener left", move |cx| {
            let closed = closed.clone();
            async move {
                let start = Instant::now();
                while !closed.exists() {
                    ensure!(
                        start.elapsed() < Duration::from_secs(30),
                        "no listener close"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }

                for i in 0..20 {
                    cx.log(format!("line {i}"));
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }

                Ok(())
            }
        });
    }

    Plan::new(cfg).suite(suite)
}

/// Serves one connection from `accept` on a thread: reads every line, or
/// with `closed` only two, then hangs up and creates that file.
fn serve(
    accept: impl FnOnce() -> std::io::Result<Box<dyn Read + Send>> + Send + 'static,
    closed: Option<PathBuf>,
) -> mpsc::Receiver<Vec<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let Ok(conn) = accept() else { return };
        let lines = BufReader::new(conn).lines().map_while(Result::ok);
        let lines: Vec<String> = match &closed {
            Some(_) => lines.take(2).collect(),
            None => lines.collect(),
        };
        // Hung up: the child's wait for this file then ends.
        if let Some(closed) = closed {
            let _ = std::fs::write(closed, "");
        }

        let _ = tx.send(lines);
    });
    rx
}

/// Accepts one TCP connection on a new loopback port: its `APITEST_EVENTS`
/// value and what the listener read.
fn tcp(closed: Option<PathBuf>) -> Result<(String, mpsc::Receiver<Vec<String>>)> {
    let l = TcpListener::bind("127.0.0.1:0")?;
    let value = format!("tcp:{}#{TOKEN}", l.local_addr()?);
    let rx = serve(
        move || Ok(Box::new(l.accept()?.0) as Box<dyn Read + Send>),
        closed,
    );
    Ok((value, rx))
}

/// Runs the child with `APITEST_EVENTS=value` and the extra environment
/// `env`. Variables of an outer nextest run don't reach it.
fn run(value: &str, env: &[(&str, &Path)]) -> Result<Output> {
    Ok(Command::new(std::env::current_exe()?)
        .env("EVENTS_CHILD", "1")
        .env("APITEST_EVENTS", value)
        .env_remove("NEXTEST_RUN_ID")
        .env_remove("APITEST_JUNIT")
        .envs(env.iter().copied())
        .output()?)
}

/// The lines the listener read, waiting at most 30 s.
fn received(rx: &mpsc::Receiver<Vec<String>>) -> Result<Vec<String>> {
    rx.recv_timeout(Duration::from_secs(30))
        .context("the listener got no connection")
}

/// Checks a whole stream: the token line, `RunStarted` … `RunFinished` of a
/// passed run, and the secret masked.
fn check_stream(out: &Output, lines: &[String]) -> Result<()> {
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    ensure!(
        lines.first().map(String::as_str) == Some(TOKEN),
        "{lines:?}"
    );

    let events = lines[1..]
        .iter()
        .map(|l| serde_json::from_str(l))
        .collect::<Result<Vec<serde_json::Value>, _>>()?;
    let kind = |e: Option<&serde_json::Value>| e.map(|e| e["event"].clone());
    ensure!(
        kind(events.first()) == Some("run_started".into()),
        "{lines:?}"
    );
    ensure!(
        kind(events.last()) == Some("run_finished".into()),
        "{lines:?}"
    );
    ensure!(
        events.last().unwrap()["outcome"]["status"] == "passed",
        "{lines:?}"
    );

    ensure!(!lines.iter().any(|l| l.contains(SECRET)), "{lines:?}");
    ensure!(
        events
            .iter()
            .any(|e| e["event"] == "log" && e["line"] == "the secret is ***"),
        "{lines:?}"
    );
    Ok(())
}

/// A scratch directory, removed when the test ends.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Scratch {
    /// A new, empty scratch directory named `name` and the process id.
    fn new(name: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        Ok(Scratch(dir))
    }
}

/// The tests of the driving part.
fn driver() -> Suite {
    let suite = Suite::new("events_env")
        .test("streams to a tcp listener", |_cx| async {
            let (value, rx) = tcp(None)?;
            let out = run(&value, &[])?;
            check_stream(&out, &received(&rx)?)
        })
        .test("fails at startup when nobody listens", |_cx| async {
            let addr = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
            let out = run(&format!("tcp:{addr}#{TOKEN}"), &[])?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            ensure!(!out.status.success(), "{stderr}");
            ensure!(stderr.contains("APITEST_EVENTS"), "{stderr}");
            ensure!(stderr.contains(&format!("tcp:{addr}")), "{stderr}");
            ensure!(!stderr.contains(TOKEN), "{stderr}");
            Ok(())
        })
        .test("rejects a malformed value", |_cx| async {
            let out = run("tcp:127.0.0.1:1#not-a-token", &[])?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            ensure!(!out.status.success(), "{stderr}");
            ensure!(stderr.contains("APITEST_EVENTS"), "{stderr}");
            Ok(())
        })
        .test("runs on when the listener leaves", |_cx| async {
            let s = Scratch::new("apitest-events-leave")?;
            let closed = s.0.join("closed");
            let (value, rx) = tcp(Some(closed.clone()))?;
            let out = run(&value, &[("EVENTS_WAIT", &closed)])?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            ensure!(out.status.success(), "{stderr}");
            ensure!(received(&rx)?.len() == 2);
            let gone = stderr.lines().filter(|l| l.contains("is gone")).count();
            ensure!(gone == 1, "{stderr}");
            Ok(())
        });

    with_unix(suite)
}

/// `suite` with the test of a Unix socket listener (Unix only).
#[cfg(unix)]
fn with_unix(suite: Suite) -> Suite {
    suite.test(
        "streams to a unix socket with a # in its path",
        |_cx| async {
            use std::os::unix::net::UnixListener;

            let s = Scratch::new("apitest-events#unix")?;
            let path = s.0.join("ev.sock");
            let l = UnixListener::bind(&path)?;
            let rx = serve(
                move || Ok(Box::new(l.accept()?.0) as Box<dyn Read + Send>),
                None,
            );
            let out = run(&format!("unix:{}#{TOKEN}", path.display()), &[])?;
            check_stream(&out, &received(&rx)?)
        },
    )
}

/// `suite` as it is: no Unix sockets here.
#[cfg(not(unix))]
fn with_unix(suite: Suite) -> Suite {
    suite
}

fn main() {
    apitest::harness::main(|| async {
        Ok(if std::env::var_os("EVENTS_CHILD").is_some() {
            child()
        } else {
            Plan::new(RunConfig::new("http://127.0.0.1:1")).suite(driver())
        })
    })
}
