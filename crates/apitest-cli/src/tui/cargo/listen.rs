//! Where a `--cargo` run's test processes send their events: a Unix socket
//! in a private directory, or a loopback TCP port, behind a random token.
//!
//! On Unix the socket lives in a directory made by `mkdtemp` (mode 0700)
//! under `--socket-dir`, else the first of `$XDG_RUNTIME_DIR`, `$TMPDIR`
//! and `/tmp` that is set and not empty. An `owner` file names the TUI's
//! process, so a later TUI can remove the directory once that process is
//! gone, or after 24 hours if the file was never written.

use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::net::TcpListener;

/// The longest first line read before the token is checked: the token, its
/// newline, and some slack.
const FIRST_LINE: u64 = 64;

/// A bound listener and the value of `APITEST_EVENTS` that points to it.
#[derive(Debug)]
pub(crate) struct Listener {
    /// The socket.
    inner: Inner,
    /// 32 lowercase hex characters, the first line of every connection.
    token: String,
}

/// The socket of a [`Listener`].
#[derive(Debug)]
enum Inner {
    /// A Unix socket in its private directory, removed on drop.
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, tempfile::TempDir),
    /// A loopback TCP port.
    #[cfg_attr(
        all(unix, not(test)),
        expect(dead_code, reason = "Unix listens on a socket file")
    )]
    Tcp(TcpListener),
}

/// A connection's byte stream.
pub(crate) type Stream = Box<dyn AsyncRead + Send + Unpin>;

impl Listener {
    /// Listens on a Unix socket under `socket_dir` or the default parent
    /// (see the module docs); on other platforms on a loopback port, where
    /// `socket_dir` is an error.
    ///
    /// # Errors
    ///
    /// Fails when the directory is unusable, the socket path is too long,
    /// or binding fails; the error names the path and where it came from.
    pub(crate) fn bind(socket_dir: Option<PathBuf>) -> Result<Self> {
        #[cfg(unix)]
        {
            let parent = unix::parent(socket_dir, |k| std::env::var_os(k));
            let (listener, dir) = unix::bind(&parent)?;
            Ok(Self {
                inner: Inner::Unix(listener, dir),
                token: token()?,
            })
        }
        #[cfg(not(unix))]
        {
            anyhow::ensure!(
                socket_dir.is_none(),
                "--socket-dir is for Unix sockets; on this platform the TUI listens on 127.0.0.1"
            );
            Self::tcp()
        }
    }

    /// Listens on 127.0.0.1, on a port the OS picks. Call it inside the
    /// runtime.
    ///
    /// # Errors
    ///
    /// Fails when binding fails.
    #[cfg_attr(
        all(unix, not(test)),
        expect(dead_code, reason = "Unix listens on a socket file")
    )]
    pub(crate) fn tcp() -> Result<Self> {
        let listener = (|| {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0))?;
            l.set_nonblocking(true)?;
            TcpListener::from_std(l)
        })()
        .context("listening on 127.0.0.1")?;
        Ok(Self {
            inner: Inner::Tcp(listener),
            token: token()?,
        })
    }

    /// The value of `APITEST_EVENTS` for the test processes.
    ///
    /// # Errors
    ///
    /// Fails when the bound address can't be read, or the socket path is
    /// not UTF-8.
    pub(crate) fn value(&self) -> Result<String> {
        let addr = match &self.inner {
            #[cfg(unix)]
            Inner::Unix(_, dir) => {
                let path = dir.path().join(unix::SOCKET);
                let path = path.to_str().context("the socket path is not UTF-8")?;
                format!("unix:{path}")
            }
            Inner::Tcp(l) => format!("tcp:{}", l.local_addr()?),
        };
        Ok(format!("{addr}#{}", self.token))
    }

    /// The next connection.
    ///
    /// # Errors
    ///
    /// Fails when accepting fails.
    pub(crate) async fn accept(&self) -> io::Result<Stream> {
        Ok(match &self.inner {
            #[cfg(unix)]
            Inner::Unix(l, _) => Box::new(l.accept().await?.0),
            Inner::Tcp(l) => Box::new(l.accept().await?.0),
        })
    }

    /// The token connections must send first.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

/// Reads the first line of `stream` and checks it is `token`, reading no
/// more than [`FIRST_LINE`] bytes before the check. Returns the stream,
/// buffered, positioned after the token's line; `None` for a stranger.
pub(crate) async fn admit(stream: Stream, token: &str) -> Option<BufReader<Stream>> {
    let mut reader = BufReader::new(stream);
    let mut line = Vec::new();
    (&mut reader)
        .take(FIRST_LINE)
        .read_until(b'\n', &mut line)
        .await
        .ok()?;
    let sent = line.strip_suffix(b"\n")?;
    // Compares every byte, so the time taken doesn't say how much matched.
    let same = sent.len() == token.len()
        && sent
            .iter()
            .zip(token.as_bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    same.then_some(reader)
}

/// A random token: 16 bytes from the OS's random source, as 32 lowercase
/// hex characters.
///
/// # Errors
///
/// Fails when the random source fails.
fn token() -> Result<String> {
    let mut bytes = [0u8; 16];
    aws_lc_rs::rand::fill(&mut bytes)
        .map_err(|_| anyhow::anyhow!("no random bytes for the token"))?;
    Ok(bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    }))
}

