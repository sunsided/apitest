//! Writing a run's contract usage to the lockfile ([`RunConfig::update_lock`]):
//! once per run, only after a passed run, and without shrinking the recorded
//! usage when only part of the tests ran.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result};

use super::{RunConfig, Selection};
use crate::contract::{Contract, Lockfile};
use crate::report::{Outcome, SuiteReport};
use crate::suite::Suite;

/// Records the contract usage of a finished run in the lockfile, when
/// [`RunConfig::update_lock`] asks for it and [`RunConfig::lockfile`] names
/// one. Call it once, after the last suite: [`super::run_suite`] and
/// [`super::run_suites`] do; a caller that drives the suites itself with
/// [`super::run_suite_in`] calls it.
///
/// `suites` are the run's suites and `reports` their reports, in the same
/// order. Contracts of suites that ran no test are left out.
///
/// The lockfile is written only when the run passed: no test failed, no
/// suite setup or teardown failed, and the run was not cancelled. Otherwise it
/// stays as it is, and the reason comes back, e.g. `1 test failed`; a failing
/// run shows what went wrong, not what the suites depend on.
///
/// A full run starts the usage of a contract whose pinned spec changed over.
/// A `partial` run, or one with a [`RunConfig::only`] or [`RunConfig::select`]
/// selection, merges into the recorded usage even then, so running part of
/// the tests never shrinks the lock.
///
/// # Errors
///
/// Fails if the lockfile cannot be locked, read, parsed or written.
pub fn update_lockfile(
    cfg: &RunConfig,
    suites: &[Suite],
    reports: &[SuiteReport],
    partial: bool,
) -> Result<Option<String>> {
    let Some(path) = cfg.lockfile.as_ref().filter(|_| cfg.update_lock) else {
        return Ok(None);
    };

    if let Some(reason) = refusal(cfg, reports) {
        return Ok(Some(reason));
    }

    let contracts: Vec<Arc<Contract>> = suites
        .iter()
        .zip(reports)
        .filter(|(_, r)| !r.not_run)
        .flat_map(|(s, _)| s.contracts.iter().cloned())
        .collect();
    let partial = partial || !cfg.only.is_empty() || cfg.select != Selection::All;
    write_lockfile(path, &contracts, partial)
        .with_context(|| format!("updating {}", path.display()))?;

    Ok(None)
}

/// [`update_lockfile`] for a run the runner drives itself: a refusal becomes
/// a note of the last report, a failed write one of its teardown errors.
pub(super) fn update_lockfile_into(cfg: &RunConfig, suites: &[Suite], reports: &mut [SuiteReport]) {
    // Not partial beyond `cfg`: `run_suite` and `run_suites` run every test
    // of their suites but what `cfg.only` / `cfg.select` leave out, which
    // `update_lockfile` checks itself.
    let outcome = update_lockfile(cfg, suites, reports, false);
    let Some(last) = reports.last_mut() else {
        return;
    };

    match outcome {
        Ok(None) => {}
        Ok(Some(reason)) => last.notes.push(format!("lockfile not updated: {reason}")),
        Err(e) => last.teardown_errors.push(format!("{e:#}")),
    }
}

/// Why a run with `reports` must not update the lockfile, or `None` when it
/// passed: the failed tests, suite setups and teardowns, counted, or the
/// cancellation.
fn refusal(cfg: &RunConfig, reports: &[SuiteReport]) -> Option<String> {
    if cfg.cancel.cut_short() {
        return Some("the run was cancelled".into());
    }

    let tests = reports
        .iter()
        .flat_map(|r| &r.tests)
        .filter(|t| !t.passed() && !matches!(t.outcome, Outcome::Skipped { .. }))
        .count();
    let setups = reports.iter().filter(|r| r.setup_error.is_some()).count();
    let teardowns = reports
        .iter()
        .filter(|r| !r.teardown_errors.is_empty())
        .count();
    let reasons: Vec<String> = [
        (tests, "test", "tests"),
        (setups, "suite setup", "suite setups"),
        (teardowns, "suite teardown", "suite teardowns"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, one, many)| format!("{n} {} failed", if n == 1 { one } else { many }))
    .collect();

    (!reasons.is_empty()).then(|| reasons.join(", "))
}

/// Merges the contracts' pins and used surface into the lockfile at `path`.
/// With `keep_usage`, a contract whose pin changed keeps its recorded usage
/// ([`Lockfile::merge`]); otherwise that usage starts over ([`Lockfile::record`]).
///
/// Spec paths are recorded relative to the lockfile's directory. Does nothing
/// without contracts.
///
/// Processes that update the same lockfile at once (the processes of a
/// nextest run, one per test, or separate `apitest run` invocations) take
/// turns, so none overwrites the usage another just recorded.
///
/// # Errors
///
/// Fails if the update cannot be locked, the existing lockfile cannot be read or
/// parsed, or the result cannot be written.
fn write_lockfile(path: &Path, contracts: &[Arc<Contract>], keep_usage: bool) -> Result<()> {
    if contracts.is_empty() {
        return Ok(());
    }

    let _turn = lockfile_turn(path).context("locking the lockfile update")?;
    let mut lock = Lockfile::load(path)?.unwrap_or_default();
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    for c in contracts {
        if keep_usage {
            lock.merge(c, dir);
        } else {
            lock.record(c, dir);
        }
    }

    lock.save(path)
}

/// An exclusive cross-process lock for updating the lockfile at `path`, held
/// until the returned file is dropped.
///
/// The lock sits on a file in the temp directory named after the lockfile's
/// absolute path: the lockfile itself is replaced by a rename on every write
/// ([`Lockfile::save`]), which a lock on it would not survive.
fn lockfile_turn(path: &Path) -> std::io::Result<std::fs::File> {
    let key = crate::auth::digest(&std::path::absolute(path)?.display().to_string());
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(std::env::temp_dir().join(format!("apitest-lockfile-{key}.lock")))?;
    file.lock()?;

    Ok(file)
}
