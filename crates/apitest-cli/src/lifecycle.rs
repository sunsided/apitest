//! Run setup and teardown: the `setup:` and `teardown:` steps of
//! `apitest.nova`, run once around a run, and the cleanup after a run that
//! never reached its teardown.
//!
//! [`apitest::lifecycle`] owns the state file and the decision what a start
//! does about it; this module runs the steps.
//!
//! A `pause:` step asks the run's [`Prompter`](apitest::prompt::Prompter),
//! as `cx.pause` does. Continue and skip go on past the step. Fail fails the
//! step: in setup no test runs and the teardown still runs; in teardown the
//! other steps still run and the state stays. Abort does the same and also
//! cancels the run. A run that does not ask never prompts: under `skip` a
//! setup with a pause runs no step and no test ([`SetupSkipped`]), under
//! `fail` it fails, and a teardown pause is passed over in both.

use std::fs::File;
use std::process::Command;

use anyhow::{Context as _, Result, anyhow, bail};

use apitest::config::{ProjectConfig, RunStep};
use apitest::interactive::InteractivePolicy;
use apitest::lifecycle::{DIR_NAME, RunDir, Start, State, on_start, process_run_id};
use apitest::prompt::{Prompt, PromptKind, Verdict};
use apitest::runner::{RunConfig, run_suite};
use apitest::script::{LoadOptions, load_suites};

/// Why a setup did not run: it has a `pause:` step, and the run's
/// interactive policy is `skip`. The run skips its tests and still passes,
/// as a suite of interactive tests only does.
#[derive(Debug)]
pub(crate) struct SetupSkipped(String);

impl std::fmt::Display for SetupSkipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SetupSkipped {}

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

/// Where the output of setup steps goes: the terminal, as `apitest run`
/// prints it, or a function, such as the TUI's, which shows it while its
/// screen is up.
pub(crate) enum Out<'s> {
    /// Step lines and command output on stderr, suite reports on stdout.
    Console,
    /// Everything to the function, suite reports without color.
    #[cfg_attr(
        all(not(feature = "tui"), not(test)),
        expect(dead_code, reason = "only the TUI uses it")
    )]
    To(&'s dyn Fn(&str)),
}

