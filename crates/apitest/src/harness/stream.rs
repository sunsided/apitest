//! `APITEST_EVENTS`: the run's events, sent to a listener such as
//! `apitest tui --cargo`.
//!
//! The value is `unix:<path>#<token>` (Unix only) or
//! `tcp:127.0.0.1:<port>#<token>`. The connection carries the token as its
//! first line, then the events as ndjson, `RunStarted` to `RunFinished`.

use std::fmt;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::PathBuf;
use std::thread::JoinHandle;

use anyhow::{Context as _, Result, anyhow, bail, ensure};

use crate::events::{EventSink, write_ndjson};

/// The variable's name.
const VAR: &str = "APITEST_EVENTS";

/// Where to send the events, and the token that proves the listener asked.
#[derive(Debug, PartialEq)]
pub(super) struct Target {
    /// The listener's address.
    addr: Addr,
    /// 32 lowercase hex characters, sent as the first line.
    token: String,
}

/// A listener's address.
#[derive(Debug, PartialEq)]
enum Addr {
    /// A Unix socket file.
    #[cfg(unix)]
    Unix(PathBuf),
    /// A loopback TCP port.
    Tcp(SocketAddr),
}

impl fmt::Display for Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Addr::Unix(p) => write!(f, "unix:{}", p.display()),
            Addr::Tcp(a) => write!(f, "tcp:{a}"),
        }
    }
}

/// Takes `APITEST_EVENTS` out of the process environment, so no process the
/// tests start inherits it, and parses it; `None` when it is not set.
///
/// Call it before any thread starts: removing a variable races with threads
/// that read the environment.
///
/// # Errors
///
/// Fails, naming the variable, when the value is malformed.
pub(super) fn take() -> Result<Option<Target>> {
    let Some(value) = std::env::var_os(VAR) else {
        return Ok(None);
    };

    remove_var();
    let value = value
        .into_string()
        .map_err(|_| anyhow!("{VAR} is not valid UTF-8"))?;
    parse(&value).map(Some)
}

/// Removes `APITEST_EVENTS` from the process environment.
#[expect(
    unsafe_code,
    reason = "removing a variable is unsafe since edition 2024"
)]
fn remove_var() {
    // SAFETY: called first thing in `harness::main`, before the harness
    // starts its runtime or any other thread, so no thread reads the
    // environment meanwhile.
    unsafe { std::env::remove_var(VAR) }
}

/// Parses the value of `APITEST_EVENTS`. The token is everything after the
/// last `#`, so a path may contain `#`.
fn parse(value: &str) -> Result<Target> {
    let expected = "expected `unix:<path>#<token>` or `tcp:127.0.0.1:<port>#<token>`";
    let (addr, token) = value
        .rsplit_once('#')
        .ok_or_else(|| anyhow!("{VAR} has no `#<token>`; {expected}"))?;
    ensure!(
        token.len() == 32
            && token
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "{VAR}: the token after the last `#` must be 32 lowercase hex characters"
    );

    let addr = match addr.split_once(':') {
        #[cfg(unix)]
        Some(("unix", path)) if !path.is_empty() => Addr::Unix(path.into()),
        Some(("tcp", a)) => {
            let a: SocketAddr = a
                .parse()
                .with_context(|| format!("{VAR}: `{a}` is not an address with a port"))?;
            ensure!(
                a.ip().is_loopback(),
                "{VAR}: `{a}` is not a loopback address"
            );
            Addr::Tcp(a)
        }
        _ => bail!("{VAR}: unsupported address `{addr}`; {expected}"),
    };

    Ok(Target {
        addr,
        token: token.to_string(),
    })
}

/// The thread that writes the events to the listener. Dropping it waits for
/// the thread, which ends after `RunFinished`, once the listener is gone, or
/// once the last clone of the sink is dropped.
pub(super) struct Writer(Option<JoinHandle<()>>);

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

/// Connects to `target`, sends the token line and starts the thread that
/// writes the sink's events there.
///
/// When a write fails (the listener quit), the thread logs one line to
/// stderr and ends; the sink then sends nothing more.
///
/// # Errors
///
/// Fails, naming the variable and the address, when the listener can't be
/// reached.
pub(super) fn connect(target: &Target) -> Result<(EventSink, Writer)> {
    let addr = target.addr.to_string();
    let opened = match &target.addr {
        #[cfg(unix)]
        Addr::Unix(p) => UnixStream::connect(p).map(|s| Box::new(s) as Box<dyn Write + Send>),
        Addr::Tcp(a) => TcpStream::connect(a).map(|s| Box::new(s) as Box<dyn Write + Send>),
    };
    let mut out = opened.with_context(|| format!("{VAR}: connecting to {addr}"))?;
    writeln!(out, "{}", target.token).with_context(|| format!("{VAR}: writing to {addr}"))?;

    let (sink, rx) = EventSink::new();
    let thread = std::thread::spawn(move || {
        if let Err(e) = write_ndjson(rx, out) {
            eprintln!(
                "apitest: the {VAR} listener at {addr} is gone ({e}); sending no more events"
            );
        }
    });
    Ok((sink, Writer(Some(thread))))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid token.
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[cfg(unix)]
    #[test]
    fn unix_with_a_hash_in_the_path() {
        let t = parse(&format!("unix:/tmp/a#b/ev.sock#{TOKEN}")).unwrap();
        assert_eq!(t.addr, Addr::Unix("/tmp/a#b/ev.sock".into()));
        assert_eq!(t.token, TOKEN);
    }

    #[test]
    fn tcp_on_loopback() {
        let t = parse(&format!("tcp:127.0.0.1:4711#{TOKEN}")).unwrap();
        assert_eq!(t.addr, Addr::Tcp("127.0.0.1:4711".parse().unwrap()));
        assert_eq!(t.addr.to_string(), "tcp:127.0.0.1:4711");
    }

    #[test]
    fn rejects_bad_tokens() {
        for token in ["", "0123", &TOKEN.to_uppercase(), &format!("{TOKEN}0")] {
            let e = parse(&format!("tcp:127.0.0.1:1#{token}")).unwrap_err();
            assert!(e.to_string().contains("APITEST_EVENTS"), "{e}");
            assert!(e.to_string().contains("32 lowercase hex"), "{e}");
        }

        let e = parse("tcp:127.0.0.1:1").unwrap_err();
        assert!(e.to_string().contains("APITEST_EVENTS"), "{e}");
    }

    #[test]
    fn rejects_other_addresses() {
        for addr in ["fifo:/tmp/x", "tcp:10.0.0.1:80", "tcp:127.0.0.1", "unix:"] {
            let e = parse(&format!("{addr}#{TOKEN}")).unwrap_err();
            assert!(e.to_string().starts_with("APITEST_EVENTS"), "{addr}: {e}");
        }
    }
}
