//! Variables from commands: `vars: { NAME: { command: [...] } }` in
//! `apitest.nova`, run only once trusted (see [`crate::trust`]).
//!
//! A command runs only when no higher source (`--var`, the environment,
//! `.env` files) has its variable, without a shell, in the project directory,
//! with a timeout. Its stdout, trimmed, is the value, registered with the
//! run's redactor. A value is fetched once per process, or again once older
//! than its `ttl` (before the next run in `apitest tui`).

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

use apitest::config::{ProjectConfig, VarCommand};
use apitest::redact::Redactor;
use apitest::runner::{RunConfig, UNTRUSTED_COMMAND};

use crate::trust::{Trusted, argv, config_file, pin, project_root, shown};

/// How long a command may run without `timeout:`.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// How much of a failed command's stderr an error shows, in characters.
const STDERR_SHOWN: usize = 2000;

/// A value fetched in this process.
struct Fetched {
    /// The command that printed it.
    command: VarCommand,
    /// The project directory it ran in.
    root: PathBuf,
    /// The config file that declares it.
    file: PathBuf,
    /// Its output, trimmed.
    value: String,
    /// When it was fetched.
    at: Instant,
}

impl Fetched {
    /// Whether it is older than the command's `ttl`.
    fn expired(&self) -> bool {
        self.command
            .ttl
            .is_some_and(|ttl| self.at.elapsed() >= ttl.0)
    }
}

/// The values fetched in this process, by variable name.
static FETCHED: Mutex<BTreeMap<String, Fetched>> = Mutex::new(BTreeMap::new());

/// Runs the trusted commands of `project`'s `vars:` whose variables no higher
/// source of `cfg` has, into [`RunConfig::command_vars`]. An untrusted one is
/// not run, and neither is one whose program is missing: its variable is
/// required and listed in [`RunConfig::skipped_commands`] with the reason, so
/// the variable check stops the run with a hint (run `apitest trust`, say).
/// `config` is the `--config` given, if any (see [`config_file`]).
///
/// # Errors
///
/// Fails when the trust file is broken, or a command can't start, fails,
/// times out or prints something that is not UTF-8.
pub(crate) fn resolve(
    cfg: &mut RunConfig,
    project: &ProjectConfig,
    config: Option<&Path>,
) -> Result<()> {
    if project.var_commands.is_empty() {
        return Ok(());
    }

    let root = project_root(project);
    let file = config_file(project, config);
    resolve_with(cfg, project, &root, &file, &Trusted::from_process(&root)?)
}

/// [`resolve`] for the project in `root` declared in `file` (both
/// canonical), under `trusted`.
///
/// # Errors
///
/// As [`resolve`].
fn resolve_with(
    cfg: &mut RunConfig,
    project: &ProjectConfig,
    root: &Path,
    file: &Path,
    trusted: &Trusted,
) -> Result<()> {
    for (name, command) in &project.var_commands {
        cfg.command_vars.remove(name);
        cfg.skipped_commands.remove(name);
        // A higher source wins, and then the command never runs. A non-UTF-8
        // environment value counts as set; the variable check reports it.
        if !matches!(cfg.try_lookup(name), Ok(None)) {
            continue;
        }

        // Checked right before it runs: a trust revoked meanwhile counts.
        let Some(program) = checked(cfg, name, root, file, &command.command, trusted) else {
            continue;
        };

        let value = fetch(name, command, &program, root, file, &cfg.redactor)?;
        cfg.command_vars.insert(name.clone(), value);
    }

    Ok(())
}

