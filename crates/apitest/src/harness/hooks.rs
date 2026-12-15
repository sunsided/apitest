//! Run setup and teardown of a [`Plan`](super::Plan): closures that run once
//! per run, with the bookkeeping of [`crate::lifecycle`] around them.
//!
//! Closures cannot be written to the state file, so it only marks that a
//! setup is in place; cleaning up after an aborted run uses the teardown
//! hooks of the plan as it is now.

use std::fs::File;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

use anyhow::{Context as _, Result, anyhow, bail};

use crate::lifecycle::{DIR_NAME, RunDir, Stale, Start, State, on_start, process_run_id};

/// A repeatable async step registered with `Plan::setup` or `Plan::teardown`.
pub(super) type Hook = Box<dyn Fn() -> Pin<Box<dyn Future<Output = Result<()>> + Send>> + Send>;

/// The run hooks of a plan and where their state lives.
#[derive(Default)]
pub(super) struct Hooks {
    /// Named steps before the first suite, in registration order.
    pub(super) setup: Vec<(String, Hook)>,
    /// Named steps after the last suite, run last one first.
    pub(super) teardown: Vec<(String, Hook)>,
    /// What a start does about a run that never reached its teardown.
    pub(super) stale: Stale,
    /// The state directory; `None` for the default (see [`Hooks::run_dir`]).
    pub(super) dir: Option<PathBuf>,
}

/// A setup this process made and tears down when its suites finished.
pub(super) struct Held {
    /// The state directory of the run.
    dir: RunDir,
    /// Held until the teardown, so no second run sets up meanwhile.
    _lock: File,
}

impl Hooks {
    /// The state directory: the one set on the plan, else `.apitest` in the
    /// package directory (cargo and nextest name it), else in the current one.
    fn run_dir(&self) -> RunDir {
        let dir = self.dir.clone().unwrap_or_else(|| {
            std::env::var_os("CARGO_MANIFEST_DIR")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(DIR_NAME)
        });

        RunDir::new(dir)
    }

    /// Runs the setup hooks in order; the first failure stops them.
    async fn set_up(&self) -> Result<()> {
        for (name, hook) in &self.setup {
            hook()
                .await
                .with_context(|| format!("run setup '{name}'"))?;
        }

        Ok(())
    }

    /// Runs every teardown hook, last one first, and fails with all their
    /// failures.
    async fn tear_down(&self) -> Result<()> {
        let mut failed = vec![];
        for (name, hook) in self.teardown.iter().rev() {
            if let Err(e) = hook().await {
                failed.push(format!("run teardown '{name}': {e:#}"));
            }
        }

        if failed.is_empty() {
            Ok(())
        } else {
            Err(anyhow!(failed.join("\n")))
        }
    }

    /// Makes the setup be in place for the run `run`, under the lock of
    /// `dir`: cleans up after an aborted run as the policy says, then sets
    /// up, unless a setup of this run or a kept one is there already.
    /// Returns whether this call set up.
    async fn start(&self, dir: &RunDir, run: &str) -> Result<bool> {
        let state = dir.read()?;
        let start = on_start(state.as_ref(), run, self.stale);
        // Another run's setup with a live user is not stale, whatever the policy.
        if start != Start::Reuse && state.is_some() && dir.in_use_by_others()? {
            bail!(
                "another run still uses the setup in {}; start this run when it has ended",
                dir.path().display()
            );
        }

        match start {
            Start::Reuse => return Ok(false),
            Start::Refuse => bail!(
                "an earlier run was aborted before its teardown (stale: fail); run the target with APITEST_PHASE=teardown"
            ),
            Start::Recover => {
                self.tear_down()
                    .await
                    .context("cleaning up after an aborted run")?;
                dir.clear()?;
            }
            Start::Fresh => {}
        }

        // Written before the first hook: a run killed during setup is cleaned up too.
        dir.write(&State::started(run, vec![]))?;
        if let Err(e) = self.set_up().await {
            match self.tear_down().await {
                Ok(()) => dir.clear()?,
                Err(t) => {
                    eprintln!("apitest: {t:#}");
                    // Under no run's id: the next start cleans up instead of
                    // taking the broken setup for its own.
                    dir.write(&State::started("", vec![]))?;
                }
            }

            return Err(e);
        }

        Ok(true)
    }

    /// Before the suites: makes the setup be in place. `Some` when this
    /// process must tear it down afterwards with [`Hooks::end`].
    ///
    /// Under nextest (`nextest_run` is its run id) every test process calls
    /// this, the first one sets up, and none tears down: the others still
    /// run. The next run's start or `APITEST_PHASE=teardown` does that.
    ///
    /// Every process marks itself as a user of the setup until it ends
    /// ([`RunDir::use_setup`]). A start of another run refuses to clean up
    /// while a user is left, so it cannot tear down under a live nextest run.
    pub(super) async fn begin(&self, nextest_run: Option<&str>) -> Result<Option<Held>> {
        if self.setup.is_empty() && self.teardown.is_empty() {
            return Ok(None);
        }

        let dir = self.run_dir();
        // The processes of a nextest run take turns; otherwise a second run
        // at the same time is a mistake.
        let lock = dir.lock(nextest_run.is_some())?;
        let run = nextest_run.map_or_else(process_run_id, str::to_string);
        let owns = self.start(&dir, &run).await? && nextest_run.is_none();
        // The shared lock lives until the process ends, also after a teardown:
        // the process no longer needs the setup then, and nothing waits on it.
        std::mem::forget(dir.use_setup()?);

        Ok(owns.then_some(Held { dir, _lock: lock }))
    }

    /// After the suites: tears down and forgets the setup. On a failure the
    /// state stays, so the next start tries again.
    pub(super) async fn end(&self, held: Held) -> Result<()> {
        self.tear_down().await?;
        held.dir.clear()
    }

    /// `APITEST_PHASE`: only sets up and leaves the setup for later runs
    /// (`setup`), or only tears down (`teardown`).
    pub(super) async fn phase(&self, phase: &str) -> Result<()> {
        let dir = self.run_dir();
        let _lock = dir.lock(true)?;
        match phase {
            "setup" => {
                let run = process_run_id();
                if self.start(&dir, &run).await? {
                    dir.write(&State {
                        kept: true,
                        ..State::started(run, vec![])
                    })?;
                }

                Ok(())
            }
            "teardown" => {
                self.tear_down().await?;
                dir.clear()
            }
            other => bail!("APITEST_PHASE must be `setup` or `teardown`, not `{other}`"),
        }
    }
}