impl Out<'_> {
    /// A line about a step.
    fn line(&self, text: &str) {
        match self {
            Out::Console => eprintln!("{text}"),
            Out::To(f) => f(text),
        }
    }

    /// A command's output, as it came.
    fn output(&self, text: &str) {
        match self {
            Out::Console => eprint!("{text}"),
            Out::To(f) if !text.is_empty() => f(text),
            Out::To(_) => {}
        }
    }

    /// The report of a setup suite.
    fn report(&self, report: &apitest::report::SuiteReport, color: bool) {
        match self {
            Out::Console => print!("{}", report.render_terminal(color)),
            Out::To(f) => f(&report.render_terminal(false)),
        }
    }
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
    let start = on_start(left.as_ref(), &run, project.stale);
    // Another run's setup with a live user (a nextest run) is not stale, whatever the policy.
    if start != Start::Reuse && left.is_some() && session.dir.in_use_by_others()? {
        bail!(
            "another run still uses the setup in {}; start this run when it has ended",
            session.dir.path().display()
        );
    }
    match start {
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
    /// Fails with the first failing step; the later ones don't run. A setup
    /// with a `pause:` step in a run that does not ask runs no step: it
    /// fails with [`SetupSkipped`] under `skip`, else with the policy.
    pub(crate) async fn setup(&self, cfg: &RunConfig) -> Result<()> {
        self.setup_to(cfg, &Out::Console).await
    }

    /// Whether [`Session::setup`] has steps to run: this run owns the
    /// session and the project has any.
    #[cfg_attr(
        not(feature = "tui"),
        expect(dead_code, reason = "only the TUI uses it")
    )]
    pub(crate) fn sets_up(&self) -> bool {
        self.owns && !self.project.setup.is_empty()
    }

    /// [`Session::setup`] with its output going to `out`.
    ///
    /// # Errors
    ///
    /// As [`Session::setup`].
    pub(crate) async fn setup_to(&self, cfg: &RunConfig, out: &Out<'_>) -> Result<()> {
        if !self.owns {
            return Ok(());
        }

        if let Some(e) = unasked(&self.project.setup, cfg, out) {
            return Err(e);
        }

        for step in &self.project.setup {
            let shown = cfg.redactor.redact(&step.to_string());
            out.line(&format!("setup: {shown}"));
            self.run_step(step, cfg, "setup", out)
                .await
                .with_context(|| format!("run setup: {shown}"))?;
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
    /// still run. A `pause:` step in a run that does not ask is passed over,
    /// so the cleanup goes on. Returns whether all of them succeeded.
    pub(crate) async fn teardown(&self, steps: &[RunStep], cfg: &RunConfig) -> bool {
        let mut ok = true;
        for step in steps.iter().rev() {
            let shown = cfg.redactor.redact(&step.to_string());
            if step.pause.is_some() && cfg.interactive != InteractivePolicy::Ask {
                let policy = cfg.interactive;
                eprintln!("teardown: {shown} passed over (interactive policy `{policy}`)");
                continue;
            }

            eprintln!("teardown: {shown}");
            if let Err(e) = self.run_step(step, cfg, "teardown", &Out::Console).await {
                let error = cfg.redactor.redact(&format!("{e:#}"));
                eprintln!("teardown: {shown} failed: {error}");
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

    /// Runs one step of `phase` (`setup` or `teardown`): a shell command in
    /// the project directory, a suite file that must pass, or a pause.
    async fn run_step(
        &self,
        step: &RunStep,
        cfg: &RunConfig,
        phase: &str,
        out: &Out<'_>,
    ) -> Result<()> {
        if let Some(text) = &step.pause {
            pause(phase, text, cfg, out).await?;
        }

        if let Some(line) = &step.run {
            let mut command = tokio::process::Command::from(shell(line));
            command.current_dir(&self.project.root).envs(variables(cfg));
            // Dropping the step (the TUI's second `q` during setup) stops the command.
            let done = command
                .kill_on_drop(true)
                .output()
                .await
                .with_context(|| format!("starting `{line}`"))?;
            // After the step, not live: the output passes the redactor first.
            for stream in [&done.stdout, &done.stderr] {
                out.output(&cfg.redactor.redact(&String::from_utf8_lossy(stream)));
            }

            if !done.status.success() {
                bail!("`{line}` ended with {}", done.status);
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
                out.report(&report, self.color);
                if !report.passed() {
                    return Err(anyhow!("suite '{}' failed", suite.name));
                }
            }
        }

        Ok(())
    }
}

/// The error of a setup with a `pause:` step in `steps` when the run does
/// not ask: [`SetupSkipped`] under `skip`, a plain error under `fail`.
/// `None` when the run asks or no step pauses.
///
/// Call it only for a setup this run owns (after the `owns` check of
/// [`Session::setup`]): a reused setup runs no step, so it must neither ask
/// nor count as skipped.
fn unasked(steps: &[RunStep], cfg: &RunConfig, out: &Out<'_>) -> Option<anyhow::Error> {
    let policy = cfg.interactive;
    if policy == InteractivePolicy::Ask {
        return None;
    }

    let step = steps.iter().find(|s| s.pause.is_some())?;
    let step = cfg.redactor.redact(&step.to_string());
    let why = format!("`{step}` needs a person, and the run's interactive policy is `{policy}`");
    if policy == InteractivePolicy::Skip {
        out.line(&format!(
            "setup: interactive setup skipped, no test runs: {why}"
        ));
        return Some(SetupSkipped(format!("interactive setup skipped: {why}")).into());
    }

    Some(anyhow!("run setup: {why}"))
}

/// Shows the `pause:` step `text` of `phase` to a person through the run's
/// prompter. Continue and skip go on.
///
/// # Errors
///
/// Fails when the person fails, with their redacted note, or aborts, which
/// also cancels the run. Fails when the prompter fails, for example at the
/// end of input.
async fn pause(phase: &str, text: &str, cfg: &RunConfig, out: &Out<'_>) -> Result<()> {
    let redactor = &cfg.redactor;
    let prompt = Prompt {
        kind: PromptKind::Pause,
        test: format!("run {phase}"),
        step: None,
        message: redactor.redact(text),
        last_response: None,
    };
    // shortcut: no process-wide prompt lock; no test runs during setup or teardown.
    match cfg.prompter.ask(prompt).await.context("pause prompt")? {
        Verdict::Continue | Verdict::Answer(_) => Ok(()),
        Verdict::Skip => {
            out.line(&format!("{phase}: pause skipped by a person, going on"));
            Ok(())
        }
        Verdict::Fail(None) => bail!("failed at a pause"),
        Verdict::Fail(Some(note)) => bail!("failed at a pause: {}", redactor.redact(&note)),
        Verdict::Abort => {
            cfg.cancel.cancel();
            bail!("the run was aborted at a pause")
        }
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
/// [`RunConfig::lookup`]: `vars:` (commands too) and `.env` values unless the process
/// environment has the name, then `--var`; plus the base URL.
fn variables(cfg: &RunConfig) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = cfg
        .var_defaults
        .iter()
        .chain(&cfg.command_vars)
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use apitest::config::{ProjectConfig, RunStep};
    use apitest::interactive::InteractivePolicy;
    use apitest::prompt::{Prompt, Prompter, Verdict};
    use apitest::runner::RunConfig;
    use apitest::suite::BoxFut;

    use super::{SetupSkipped, begin, open};

    /// Gives scripted verdicts in order, then reports the end of input, and
    /// keeps every prompt it was shown.
    #[derive(Debug, Default)]
    struct Scripted {
        /// The verdicts still to give.
        answers: Mutex<VecDeque<Verdict>>,
        /// The prompts shown so far.
        seen: Arc<Mutex<Vec<Prompt>>>,
    }

    impl Prompter for Scripted {
        fn ask(&self, prompt: Prompt) -> BoxFut<Verdict> {
            self.seen.lock().unwrap().push(prompt);
            let answer = self.answers.lock().unwrap().pop_front();
            Box::pin(
                async move { answer.ok_or_else(|| anyhow::anyhow!("no answer: end of input")) },
            )
        }
    }

    /// A temporary project directory, removed when the test ends.
    struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Dir {
        /// A new empty directory for the test `name`.
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("apitest-cli-pause-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }

        /// The lines the steps logged so far.
        fn log(&self) -> Vec<String> {
            std::fs::read_to_string(self.0.join("log.txt"))
                .unwrap_or_default()
                .lines()
                .map(|l| l.trim().to_string())
                .collect()
        }
    }

    /// A step that appends `word` to `log.txt`.
    fn log(word: &str) -> RunStep {
        RunStep {
            run: Some(format!("echo {word}>>log.txt")),
            ..RunStep::default()
        }
    }

    /// A `pause:` step with `text`.
    fn pause(text: &str) -> RunStep {
        RunStep {
            pause: Some(text.into()),
            ..RunStep::default()
        }
    }

    /// A project in `dir` whose setup logs `one`, pauses and logs `two`, and
    /// whose teardown pauses and logs `down`.
    fn project(dir: &Dir) -> ProjectConfig {
        ProjectConfig {
            setup: vec![log("one"), pause("plug in the reader"), log("two")],
            teardown: vec![log("down"), pause("unplug the reader")],
            root: dir.0.clone(),
            ..ProjectConfig::default()
        }
    }

    /// A run under `policy` whose person gives `answers`; returns the config
    /// and the prompts the person sees.
    fn cfg(
        policy: InteractivePolicy,
        answers: Vec<Verdict>,
    ) -> (RunConfig, Arc<Mutex<Vec<Prompt>>>) {
        let seen = Arc::default();
        let prompter = Scripted {
            answers: Mutex::new(answers.into()),
            seen: Arc::clone(&seen),
        };
        let cfg = RunConfig {
            interactive: policy,
            ..RunConfig::default()
        }
        .prompter(prompter);
        (cfg, seen)
    }

    /// Runs the setup of `project` with a person who gives `answers`.
    /// Returns the setup outcome and the config.
    async fn set_up(
        project: &ProjectConfig,
        answers: Vec<Verdict>,
    ) -> (anyhow::Result<()>, RunConfig) {
        let (cfg, _) = cfg(InteractivePolicy::Ask, answers);
        let session = open(Some(project), false).unwrap().unwrap();
        (session.setup(&cfg).await, cfg)
    }

    /// `setup_to` hands step lines, command output and skipped pauses to
    /// its function, masked, instead of printing them.
    #[tokio::test]
    async fn setup_output_goes_to_the_function() {
        let dir = Dir::new("out");
        let (cfg, _) = cfg(InteractivePolicy::Ask, vec![Verdict::Skip]);
        cfg.redactor.secret("s3cr3t-word");
        let project = ProjectConfig {
            setup: vec![
                RunStep {
                    run: Some("echo said s3cr3t-word".into()),
                    ..RunStep::default()
                },
                pause("plug in the reader"),
            ],
            ..project(&dir)
        };
        let session = open(Some(&project), false).unwrap().unwrap();
        let said = Mutex::new(vec![]);
        let say = |text: &str| said.lock().unwrap().push(text.trim().to_string());

        session.setup_to(&cfg, &super::Out::To(&say)).await.unwrap();
        assert_eq!(
            *said.lock().unwrap(),
            [
                "setup: run: echo said ***",
                "said ***",
                "setup: pause: plug in the reader",
                "setup: pause skipped by a person, going on",
            ]
        );
    }

    /// Dropping a setup whose command still runs kills the command, so
    /// the TUI can stop a setup that hangs.
    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_setup_kills_its_command() {
        let dir = Dir::new("kill");
        let (cfg, _) = cfg(InteractivePolicy::Ask, vec![]);
        let project = ProjectConfig {
            setup: vec![
                log("start"),
                RunStep {
                    run: Some("sleep 0.3; echo end>>log.txt".into()),
                    ..RunStep::default()
                },
            ],
            ..project(&dir)
        };
        let session = open(Some(&project), false).unwrap().unwrap();
        let said = |_: &str| {};

        let ended = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            session.setup_to(&cfg, &super::Out::To(&said)),
        )
        .await;
        assert!(ended.is_err(), "the setup should still run");
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert_eq!(dir.log(), ["start"]);
    }

    #[tokio::test]
    async fn continue_and_skip_at_a_setup_pause_go_on() {
        for answer in [Verdict::Continue, Verdict::Skip] {
            let dir = Dir::new(&format!("go-{answer:?}"));
            let (setup, _) = set_up(&project(&dir), vec![answer]).await;
            setup.unwrap();
            assert_eq!(dir.log(), ["one", "two"]);
        }
    }

    #[tokio::test]
    async fn fail_at_a_setup_pause_stops_the_setup_with_the_masked_note() {
        let dir = Dir::new("fail");
        let (cfg, seen) = cfg(
            InteractivePolicy::Ask,
            vec![Verdict::Fail(Some("reader s3cr3t-pin broken".into()))],
        );
        cfg.redactor.secret("s3cr3t-pin");
        let project = ProjectConfig {
            setup: vec![pause("type s3cr3t-pin"), log("late")],
            ..project(&dir)
        };
        let session = open(Some(&project), false).unwrap().unwrap();

        let err = format!("{:#}", session.setup(&cfg).await.unwrap_err());

        assert!(
            err.contains("failed at a pause: reader *** broken"),
            "{err}"
        );
        assert!(!err.contains("s3cr3t-pin"), "{err}");
        let seen = seen.lock().unwrap();
        assert_eq!(
            (seen[0].test.as_str(), seen[0].message.as_str()),
            ("run setup", "type ***")
        );
        assert_eq!(dir.log(), [""; 0]);
        assert!(!cfg.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn abort_at_a_setup_pause_cancels_the_run() {
        let dir = Dir::new("abort");
        let (setup, cfg) = set_up(&project(&dir), vec![Verdict::Abort]).await;
        assert!(format!("{:#}", setup.unwrap_err()).contains("aborted at a pause"));
        assert!(cfg.cancel.is_cancelled());
        assert_eq!(dir.log(), ["one"]);
    }

    #[tokio::test]
    async fn the_end_of_input_fails_a_setup_pause() {
        let dir = Dir::new("eof");
        let (setup, _) = set_up(&project(&dir), vec![]).await;
        assert!(format!("{:#}", setup.unwrap_err()).contains("end of input"));
    }

    #[tokio::test]
    async fn a_teardown_pause_asks_and_a_fail_there_keeps_the_rest_going() {
        let dir = Dir::new("teardown");
        let project = project(&dir);
        let (asks, seen) = cfg(InteractivePolicy::Ask, vec![Verdict::Continue]);
        let session = open(Some(&project), false).unwrap().unwrap();
        assert!(session.teardown(&project.teardown, &asks).await);
        assert_eq!(seen.lock().unwrap()[0].test, "run teardown");

        let (fails, _) = cfg(InteractivePolicy::Ask, vec![Verdict::Fail(None)]);
        // The pause runs first (last step first), fails, and `down` still runs.
        assert!(!session.teardown(&project.teardown, &fails).await);
        assert_eq!(dir.log(), ["down", "down"]);
    }

    #[tokio::test]
    async fn skip_skips_a_paused_setup_and_fail_fails_it_without_a_prompt() {
        for policy in [InteractivePolicy::Skip, InteractivePolicy::Fail] {
            let dir = Dir::new(&format!("policy-{policy}"));
            let project = project(&dir);
            let (cfg, seen) = cfg(policy, vec![]);
            let session = open(Some(&project), false).unwrap().unwrap();

            let err = session.setup(&cfg).await.unwrap_err();

            assert_eq!(err.is::<SetupSkipped>(), policy == InteractivePolicy::Skip);
            assert!(
                err.to_string()
                    .contains("`pause: plug in the reader` needs a person"),
                "{err}"
            );
            // No step ran: the setup is never half done.
            assert_eq!(dir.log(), [""; 0]);
            // The teardown passes over its pause and still cleans up.
            assert!(session.teardown(&project.teardown, &cfg).await);
            assert_eq!(dir.log(), ["down"]);
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_stale_teardown_passes_over_its_pause_under_skip() {
        let dir = Dir::new("stale");
        std::fs::create_dir_all(dir.0.join(".apitest")).unwrap();
        std::fs::write(
            dir.0.join(".apitest/state.json"),
            r#"{"version":1,"run":"gone","kept":false,"teardown":[{"run":"echo stale>>log.txt"},{"pause":"unplug the reader"}]}"#,
        )
        .unwrap();
        let project = ProjectConfig {
            setup: vec![log("setup")],
            ..project(&dir)
        };
        let (cfg, seen) = cfg(InteractivePolicy::Skip, vec![]);

        let session = begin(Some(&project), &cfg, false).await.unwrap().unwrap();
        session.setup(&cfg).await.unwrap();

        assert_eq!(dir.log(), ["stale", "setup"]);
        assert!(seen.lock().unwrap().is_empty());
    }

    /// A setup another process still uses (a live nextest run) is not
    /// stale: the run refuses to start instead of tearing it down.
    #[tokio::test]
    async fn a_setup_in_use_by_another_run_is_not_torn_down() {
        let dir = Dir::new("in-use");
        std::fs::create_dir_all(dir.0.join(".apitest")).unwrap();
        std::fs::write(
            dir.0.join(".apitest/state.json"),
            r#"{"version":1,"run":"other","kept":false,"teardown":[{"run":"echo stale>>log.txt"}]}"#,
        )
        .unwrap();
        let user = apitest::lifecycle::RunDir::new(dir.0.join(".apitest"))
            .use_setup()
            .unwrap();
        let project = project(&dir);
        let (cfg, _) = cfg(InteractivePolicy::Skip, vec![]);

        let err = begin(Some(&project), &cfg, false).await.err().unwrap();

        assert!(
            err.to_string()
                .starts_with("another run still uses the setup"),
            "{err:#}"
        );
        assert_eq!(dir.log(), [] as [String; 0]);
        drop(user);
    }
}