/// The program `command` of the project in `root`, declared in `file`,
/// runs as, when `trusted` lets it run (see [`resolve_program`]). Else the
/// variable `name` loses its value and is required, with the reason: not
/// trusted, or not runnable (its program is missing, say), so the variable
/// check stops the run.
fn checked(
    cfg: &mut RunConfig,
    name: &str,
    root: &Path,
    file: &Path,
    command: &[String],
    trusted: &Trusted,
) -> Option<PathBuf> {
    let why = if trusted.allows(&pin(root, file, command)) {
        match resolve_program(root, command) {
            Ok(program) => return Some(program),
            Err(e) => format!("command not runnable: {e:#}"),
        }
    } else {
        UNTRUSTED_COMMAND.to_string()
    };
    cfg.command_vars.remove(name);
    cfg.skipped_commands.insert(name.to_string(), why);
    if !cfg.requires.vars.iter().any(|v| v == name) {
        cfg.requires.vars.push(name.to_string());
    }

    None
}

/// Fetches again the values of `cfg` whose `ttl` has passed, if their
/// commands are still trusted; for `apitest tui` before each run. A command
/// no longer trusted, or no longer runnable, drops its value and is required
/// (see [`checked`]).
///
/// # Errors
///
/// Fails as [`resolve`] does; the old value then stays.
#[cfg(feature = "tui")]
pub(crate) fn refresh(cfg: &mut RunConfig) -> Result<()> {
    refresh_with(cfg, Trusted::from_process)
}

/// [`refresh`], with the trust of a project directory from `trust`.
///
/// # Errors
///
/// As [`refresh`].
#[cfg(any(feature = "tui", test))]
fn refresh_with(cfg: &mut RunConfig, trust: impl Fn(&Path) -> Result<Trusted>) -> Result<()> {
    let expired: Vec<(String, VarCommand, PathBuf, PathBuf)> = {
        let fetched = FETCHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cfg.command_vars
            .keys()
            .filter_map(|name| fetched.get(name).map(|f| (name, f)))
            .filter(|(_, f)| f.expired())
            .map(|(name, f)| {
                let (root, file) = (f.root.clone(), f.file.clone());
                (name.clone(), f.command.clone(), root, file)
            })
            .collect()
    };
    for (name, command, root, file) in expired {
        let trusted = trust(&root)?;
        let Some(program) = checked(cfg, &name, &root, &file, &command.command, &trusted) else {
            continue;
        };

        let value = fetch(&name, &command, &program, &root, &file, &cfg.redactor)?;
        cfg.command_vars.insert(name, value);
    }

    Ok(())
}

/// The value of variable `name` from `command`, run as `program` in `root`
/// and declared in `file`: the one fetched before in this process, while it
/// is the same command and not expired, else a new one. Either way
/// registered with `redactor`.
///
/// # Errors
///
/// As [`run`].
fn fetch(
    name: &str,
    command: &VarCommand,
    program: &Path,
    root: &Path,
    file: &Path,
    redactor: &Redactor,
) -> Result<String> {
    let mut fetched = FETCHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let value = match fetched.get(name) {
        Some(f) if f.command == *command && f.root == root && f.file == file && !f.expired() => {
            f.value.clone()
        }
        _ => {
            let value = run(name, command, program, root, redactor)?;
            let entry = Fetched {
                command: command.clone(),
                root: root.to_path_buf(),
                file: file.to_path_buf(),
                value: value.clone(),
                at: Instant::now(),
            };
            fetched.insert(name.to_string(), entry);
            value
        }
    };
    redactor.secret(&value);
    Ok(value)
}

