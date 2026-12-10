//! Run setup and teardown: the `setup:` and `teardown:` steps of
//! `apitest.nova`, run once around a run, and the cleanup after a run that
//! never reached its teardown.
//!
//! [`apitest::lifecycle`] owns the state file and the decision what a start
//! does about it; this module runs the steps.

use std::fs::File;
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, bail};

use apitest::config::{ProjectConfig, RunStep};
use apitest::lifecycle::{DIR_NAME, RunDir, Start, State, on_start, process_run_id};
use apitest::runner::{RunConfig, run_suite};
use apitest::script::{LoadOptions, load_suites};

/// A run's hold on the project's setup, from [`begin`] to [`Session::end`].
pub(crate) struct Session<'a> {
    /// The project whose steps run.
    project: &'a ProjectConfig,
    /// The project's state directory.
    dir: RunDir,
    /// Held for the whole command, so two runs never set up at once.
    _lock: File,
    /// Whether this run sets up and tears down. `false` when it found a setup
    /// that was left on purpose: that one belongs to whoever left it.
    owns: bool,
    /// Colour in the reports of suite steps.
    color: bool,
}

/// Takes the lock on the project's setup for this command. `None` when there
/// is no project, or it has neither `setup:` nor `teardown:` and nothing was
/// left behind.
///
/// # Errors
///
/// Fails when another run holds the project.
pub(crate) fn open(project: Option<&ProjectConfig>, color: bool) -> Result<Option<Session<'_>>> {
    let Some(project) = project else {
        return Ok(None);
    };

    let dir = RunDir::new(project.root.join(DIR_NAME));
    if project.setup.is_empty() && project.teardown.is_empty() && !dir.path().exists() {
        return Ok(None);
    }

    let lock = dir.lock(false)?;
    Ok(Some(Session {
        project,
        dir,
        _lock: lock,
        owns: true,
        color,
    }))
}

/// [`open`], then cleans up after an aborted earlier run as `stale:` says and
/// records this run. Setup itself has not run yet: see [`Session::setup`].
///
/// # Errors
///
/// Fails when another run holds the project, the state file is unreadable,
/// `stale: fail` meets an aborted run, or that run's teardown fails.
pub(crate) async fn begin<'a>(
    project: Option<&'a ProjectConfig>,
    cfg: &RunConfig,
    color: bool,
) -> Result<Option<Session<'a>>> {
    let Some(mut session) = open(project, color)? else {
        return Ok(None);
    };
    let project = session.project;
    let run = process_run_id();
    let left = session.dir.read()?;
    match on_start(left.as_ref(), &run, project.stale) {
        Start::Reuse => {
            eprintln!("setup: already in place, kept (`apitest teardown` removes it)");
            session.owns = false;
            return Ok(Some(session));
        }
        Start::Refuse => bail!(
            "an earlier run was aborted before its teardown (`stale: fail`); run `apitest teardown`"
        ),
        Start::Recover => {
            eprintln!("an earlier run was aborted before its teardown; cleaning up after it");
            let steps = left.map(|s| s.teardown).unwrap_or_default();
            if !session.teardown(&steps, cfg).await {
                bail!(
                    "cleaning up after an aborted run failed; fix the step and run `apitest teardown`, or set `stale: ignore`"
                );
            }

            session.dir.clear()?;
        }
        Start::Fresh => {}
    }

    // Written before the first step: a run killed during setup is cleaned up too.
    session
        .dir
        .write(&State::started(run, project.teardown.clone()))?;
    Ok(Some(session))
}