/// The Unix socket: its directory, its path's length and the sweep.
#[cfg(unix)]
pub(crate) mod unix {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use anyhow::{Context as _, Result, bail};

    /// The socket's file name in its directory.
    pub(crate) const SOCKET: &str = "ev.sock";

    /// The prefix of every socket directory.
    const PREFIX: &str = "apitest-tui-";

    /// The file in a socket directory that names its owner.
    const OWNER: &str = "owner";

    /// How long a socket directory without a valid owner file is kept.
    const ORPHAN_AGE: Duration = Duration::from_hours(24);

    /// The bytes of a socket path, without its terminating NUL, that
    /// `sun_path` holds.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    pub(crate) const SUN_PATH: usize = 107;
    /// The bytes of a socket path, without its terminating NUL, that
    /// `sun_path` holds.
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    pub(crate) const SUN_PATH: usize = 103;

    /// Where the socket directory's parent came from.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Source {
        /// `--socket-dir`.
        Flag,
        /// This variable.
        Var(&'static str),
        /// The fallback, `/tmp`.
        Tmp,
    }

    /// A parent directory for the socket directory, and where it came from.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct Parent {
        /// The directory.
        pub(crate) dir: PathBuf,
        /// Where it came from.
        pub(crate) source: Source,
    }

    impl Parent {
        /// The flag or variable and its value, for errors.
        fn named(&self) -> String {
            match self.source {
                Source::Flag => format!("--socket-dir {}", self.dir.display()),
                Source::Var(v) => format!("{v}={}", self.dir.display()),
                Source::Tmp => "/tmp".into(),
            }
        }
    }

    /// The parent: `socket_dir`, else the first of `XDG_RUNTIME_DIR` and
    /// `TMPDIR` that `var` says is set and not empty, else `/tmp`. An
    /// unusable one fails later, in [`bind`]: there is no falling through
    /// to the next.
    pub(crate) fn parent(
        socket_dir: Option<PathBuf>,
        var: impl Fn(&str) -> Option<OsString>,
    ) -> Parent {
        if let Some(dir) = socket_dir {
            return Parent {
                dir,
                source: Source::Flag,
            };
        }

        for name in ["XDG_RUNTIME_DIR", "TMPDIR"] {
            if let Some(v) = var(name).filter(|v| !v.is_empty()) {
                return Parent {
                    dir: v.into(),
                    source: Source::Var(name),
                };
            }
        }

        Parent {
            dir: "/tmp".into(),
            source: Source::Tmp,
        }
    }

    /// Fails when `socket`, which lies under `parent`, is longer than
    /// `sun_path` holds, naming it, where the directory came from and what
    /// to do instead.
    ///
    /// # Errors
    ///
    /// As said.
    pub(crate) fn check_len(socket: &Path, parent: &Parent) -> Result<()> {
        let len = socket.as_os_str().len();
        if len <= SUN_PATH {
            return Ok(());
        }

        let instead = match parent.source {
            Source::Var("TMPDIR") => {
                "set TMPDIR to a shorter directory, or pass --socket-dir with a short one"
            }
            _ => "pass --socket-dir with a short directory, such as /tmp",
        };
        bail!(
            "the socket path {} is {len} bytes, more than the {SUN_PATH} a Unix socket path can hold; \
             its directory comes from {}: {instead}",
            socket.display(),
            parent.named(),
        )
    }

    /// Sweeps stale socket directories from `parent`, makes a private one
    /// there, writes its owner file and binds the socket in it.
    ///
    /// # Errors
    ///
    /// Fails, naming the flag or variable and its value, when the
    /// directory can't be made, and when the socket path is too long or
    /// binding fails.
    pub(crate) fn bind(parent: &Parent) -> Result<(tokio::net::UnixListener, tempfile::TempDir)> {
        sweep(&parent.dir);
        // As `mkdtemp`: a fresh name, mode 0700 from the start.
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .tempdir_in(&parent.dir)
            .with_context(|| format!("making the socket directory in {}", parent.named()))?;
        let socket = dir.path().join(SOCKET);
        check_len(&socket, parent)?;
        write_owner(dir.path())
            .with_context(|| format!("writing the owner file in {}", dir.path().display()))?;
        let listener = tokio::net::UnixListener::bind(&socket)
            .with_context(|| format!("listening on {}", socket.display()))?;
        Ok((listener, dir))
    }

    /// Writes the owner file of `dir`, `<pid> <start time>`, through a
    /// temporary file and a rename, so it is never half-written.
    fn write_owner(dir: &Path) -> std::io::Result<()> {
        let pid = std::process::id();
        let start = start_time(pid).unwrap_or_else(|| "-".into());
        let tmp = dir.join(".owner.tmp");
        fs::write(&tmp, format!("{pid} {start}\n"))?;
        fs::rename(&tmp, dir.join(OWNER))
    }

    /// The start time of process `pid` (field 22 of `/proc/<pid>/stat`),
    /// telling a reused pid apart; `None` where there is no `/proc`.
    fn start_time(pid: u32) -> Option<String> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name in parentheses may hold spaces; the fields after it don't.
        let rest = stat.get(stat.rfind(')')? + 2..)?;
        rest.split(' ').nth(19).map(str::to_string)
    }

    /// Whether the process the owner file `text` names still runs: its pid
    /// is alive and, where start times are known, started when it says.
    /// `None` for a file that doesn't parse.
    fn owner_alive(text: &str) -> Option<bool> {
        let (pid, start) = text.trim().split_once(' ')?;
        let pid: u32 = pid.parse().ok()?;
        let raw = i32::try_from(pid).ok()?;
        let Some(p) = rustix::process::Pid::from_raw(raw) else {
            return Some(false);
        };
        let alive = !matches!(
            rustix::process::test_kill_process(p),
            Err(rustix::io::Errno::SRCH)
        );
        Some(alive && (start == "-" || start_time(pid).is_none_or(|s| s == start)))
    }

    /// Removes the stale socket directories in `parent`: named like one,
    /// owned by this user, mode 0700, and with an owner file whose process
    /// is gone, or without a valid owner file and unchanged for
    /// [`ORPHAN_AGE`] (a TUI that died before it wrote the file).
    ///
    /// Outside Linux there is no start time to compare, so a reused pid
    /// keeps a directory: the check that would tell (`proc_pidinfo` on
    /// macOS) needs `unsafe`, which this crate forbids.
    pub(crate) fn sweep(parent: &Path) {
        let Ok(entries) = fs::read_dir(parent) else {
            return;
        };
        let uid = rustix::process::getuid().as_raw();
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            let ours = entry.file_name().to_string_lossy().starts_with(PREFIX)
                && meta.is_dir()
                && meta.uid() == uid
                && meta.mode() & 0o777 == 0o700;
            let owner = fs::read_to_string(entry.path().join(OWNER))
                .ok()
                .and_then(|t| owner_alive(&t));
            let old = || {
                meta.modified()
                    .is_ok_and(|m| now.duration_since(m).is_ok_and(|age| age > ORPHAN_AGE))
            };
            let stale = match owner {
                Some(alive) => !alive,
                None => old(),
            };
            if ours && stale {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::os::unix::fs::PermissionsExt as _;

        use super::*;

        /// The parent from the flag, else the first variable that is set and
        /// not empty, else `/tmp`.
        #[test]
        fn the_parent_is_the_flag_then_the_variables_then_tmp() {
            let vars = |pairs: &'static [(&str, &str)]| {
                move |k: &str| {
                    pairs
                        .iter()
                        .find(|(n, _)| *n == k)
                        .map(|(_, v)| OsString::from(*v))
                }
            };
            let flag = parent(Some("/s".into()), vars(&[("TMPDIR", "/t")]));
            assert_eq!(flag.source, Source::Flag);
            assert_eq!(flag.dir, Path::new("/s"));

            let xdg = parent(None, vars(&[("XDG_RUNTIME_DIR", "/x"), ("TMPDIR", "/t")]));
            assert_eq!(xdg.source, Source::Var("XDG_RUNTIME_DIR"));

            let empty = parent(None, vars(&[("XDG_RUNTIME_DIR", ""), ("TMPDIR", "/t")]));
            assert_eq!(empty.source, Source::Var("TMPDIR"));
            assert_eq!(empty.dir, Path::new("/t"));

            assert_eq!(parent(None, vars(&[])).source, Source::Tmp);
        }

        /// A socket path longer than `sun_path` holds fails, naming the
        /// path, where the directory came from and what to do.
        #[test]
        fn a_long_socket_path_fails_and_says_what_to_do() {
            let long = PathBuf::from(format!("/{}", "d".repeat(SUN_PATH)));
            let socket = long.join(SOCKET);
            let tmpdir = Parent {
                dir: long.clone(),
                source: Source::Var("TMPDIR"),
            };
            let e = check_len(&socket, &tmpdir).unwrap_err().to_string();
            assert!(e.contains(&socket.display().to_string()), "{e}");
            assert!(e.contains(&format!("TMPDIR={}", long.display())), "{e}");
            assert!(e.contains("set TMPDIR to a shorter directory"), "{e}");

            let flag = Parent {
                dir: long,
                source: Source::Flag,
            };
            let e = check_len(&socket, &flag).unwrap_err().to_string();
            assert!(e.contains("--socket-dir"), "{e}");
            assert!(!e.contains("TMPDIR"), "{e}");

            let short = Path::new("/tmp/apitest-tui-abcdef/ev.sock");
            check_len(short, &flag).unwrap();
        }

        /// `bind` fails on a long `--socket-dir` and leaves nothing behind,
        /// and on a missing one names the flag; a short one gets a private
        /// directory with the socket and the owner file.
        #[tokio::test]
        async fn bind_makes_a_private_directory() {
            let tmp = tempfile::tempdir().unwrap();
            let long = tmp.path().join("d".repeat(SUN_PATH));
            fs::create_dir(&long).unwrap();
            let flag = |dir: &Path| Parent {
                dir: dir.to_path_buf(),
                source: Source::Flag,
            };
            let e = bind(&flag(&long)).unwrap_err().to_string();
            assert!(e.contains("more than the"), "{e}");
            assert_eq!(fs::read_dir(&long).unwrap().count(), 0);

            let e = format!(
                "{:#}",
                bind(&flag(&tmp.path().join("missing"))).unwrap_err()
            );
            assert!(e.contains("--socket-dir"), "{e}");

            let (_l, dir) = bind(&flag(tmp.path())).unwrap();
            let mode = fs::metadata(dir.path()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
            assert!(dir.path().join(SOCKET).exists());
            let owner = fs::read_to_string(dir.path().join(OWNER)).unwrap();
            assert_eq!(owner_alive(&owner), Some(true));
        }

        /// The sweep removes directories whose owner is gone, and ones
        /// without an owner file once they are older than 24 hours; it
        /// keeps live ones, younger ones without an owner file and ones
        /// that aren't 0700.
        #[test]
        fn the_sweep_removes_only_stale_directories() {
            let tmp = tempfile::tempdir().unwrap();
            let make = |name: &str, owner: Option<&str>, mode: u32| {
                let d = tmp.path().join(name);
                fs::create_dir(&d).unwrap();
                fs::set_permissions(&d, fs::Permissions::from_mode(mode)).unwrap();
                if let Some(o) = owner {
                    fs::write(d.join(OWNER), o).unwrap();
                }
                d
            };
            // No process has pid 2^22 + 1: Linux caps pids at 2^22.
            let gone = make("apitest-tui-gone", Some("4194305 1\n"), 0o700);
            let me = format!("{} -\n", std::process::id());
            let live = make("apitest-tui-live", Some(&me), 0o700);
            let bare = make("apitest-tui-bare", None, 0o700);
            let orphan = make("apitest-tui-orphan", None, 0o700);
            let garbled = make("apitest-tui-garbled", Some("garbled"), 0o700);
            let day_ago = SystemTime::now() - ORPHAN_AGE - Duration::from_secs(60);
            for old in [&orphan, &garbled] {
                fs::File::open(old).unwrap().set_modified(day_ago).unwrap();
            }
            let open = make("apitest-tui-open", Some("4194305 1\n"), 0o755);
            let other = make("other-gone", Some("4194305 1\n"), 0o700);

            sweep(tmp.path());
            assert!(!gone.exists());
            assert!(!orphan.exists() && !garbled.exists());
            for kept in [live, bare, open, other] {
                assert!(kept.exists(), "{}", kept.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    /// A TCP connection that sends the right token is admitted, positioned
    /// after it; a wrong token, a missing newline or a long first line is
    /// turned away.
    #[tokio::test]
    async fn only_the_token_gets_in() {
        let l = Listener::tcp().unwrap();
        let value = l.value().unwrap();
        let (addr, token) = value.rsplit_once('#').unwrap();
        assert_eq!(token.len(), 32);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let addr = addr.strip_prefix("tcp:").unwrap().to_string();

        let wrong = "0".repeat(32);
        let long = "a".repeat(200);
        for (first, admitted) in [
            (format!("{token}\nnext\n"), true),
            (format!("{wrong}\n"), false),
            (token.to_string(), false),
            (format!("{long}\n"), false),
        ] {
            let (addr, bytes) = (addr.clone(), first.clone().into_bytes());
            let send = tokio::spawn(async move {
                let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
                s.write_all(&bytes).await.unwrap();
            });
            let stream = l.accept().await.unwrap();
            send.await.unwrap();
            let reader = admit(stream, l.token()).await;
            assert_eq!(reader.is_some(), admitted, "{first:?}");
            if let Some(mut r) = reader {
                let mut next = String::new();
                r.read_line(&mut next).await.unwrap();
                assert_eq!(next, "next\n");
            }
        }
    }
}