/// Runs `command` for variable `name` in `root` as `program` (its first
/// element, already resolved by [`resolve_program`]), without a shell and without
/// input, and returns its stdout, trimmed.
///
/// # Errors
///
/// Fails, naming the variable, when the command can't start, exits non-zero
/// (with its stderr, masked by `redactor` and cut short), runs longer than
/// its timeout, or prints something that is not UTF-8.
fn run(
    name: &str,
    command: &VarCommand,
    program: &Path,
    root: &Path,
    redactor: &Redactor,
) -> Result<String> {
    let name = shown(name);
    let shown = argv(&command.command);
    let mut child = Command::new(program)
        .args(command.command.iter().skip(1))
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("variable {name}: starting `{shown}`"))?;
    let (tx, output) = mpsc::channel();
    drain(child.stdout.take(), true, tx.clone());
    drain(child.stderr.take(), false, tx);

    let timeout = command.timeout.map_or(DEFAULT_TIMEOUT, |t| t.0);
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }

        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            // Not joining the readers: a grandchild may hold the pipes open.
            bail!("variable {name}: `{shown}` timed out after {timeout:?}");
        }

        std::thread::sleep(Duration::from_millis(10));
    };

    // A grandchild left running can hold the pipes open after the exit; the
    // timeout bounds waiting for them too.
    let (mut stdout, mut stderr) = (None, None);
    while stdout.is_none() || stderr.is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        match output.recv_timeout(left) {
            Ok((true, bytes)) => stdout = Some(bytes),
            Ok((false, bytes)) => stderr = Some(bytes),
            Err(_) => bail!(
                "variable {name}: `{shown}` timed out after {timeout:?} (something it started still holds its output open)"
            ),
        }
    }

    let (stdout, stderr) = (stdout.unwrap_or_default(), stderr.unwrap_or_default());
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let mut stderr = redactor.redact(stderr.trim());
        if let Some((cut, _)) = stderr.char_indices().nth(STDERR_SHOWN) {
            stderr.truncate(cut);
            stderr.push_str(" …");
        }

        bail!("variable {name}: `{shown}` failed ({status}):\n{stderr}");
    }

    let value = String::from_utf8(stdout)
        .map_err(|_| anyhow!("variable {name}: `{shown}` printed something that is not UTF-8"))?;
    Ok(value.trim().to_string())
}

/// The file `command` runs as: its program relative to `root` when given
/// with a path, else the first match in the absolute directories of `PATH`.
/// On Windows a name without an extension is tried with `.exe` first, as
/// Windows does.
///
/// # Errors
///
/// Fails when the command is empty or no such runnable file exists.
fn resolve_program(root: &Path, command: &[String]) -> Result<PathBuf> {
    let program = command
        .first()
        .ok_or_else(|| anyhow!("the command is empty"))?;
    let candidates: Vec<PathBuf> = if program.contains(['/', '\\']) {
        vec![root.join(program)]
    } else {
        let path = std::env::var_os("PATH").unwrap_or_default();
        // A relative entry (".") would run whatever the current directory holds.
        let dirs = std::env::split_paths(&path).filter(|d| d.is_absolute());
        dirs.map(|d| d.join(program)).collect()
    };
    candidates
        .into_iter()
        .flat_map(|p| match p.extension() {
            None if cfg!(windows) => vec![p.with_extension("exe"), p],
            _ => vec![p],
        })
        .find(|p| runnable(p))
        .ok_or_else(|| anyhow!("program {} not found", shown(program)))
}

/// Whether `path` is a file that can be run: a regular file, executable on Unix.
fn runnable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// Reads `pipe` to the end on a thread of its own, so neither pipe fills up
/// while the other is read, and sends what it read with `is_stdout` to `tx`.
fn drain(pipe: Option<impl Read + Send + 'static>, is_stdout: bool, tx: Sender<(bool, Vec<u8>)>) {
    std::thread::spawn(move || {
        let mut out = vec![];
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut out);
        }

        let _ = tx.send((is_stdout, out));
    });
}

#[cfg(all(test, unix))]
mod tests {
    use apitest::config::NovaDuration;

    use super::*;