impl Session<'_> {
    /// Runs the `setup:` steps in order, unless the setup is reused.
    ///
    /// # Errors
    ///
    /// Fails with the first failing step; the later ones don't run.
    pub(crate) async fn setup(&self, cfg: &RunConfig) -> Result<()> {
        if !self.owns {
            return Ok(());
        }

        for step in &self.project.setup {
            eprintln!("setup: {step}");
            self.run_step(step, cfg)
                .await
                .with_context(|| format!("run setup: {step}"))?;
        }

        Ok(())
    }

    /// Ends the run: tears down what it owns and forgets the state, or with
    /// `keep` leaves both for later runs and `apitest teardown`.
    ///
    /// Returns `false` if a teardown step failed; the state then stays, so
    /// the next start tries again.
    pub(crate) async fn end(self, cfg: &RunConfig, keep: bool) -> bool {
        if !self.owns {
            return true;
        }

        let kept = State {
            kept: true,
            ..State::started(process_run_id(), self.project.teardown.clone())
        };
        let done = if keep {
            self.dir.write(&kept)
        } else if self.teardown(&self.project.teardown, cfg).await {
            self.dir.clear()
        } else {
            return false;
        };

        done.inspect_err(|e| eprintln!("teardown: {e:#}")).is_ok()
    }

    /// Runs `steps` last one first. A failing step is reported and the rest
    /// still run. Returns whether all of them succeeded.
    pub(crate) async fn teardown(&self, steps: &[RunStep], cfg: &RunConfig) -> bool {
        let mut ok = true;
        for step in steps.iter().rev() {
            eprintln!("teardown: {step}");
            if let Err(e) = self.run_step(step, cfg).await {
                let error = cfg.redactor.redact(&format!("{e:#}"));
                eprintln!("teardown: {step} failed: {error}");
                ok = false;
            }
        }

        ok
    }

    /// Tears down what an earlier command left (or, with no state file, what
    /// the config says) and forgets the state. For `apitest teardown`.
    ///
    /// # Errors
    ///
    /// Fails when the state file is unreadable or cannot be removed.
    pub(crate) async fn teardown_left(self, cfg: &RunConfig) -> Result<bool> {
        let steps = match self.dir.read()? {
            Some(state) => state.teardown,
            None => self.project.teardown.clone(),
        };
        if !self.teardown(&steps, cfg).await {
            return Ok(false);
        }

        self.dir.clear()?;
        Ok(true)
    }

    /// Runs one step: a shell command in the project directory, or a suite
    /// file that must pass.
    async fn run_step(&self, step: &RunStep, cfg: &RunConfig) -> Result<()> {
        if let Some(line) = &step.run {
            let mut command = shell(line);
            command.current_dir(&self.project.root).envs(variables(cfg));
            let out = tokio::task::spawn_blocking(move || command.output())
                .await?
                .with_context(|| format!("starting `{line}`"))?;
            // After the step, not live: the output passes the redactor first.
            for stream in [&out.stdout, &out.stderr] {
                eprint!("{}", cfg.redactor.redact(&String::from_utf8_lossy(stream)));
            }

            if !out.status.success() {
                bail!("`{line}` ended with {}", out.status);
            }
        }

        if let Some(file) = &step.suite {
            // `--only` and `--update-lock` are about the run's suites, not this one.
            // Ctrl-C cancels the run's suites; setup and teardown steps still run to the end.
            let cfg = RunConfig {
                only: vec![],
                update_lock: false,
                cancel: apitest::Cancel::default(),
                ..cfg.clone()
            };
            let file = self.project.resolve(file);
            for suite in load_suites(&file, &LoadOptions::default())? {
                let report = run_suite(&suite, &cfg).await;
                print!("{}", report.render_terminal(self.color));
                if !report.passed() {
                    return Err(anyhow!("suite '{}' failed", suite.name));
                }
            }
        }

        Ok(())
    }
}

/// `line` as a command of the platform's shell.
fn shell(line: &str) -> Command {
    let (program, flag) = if cfg!(windows) {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut command = Command::new(program);
    command.arg(flag).arg(line);
    command
}

/// The variables of the run for a command's environment, in the precedence of
/// [`RunConfig::lookup`]: `vars:` and `.env` values unless the process
/// environment has the name, then `--var`; plus the base URL.
fn variables(cfg: &RunConfig) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = cfg
        .var_defaults
        .iter()
        .chain(&cfg.env_file_vars)
        .filter(|(k, _)| std::env::var_os(k).is_none())
        .chain(&cfg.vars)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if !cfg.base_url.is_empty() {
        out.push(("APITEST_BASE_URL".into(), cfg.base_url.clone()));
    }

    out
}