    /// A project in a temporary directory whose `vars:` are `vars`.
    fn project(vars: &str) -> (tempfile::TempDir, ProjectConfig) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("apitest.nova");
        std::fs::write(&file, format!("vars:\n{vars}")).unwrap();
        (dir, ProjectConfig::load(&file).unwrap())
    }

    /// Every command trusted.
    fn all() -> Trusted {
        Trusted::all()
    }

    /// The canonical `apitest.nova` of `p`.
    fn file(p: &ProjectConfig) -> PathBuf {
        config_file(p, None)
    }

    /// Resolves `p`'s commands into a fresh config under `trusted`.
    fn resolved(p: &ProjectConfig, trusted: &Trusted) -> Result<RunConfig> {
        let mut cfg = RunConfig::default();
        resolve_with(&mut cfg, p, &project_root(p), &file(p), trusted)?;
        Ok(cfg)
    }

    /// The output, trimmed, is the value; it is masked, and runs in the
    /// project directory.
    #[test]
    fn command_value_is_used_and_redacted() {
        let (dir, p) = project(
            "  CV_USED_TOKEN:\n    command: [sh, -c, \"printf ' tok-%s-secret \\\\n' $(basename $PWD)\"]\n",
        );
        let cfg = resolved(&p, &all()).unwrap();
        let base = dir.path().file_name().unwrap().to_string_lossy();
        let value = format!("tok-{base}-secret");
        assert_eq!(cfg.lookup("CV_USED_TOKEN").as_deref(), Some(value.as_str()));
        assert_eq!(
            cfg.redactor.redact(&format!("Bearer {value}")),
            "Bearer ***"
        );
        assert!(cfg.check_variables().is_ok());
    }

    /// A non-zero exit names the variable and shows stderr, masked.
    #[test]
    fn failing_command_is_a_clear_error() {
        let (dir, p) = project(
            "  CV_FAILING:\n    command: [sh, -c, \"echo no grant for $(cat grant) >&2; exit 3\"]\n",
        );
        std::fs::write(dir.path().join("grant"), "hunter2-secret").unwrap();
        let mut cfg = RunConfig::default();
        cfg.redactor.secret("hunter2-secret");
        let e = resolve_with(&mut cfg, &p, &project_root(&p), &file(&p), &all()).unwrap_err();
        let e = format!("{e:#}");
        assert!(e.starts_with("variable CV_FAILING: `sh -c"), "{e}");
        assert!(e.contains("(exit status: 3):\nno grant for ***"), "{e}");
        assert!(!e.contains("hunter2"), "{e}");
    }

    /// A command past its timeout is stopped, and says so.
    #[test]
    fn timeout_is_a_clear_error() {
        let (_dir, mut p) = project("  CV_SLOW:\n    command: [sh, -c, \"sleep 30\"]\n");
        let slow = p.var_commands.get_mut("CV_SLOW").unwrap();
        slow.timeout = Some(NovaDuration(Duration::from_millis(200)));
        let started = Instant::now();
        let e = format!("{:#}", resolved(&p, &all()).unwrap_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            e.contains("variable CV_SLOW: `sh -c \"sleep 30\"` timed out"),
            "{e}"
        );
    }

    /// An untrusted command is not run; its variable is required and missing,
    /// with the hint to trust it.
    #[test]
    fn untrusted_command_is_not_run() {
        let (dir, p) = project("  CV_UNTRUSTED:\n    command: [sh, -c, \"touch ran\"]\n");
        let cfg = resolved(&p, &Trusted::default()).unwrap();
        assert!(!dir.path().join("ran").exists());
        assert_eq!(cfg.skipped_commands["CV_UNTRUSTED"], UNTRUSTED_COMMAND);
        let e = format!("{:#}", cfg.check_variables().unwrap_err());
        assert!(
            e.contains("CV_UNTRUSTED (untrusted command: run `apitest trust`)"),
            "{e}"
        );
    }

    /// A variable a higher source has never runs its command.
    #[test]
    fn exported_variable_overrides_the_command() {
        let (dir, p) = project(
            "  PATH:\n    command: [sh, -c, \"touch ran\"]\n  CV_VAR:\n    command: [sh, -c, \"touch ran\"]\n",
        );
        let mut cfg = RunConfig::default().var("CV_VAR", "given");
        resolve_with(&mut cfg, &p, &project_root(&p), &file(&p), &all()).unwrap();
        assert!(!dir.path().join("ran").exists());
        assert_eq!(cfg.lookup("CV_VAR").as_deref(), Some("given"));
        assert!(cfg.command_vars.is_empty());
        assert!(cfg.skipped_commands.is_empty());
    }

    /// A value is fetched once, and again once its ttl has passed.
    #[test]
    fn ttl_fetches_again() {
        let (dir, mut p) =
            project("  CV_TTL:\n    command: [sh, -c, \"echo x >> runs; wc -l < runs\"]\n");
        let runs = || {
            std::fs::read_to_string(dir.path().join("runs"))
                .unwrap()
                .lines()
                .count()
        };
        let mut cfg = resolved(&p, &all()).unwrap();
        resolved(&p, &all()).unwrap();
        refresh_with(&mut cfg, |_| Ok(all())).unwrap();
        assert_eq!(runs(), 1);

        p.var_commands.get_mut("CV_TTL").unwrap().ttl = Some(NovaDuration(Duration::ZERO));
        let mut cfg = resolved(&p, &all()).unwrap();
        assert_eq!(runs(), 2);
        refresh_with(&mut cfg, |_| Ok(all())).unwrap();
        assert_eq!(runs(), 3);

        // A command no longer trusted is not run again, and its value goes.
        refresh_with(&mut cfg, |_| Ok(Trusted::default())).unwrap();
        assert_eq!(runs(), 3);
        assert!(cfg.lookup("CV_TTL").is_none());
        assert_eq!(cfg.skipped_commands["CV_TTL"], UNTRUSTED_COMMAND);
        assert!(cfg.requires.vars.contains(&"CV_TTL".to_string()));
    }

    /// A grandchild that keeps the output open can't outlast the timeout.
    #[test]
    fn timeout_bounds_a_grandchild_holding_the_output() {
        let (_dir, mut p) =
            project("  CV_BACKGROUND:\n    command: [sh, -c, \"sleep 30 & echo v\"]\n");
        let cmd = p.var_commands.get_mut("CV_BACKGROUND").unwrap();
        cmd.timeout = Some(NovaDuration(Duration::from_millis(300)));
        let started = Instant::now();
        let e = format!("{:#}", resolved(&p, &all()).unwrap_err());
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(
            e.contains("variable CV_BACKGROUND: `sh -c \"sleep 30 & echo v\"` timed out"),
            "{e}"
        );
    }

    /// A program that is not there, even with every command trusted, leaves
    /// the variable missing and required, with the reason.
    #[test]
    fn missing_program_is_a_missing_variable() {
        let (_dir, p) = project("  CV_NOPROG:\n    command: [./nope]\n");
        let cfg = resolved(&p, &all()).unwrap();
        let e = format!("{:#}", cfg.check_variables().unwrap_err());
        assert!(
            e.contains("CV_NOPROG (command not runnable: program ./nope not found)"),
            "{e}"
        );
    }

    /// On refresh, a program gone missing drops the value and requires the
    /// variable, with the reason.
    #[test]
    fn refresh_of_a_missing_program_requires_the_variable() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, mut p) = project("  CV_GONE:\n    command: [./mint]\n");
        let mint = dir.path().join("mint");
        std::fs::write(&mint, "#!/bin/sh\necho v\n").unwrap();
        std::fs::set_permissions(&mint, std::fs::Permissions::from_mode(0o755)).unwrap();
        p.var_commands.get_mut("CV_GONE").unwrap().ttl = Some(NovaDuration(Duration::ZERO));
        let mut cfg = resolved(&p, &all()).unwrap();
        assert_eq!(cfg.lookup("CV_GONE").as_deref(), Some("v"));

        std::fs::remove_file(&mint).unwrap();
        refresh_with(&mut cfg, |_| Ok(all())).unwrap();
        assert!(cfg.lookup("CV_GONE").is_none());
        assert!(cfg.requires.vars.contains(&"CV_GONE".to_string()));
        let e = format!("{:#}", cfg.check_variables().unwrap_err());
        assert!(
            e.contains("CV_GONE (command not runnable: program ./mint not found)"),
            "{e}"
        );
    }
}
