//! The full-screen runner behind `apitest tui`, a prototype of the
//! [TUI design](https://github.com/sunsided/apitest/blob/main/docs/design/tui.md).
//!
//! It follows each run through the library's event stream
//! ([`apitest::events`]): the run runs on a task of its own, and the UI
//! folds its events into its state as they arrive.
//!
//! ```mermaid
//! flowchart LR
//!     keys[key reader thread] -->|KeyEvent| loop[event loop]
//!     run[run task: observe_run] -->|Event| loop
//!     watcher[notify watcher] -->|changed path| loop
//!     run -->|Prompt, through TuiPrompter| loop
//!     loop -->|Verdict| run
//!     loop -->|Action::Run, a watch rerun| run
//!     loop -->|Action::Send| call[call task: call_tab::send]
//!     call -->|masked response| loop
//!     loop -->|Action::Load, x| load[load task: run_load]
//!     load -->|LoadTick| loop
//!     loop -->|draw| screen[terminal]
//! ```

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use ratatui::crossterm::event::Event as CtEvent;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use apitest::config::Regression;
use apitest::events::Event;
use apitest::interactive::under_agent;
use apitest::runner::{RunConfig, Selection};
use apitest::suite::Suite;

use super::{app, call_tab, cargo, driver, env_tab, history, prompt, watch};

use super::baseline::{Basis, Thresholds};
use super::terminal::{Console, Screen};
use app::{Action, App};
use call_tab::send::Outcome;
use driver::{ActiveLoad, ActiveRun, Runner};
use watch::{Debounce, Watcher, until};

use super::load_tab::LoadProfile;
use watch::Watched;

/// How often the screen redraws without an event, for spinners and
/// elapsed times.
const TICK: Duration = Duration::from_millis(250);

/// Events folded in before the next redraw, so a burst of them doesn't
/// cost a frame each.
const BATCH: usize = 512;

/// Where every refusal to start points instead.
const USE_RUN: &str = "use `apitest run` (add `--events ndjson` for live progress)";

/// What `apitest tui` runs.
pub(crate) struct Options<'a> {
    /// The loaded suites.
    pub suites: Vec<Suite>,
    /// The run configuration. Its variables are checked here: if the check
    /// fails, the UI opens on the Env tab and starts no run until a reload
    /// of watch mode passes it. Each run gets its own event sink in place
    /// of [`RunConfig::events`].
    pub cfg: RunConfig,
    /// The file each suite was loaded from, by suite name, for `e`. A suite
    /// left out (the CLI rejects names that two suites share, but other
    /// callers may not) makes `e` say so instead of guessing a file.
    pub files: HashMap<String, PathBuf>,
    /// The directory finished runs are written to; `None` writes nothing
    /// (`--no-history`).
    pub history: Option<PathBuf>,
    /// The `--tags` expression the suites were loaded with: runs of a
    /// tag-filtered set are recorded as narrowed, never as full runs.
    pub tags: Option<String>,
    /// Whether the suites are only some of the project's, such as named
    /// files: a lockfile update (`u`) then keeps the recorded usage of the
    /// others, as `apitest run --update-lock` does. `--tags` counts too.
    pub partial: bool,
    /// When a duration counts as changed against its baseline
    /// (`tui.regression` in `apitest.nova`).
    pub regression: Regression,
    /// Watch mode; `None` leaves it out.
    pub watch: Option<Watch>,
    /// How the Load tab's runs run.
    pub load: LoadProfile,
    /// Whether to capture the mouse for clicks and the wheel; off
    /// (`--no-mouse`) leaves it to the terminal, for selecting text.
    pub mouse: bool,
    /// Runs Rust suites under cargo instead of [`Options::suites`]
    /// (`--cargo`): their test processes send their events back.
    pub cargo: Option<cargo::Cargo>,
    /// The project's setup steps, which run once the screen is up and
    /// before the first run; `None` when there are none to run.
    pub setup: Option<SetupFn<'a>>,
}

/// Starts the project's setup steps with the UI's run configuration (its
/// prompter asks in the UI) and a sender for their output.
pub(crate) type SetupFn<'a> =
    Box<dyn FnOnce(RunConfig, UnboundedSender<String>) -> SetupTask<'a> + 'a>;

/// The setup steps in flight.
pub(crate) type SetupTask<'a> = Pin<Box<dyn Future<Output = Result<()>> + 'a>>;

/// The setup steps while they run inside the UI, with their output.
struct Setting<'a> {
    /// The steps.
    task: SetupTask<'a>,
    /// What they print.
    output: UnboundedReceiver<String>,
}

/// What the setup steps did next.
enum SetupNews {
    /// They printed this.
    Output(String),
    /// They ended.
    Done(Result<()>),
}

/// Watch mode's inputs.
pub(crate) struct Watch {
    /// Whether it starts on (`--watch`); `w` toggles it.
    pub on: bool,
    /// The files to watch.
    pub paths: Watched,
    /// Loads the configuration and the suites again, as at the start. The
    /// UI checks the variables, as for [`Options::cfg`].
    pub reload: Box<dyn FnMut() -> Result<Loaded>>,
}

/// What a reload of watch mode loaded.
pub(crate) struct Loaded {
    /// The suites, as [`Options::suites`].
    pub suites: Vec<Suite>,
    /// The run configuration, as [`Options::cfg`].
    pub cfg: RunConfig,
    /// The file of each suite, as [`Options::files`].
    pub files: HashMap<String, PathBuf>,
    /// The files to watch from now on.
    pub paths: Watched,
}

/// Watch mode in the event loop.
struct Watching {
    /// Reloads; `None` without watch mode.
    reload: Option<Box<dyn FnMut() -> Result<Loaded>>>,
    /// The files watched.
    paths: Watched,
    /// The `notify` watcher and its channel.
    watcher: Watcher,
    /// Turns a burst of changes into one.
    debounce: Debounce,
    /// Changes that wait for the cancelled run to end.
    queued: BTreeSet<PathBuf>,
}

impl Watching {
    /// Watch mode without a reload: `w` says it is not available.
    fn off() -> Self {
        Self {
            reload: None,
            paths: Watched::default(),
            watcher: Watcher::default(),
            debounce: Debounce::new(watch::WINDOW),
            queued: BTreeSet::new(),
        }
    }

    /// Starts or stops the watcher as `app` says watch mode is. Changes not
    /// acted on yet are dropped when it goes off.
    fn follow(&mut self, app: &mut App) {
        if app.watch != Some(true) {
            self.watcher.stop();
            self.debounce.take();
            self.queued.clear();
            return;
        }

        if let Err(e) = self.watcher.start(&self.paths) {
            app.watch = Some(false);
            app.notice = Some(format!("watch mode failed: {e:#}"));
        }
    }

    /// The debounced changes are due: they cancel the `active` run and
    /// wait for it to end, or without one rerun now. Quitting drops them.
    fn changed(
        &mut self,
        app: &mut App,
        active: Option<&ActiveRun>,
        runner: &mut Runner,
    ) -> Option<ActiveRun> {
        self.queued.extend(self.debounce.take());
        match active {
            // Quitting waits for this run; a rerun would not be seen.
            _ if app.quitting => {
                self.queued.clear();
                None
            }
            // The changes wait for the load run to end.
            _ if app.load.running() => {
                app.notice = Some("files changed: rerun after the load run".into());
                None
            }
            Some(run) => {
                run.cancel.cancel();
                // After the cancel: the closed prompt fails its test, and its cleanups run.
                app.withdraw_prompt();
                app.notice = Some("files changed: stopping the run to rerun".into());
                None
            }
            None => self.rerun(app, runner),
        }
    }

    /// Reloads and starts the run the queued changes call for, if any: the
    /// changed suites, or everything selected after a configuration change.
    /// A failing reload leaves a notice and starts nothing, and so does one
    /// whose variables don't resolve, which shows them on the Env tab.
    fn rerun(&mut self, app: &mut App, runner: &mut Runner) -> Option<ActiveRun> {
        if self.queued.is_empty() || app.done() {
            return None;
        }

        let changed = std::mem::take(&mut self.queued);
        let reload = self.reload.as_mut()?;
        let loaded = reload().and_then(|l| Ok((ready(l.cfg)?.1, l.suites, l.files, l.paths)));
        let (cfg, suites, files, paths) = match loaded {
            Ok(l) => l,
            Err(e) => {
                let e = runner.cfg.redactor.redact(&format!("{e:#}"));
                app.notice = Some(format!("not rerun: {e}"));
                return None;
            }
        };

        let only = Some(watch::suites_of(&changed, &files))
            .filter(|names| self.paths.only_suites(&changed) && !names.is_empty());
        let checked = env_tab::EnvTab::check(&cfg);
        app.reloaded(suites.iter().map(|s| s.name.clone()).collect(), files);
        app.contracts.load(&suites, &cfg);
        app.call.load(&suites, &cfg);
        app.load.list(&suites, &cfg.redactor);
        runner.reload(suites, cfg);
        self.paths = paths;
        self.follow(app);
        app.checked(checked);

        let Action::Run(select) = app.rerun(app.base.clone()) else {
            return None;
        };
        let run = runner.start(select, only.as_ref());
        app.run_started(Instant::now());
        let names: Vec<String> = changed
            .iter()
            .filter_map(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .collect();
        app.notice = Some(format!("changed: {}", names.join(", ")));
        Some(run)
    }
}

/// Fails unless stdin and stdout are terminals and no coding agent runs
/// this process (see [`under_agent`]).
///
/// # Errors
///
/// Names the reason and points to `apitest run`.
pub(crate) fn preflight() -> Result<()> {
    let terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    refusal(terminal, under_agent(|n| std::env::var(n).ok()))
}

/// [`preflight`] for a given terminal and agent state.
fn refusal(terminal: bool, agent: bool) -> Result<()> {
    if !terminal {
        bail!("apitest tui needs a terminal; {USE_RUN}");
    }

    if agent {
        bail!("apitest tui is not for coding agents (APITEST_AGENT is set); {USE_RUN}");
    }

    Ok(())
}

/// Runs the UI until the user quits, starting with a run of the selected
/// tests. Call it on the thread that drives the runtime (`block_on`): a
/// panic there restores the terminal, panics elsewhere become test
/// failures or a crashed run and stay off the screen.
///
/// # Errors
///
/// Fails on a conflicting selection in `cfg`, when the terminal fails, or
/// with the setup steps' error. Callers check for a terminal first
/// ([`preflight`]).
pub(crate) async fn run(mut opts: Options<'_>) -> Result<()> {
    let mouse = opts.mouse;
    let setup = opts.setup.take();
    let (mut app, mut runner, mut watching) = prepare(opts)?;
    let setting = setup.map(|start| {
        let (tx, output) = unbounded_channel();
        Setting {
            task: start(runner.cfg.clone(), tx),
            output,
        }
    });
    let mut screen = Screen::enter(mouse)?;
    let result = event_loop(&mut screen, &mut app, &mut runner, &mut watching, setting).await;
    app.call.cancel();
    screen.leave()?;
    // The setup steps printed into the UI; the terminal keeps their output.
    for line in &app.setup_log {
        eprintln!("{line}");
    }

    result
}

/// The UI's first state, the runner of `opts` and its watch mode.
///
/// # Errors
///
/// Fails on a conflicting selection in the configuration.
fn prepare(opts: Options<'_>) -> Result<(App, Runner, Watching)> {
    let (base, cfg) = ready(opts.cfg)?;
    let mut app = App::new(base, opts.files);
    app.checked(env_tab::EnvTab::check(&cfg));
    if let Some(dir) = opts.history {
        let mut basis = Basis::suites(opts.suites.iter().map(|s| s.name.clone()).collect());
        if opts.cargo.is_some() {
            // The first list step fills it in.
            basis.mode = history::Mode::Cargo;
        }
        app.with_history(dir, basis, Thresholds::from(&opts.regression));
    }

    let partial = opts.partial || opts.tags.is_some();
    app.tags = opts.tags;
    app.contracts.load(&opts.suites, &cfg);
    app.call.load(&opts.suites, &cfg);
    app.load.list(&opts.suites, &cfg.redactor);
    app.load.profile = opts.load;
    let mut watching = Watching::off();
    if let Some(w) = opts.watch {
        app.watch = Some(w.on);
        watching.reload = Some(w.reload);
        watching.paths = w.paths;
    }

    if opts.cargo.is_some() {
        app.no_baseline = Some("tests not listed yet");
        app.rustflags = cargo::rustflags_env(std::env::vars());
    }
    let mut runner = Runner::new(opts.suites, cfg);
    runner.partial = partial;
    runner.cargo = opts.cargo;
    Ok((app, runner, watching))
}

/// `cfg` and its selection. Under the interactive policy `ask`, tests ask
/// the person in a modal ([`Runner::new`] plugs the prompter in).
///
/// # Errors
///
/// Fails on a conflicting selection.
fn ready(cfg: RunConfig) -> Result<(Selection, RunConfig)> {
    Ok((cfg.selection()?, cfg))
}

/// Draws, reads keys and clicks, run events, load ticks and changed files, and starts
/// runs and load runs, until the user quits. A change during a run cancels
/// it, and the rerun starts once the run, its cleanups and the run
/// fixtures' teardown ended; during a load run it waits for that to end.
#[expect(
    clippy::cognitive_complexity,
    reason = "one arm per source the loop waits on; each arm already hands off to a function"
)]
async fn event_loop(
    screen: &mut impl Console,
    app: &mut App,
    runner: &mut Runner,
    watch: &mut Watching,
    setting: Option<Setting<'_>>,
) -> Result<()> {
    let mut steps = SetupSteps {
        running: setting,
        failed: None,
    };
    let mut active = steps.start(app, runner);
    let mut load: Option<ActiveLoad> = None;
    watch.follow(app);
    let mut tick = tokio::time::interval(TICK);
    while !app.done() {
        app.drop_withdrawn_prompt();
        screen.draw(app, Instant::now())?;
        tokio::select! {
            input = screen.next_input() => {
                let action = match input {
                    Some(CtEvent::Key(key)) => app.on_key(key),
                    Some(CtEvent::Mouse(m)) => app.on_mouse(m),
                    Some(_) => Action::None,
                    None => bail!("the terminal's input ended"),
                };
                match action {
                    Action::AbortSetup => steps.stop(app),
                    action => act(screen, app, runner, watch, action, &mut active, &mut load),
                }
            }
            news = steps.news() => {
                if steps.on_news(app, news, &runner.cfg.redactor) {
                    active = first_run(app, runner);
                }
            }
            ended = next_call(app.call.task.as_mut()) => app.call.ended(ended),
            Some(asked) = runner.prompts.recv() => open_prompt(app, active.as_ref(), asked),
            news = next_load(load.as_mut()) => {
                if on_load_news(app, &mut load, news, &runner.cfg.redactor) && active.is_none() {
                    active = watch.rerun(app, runner);
                }
            }
            event = next_event(active.as_mut()) => {
                if fold(app, active.as_mut(), event) && let Some(run) = active.take() {
                    app.run_done(run.task.await);
                    // The run may have written the lockfile.
                    app.contracts.load(runner.suites(), &runner.cfg);
                    active = watch.rerun(app, runner);
                }
            }
            Some(path) = watch.watcher.rx.recv() => {
                if app.watch == Some(true) {
                    watch.debounce.add(path, Instant::now());
                }
            }
            () = until(watch.debounce.deadline()) => {
                if let Some(run) = watch.changed(app, active.as_ref(), runner) {
                    active = Some(run);
                }
            }
            _ = tick.tick() => {}
        }
    }

    steps.failed.map_or(Ok(()), Err)
}

/// Starts the first run of the selected tests, unless something keeps it.
fn first_run(app: &mut App, runner: &mut Runner) -> Option<ActiveRun> {
    let first = app.rerun(app.base.clone());
    start(app, runner, first)
}

/// Sends `req` from the Call tab on a task of its own, under the current
/// configuration and with the loaded contracts.
fn send_call(runner: &Runner, req: call_tab::send::Request) -> JoinHandle<Outcome> {
    let contracts = runner.suites().iter().flat_map(|s| s.contracts.clone());
    let contracts = contracts.collect();
    tokio::spawn(call_tab::send::send(runner.cfg.clone(), contracts, req))
}

/// The project's setup steps inside the UI: while they run, and why they
/// failed, which is the UI's result once it closed.
struct SetupSteps<'a> {
    /// The steps, while they run.
    running: Option<Setting<'a>>,
    /// Why they failed or were stopped.
    failed: Option<anyhow::Error>,
}

impl SetupSteps<'_> {
    /// Shows the steps as running, or without any starts the first run.
    fn start(&self, app: &mut App, runner: &mut Runner) -> Option<ActiveRun> {
        if self.running.is_none() {
            return first_run(app, runner);
        }

        app.setting_up();
        None
    }

    /// The next output or the end of the steps, output first; output sent
    /// in the poll they ended in is still queued at the end. Never resolves
    /// without steps running.
    async fn news(&mut self) -> SetupNews {
        let Some(s) = self.running.as_mut() else {
            return std::future::pending().await;
        };
        tokio::select! {
            biased;
            Some(text) = s.output.recv() => SetupNews::Output(text),
            done = &mut s.task => SetupNews::Done(done),
        }
    }

    /// Shows `news` of the steps. Returns whether they passed, so the
    /// first run may start.
    fn on_news(
        &mut self,
        app: &mut App,
        news: SetupNews,
        redactor: &apitest::redact::Redactor,
    ) -> bool {
        let done = match news {
            SetupNews::Output(text) => {
                app.setup_output(&text);
                return false;
            }
            SetupNews::Done(done) => done,
        };
        // What the steps printed in the poll they ended in.
        if let Some(mut s) = self.running.take() {
            while let Ok(text) = s.output.try_recv() {
                app.setup_output(&text);
            }
        }

        match done {
            Ok(()) => app.setup_done(Ok(())),
            Err(e) => {
                app.setup_done(Err(redactor.redact(&format!("{e:#}"))));
                self.failed = Some(e);
                false
            }
        }
    }

    /// The second `q` during setup: drops the steps, which kills a command
    /// of theirs that still runs.
    fn stop(&mut self, app: &mut App) {
        if self.running.take().is_some() {
            app.setup_done(Err("stopped by the person".into()));
            self.failed = Some(anyhow::anyhow!("setup stopped by the person"));
        }
    }
}

/// The end of the call in flight; never resolves without one.
async fn next_call(
    call: Option<&mut JoinHandle<Outcome>>,
) -> Result<Outcome, tokio::task::JoinError> {
    match call {
        Some(task) => task.await,
        None => std::future::pending().await,
    }
}

/// Hands the Call tab's body to the editor in a temporary `.json` file
/// and takes back what it saved.
fn edit_body(screen: &mut impl Console, app: &mut App) {
    let edited = (|| -> Result<String> {
        let file = tempfile::Builder::new().suffix(".json").tempfile()?;
        std::fs::write(file.path(), &app.call.form.body)?;
        screen.edit(file.path())?;
        let body = std::fs::read_to_string(file.path());
        body.context("reading the body back: save it as UTF-8 text")
    })();
    match edited {
        Ok(body) => app.call.form.body = body,
        Err(e) => app.notice = Some(format!("{e:#}")),
    }
}

/// Does what a key's `action` asks for: starts a run, a load run or a
/// call, follows watch mode, opens the editor. Then stops the `load` run if `x` or `q`
/// asked for that.
fn act(
    screen: &mut impl Console,
    app: &mut App,
    runner: &mut Runner,
    watch: &mut Watching,
    action: Action,
    active: &mut Option<ActiveRun>,
    load: &mut Option<ActiveLoad>,
) {
    if matches!(
        action,
        Action::Run(_) | Action::UpdateLock(_) | Action::Load { .. }
    ) {
        refresh_commands(app, runner);
    }

    match action {
        // The event loop holds the setup steps and stops them itself.
        Action::None | Action::AbortSetup => {}
        Action::Run(select) => *active = start(app, runner, Action::Run(select)),
        Action::UpdateLock(select) => {
            *active = Some(runner.start_locking(select));
            app.run_started(Instant::now());
        }
        Action::Load { suite, test } => {
            *load = runner.start_load(&suite, &test, &app.load.profile);
            if load.is_none() {
                let error = runner
                    .cfg
                    .redactor
                    .redact(&format!("no suite named {suite}"));
                app.load_done(Err(error), Instant::now());
            }
        }
        Action::Stop => {
            if let Some(run) = active {
                run.cancel.cancel();
            }
        }
        Action::Watch => watch.follow(app),
        Action::Edit(path) => {
            if let Err(e) = screen.edit(&path) {
                app.notice = Some(format!("{e:#}"));
            }
        }
        Action::Send(req) => app.call.task = Some(send_call(runner, *req)),
        Action::EditBody => edit_body(screen, app),
    }

    if let Some(l) = load
        && app.load.run.as_ref().is_some_and(|r| r.stopping)
    {
        l.cancel.cancel();
    }
}

/// Folds what the `load` run sent into `app`. Once it ended, its last
/// ticks and then its report or panic, masked by `redactor`, go there, and
/// `load` is cleared. Returns whether it ended.
fn on_load_news(
    app: &mut App,
    load: &mut Option<ActiveLoad>,
    news: LoadNews,
    redactor: &apitest::redact::Redactor,
) -> bool {
    let result = match news {
        LoadNews::Event(event) => {
            fold_load(app, load.as_mut(), &event);
            return false;
        }
        LoadNews::Done(result) => result,
    };

    if let Some(mut l) = load.take() {
        while let Some(e) = l.rx.try_recv() {
            app.load.on_event(&e);
        }
    }

    let end = result.map_err(|e| redactor.redact(&format!("the load run crashed: {e}")));
    app.load_done(end, Instant::now());
    true
}

/// Fetches again the `vars:` command values past their `ttl` before a run
/// (see [`crate::command_vars::refresh`]); a failure is a notice, and the
/// run goes on with the old value.
fn refresh_commands(app: &mut App, runner: &mut Runner) {
    if let Err(e) = crate::command_vars::refresh(&mut runner.cfg) {
        app.notice = Some(runner.cfg.redactor.redact(&format!("{e:#}")));
    }
}

/// Starts the run `action` asks for, if it is one, and shows it in `app`.
fn start(app: &mut App, runner: &mut Runner, action: Action) -> Option<ActiveRun> {
    let Action::Run(select) = action else {
        return None;
    };
    let run = runner.start(select, None);
    app.run_started(Instant::now());
    Some(run)
}

/// Opens `asked` in `app`, unless the `active` run is cancelled: a prompt
/// sent just before watch mode cancelled it is dropped, and fails as
/// cancelled.
fn open_prompt(app: &mut App, active: Option<&ActiveRun>, asked: prompt::Asked) {
    if !active.is_some_and(|run| run.cancel.is_cancelled()) {
        app.prompt(asked);
    }
}

/// The next event of the active run; never resolves without one.
async fn next_event(active: Option<&mut ActiveRun>) -> Option<Event> {
    match active {
        Some(run) => run.rx.recv().await,
        None => std::future::pending().await,
    }
}

/// What a load run sent.
enum LoadNews {
    /// An event, of which only ticks matter.
    Event(Event),
    /// It ended: with its report, or a panic.
    Done(Result<apitest::load::LoadReport, tokio::task::JoinError>),
}

/// The next event of the load run, or its end once every event before it
/// was taken; never resolves without a load run.
async fn next_load(load: Option<&mut ActiveLoad>) -> LoadNews {
    let Some(l) = load else {
        return std::future::pending().await;
    };

    tokio::select! {
        biased;
        Some(event) = l.rx.recv() => LoadNews::Event(event),
        result = &mut l.task => LoadNews::Done(result),
    }
}

/// Folds `event` and the load run's other queued ticks (up to [`BATCH`])
/// into `app`. Steps and logs of its iterations arrive too and are
/// dropped here, so they never cost a frame each.
fn fold_load(app: &mut App, mut load: Option<&mut ActiveLoad>, event: &Event) {
    app.load.on_event(event);
    for _ in 0..BATCH {
        match load.as_deref_mut().and_then(|l| l.rx.try_recv()) {
            Some(e) => app.load.on_event(&e),
            None => return,
        }
    }
}

/// Folds `event` and whatever else is queued (up to [`BATCH`]) into `app`.
/// Returns whether the stream ended: with `RunFinished`, or closed without.
fn fold(app: &mut App, mut active: Option<&mut ActiveRun>, event: Option<Event>) -> bool {
    let mut next = event;
    for _ in 0..BATCH {
        let Some(event) = next else {
            app.stream_closed(Instant::now());
            return true;
        };
        let last = matches!(event, Event::RunFinished { .. });
        app.on_event(&event, Instant::now());
        if last {
            return true;
        }

        match active.as_deref_mut().map(|run| run.rx.try_recv()) {
            Some(Some(e)) => next = Some(e),
            _ => return false,
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ratatui::crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    use apitest::context::Scope;
    use apitest::dsl::step;
    use apitest::events::RunOutcome;
    use apitest::interactive::InteractivePolicy;
    use apitest::load::{Executor, Threshold};
    use apitest::runner::{Requires, Selection};
    use apitest::suite::TestOpts;

    use super::*;
    use crate::tui::app::tests::{finished, key};
    use crate::tui::{baseline, contracts, history, run_tab, tree};

    /// A console that draws on ratatui's `TestBackend` and presses each
    /// scripted key once the screen shows its cue.
    struct Scripted {
        /// The cue to wait for and the key to press or click then, in order.
        script: VecDeque<(&'static str, CtEvent)>,
        /// Every screen drawn, one string per frame.
        frames: Vec<String>,
        /// The files `e` asked to open.
        edits: Vec<PathBuf>,
        /// Where a [`touch`] key sends its path, as the watcher would.
        changes: Option<tokio::sync::mpsc::UnboundedSender<PathBuf>>,
        /// The paths [`touch`] keys stand for, by number.
        touched: Vec<PathBuf>,
        /// What the editor saves, in order: each `edit` writes the next
        /// into its file; without one it fails.
        saves: VecDeque<String>,
    }

    impl Scripted {
        /// A console that presses the keys of `script`; the input ends
        /// after it.
        fn new(script: &[(&'static str, KeyEvent)]) -> Self {
            let keys: Vec<_> = script.iter().map(|&(c, k)| (c, CtEvent::Key(k))).collect();
            Self::events(&keys)
        }

        /// A console that plays `script`, keys and clicks; the input ends
        /// after it.
        fn events(script: &[(&'static str, CtEvent)]) -> Self {
            Self {
                script: script.iter().cloned().collect(),
                frames: vec![],
                edits: vec![],
                changes: None,
                touched: vec![],
                saves: VecDeque::new(),
            }
        }

        /// Whether any frame drawn so far contains `text`.
        fn showed(&self, text: &str) -> bool {
            self.frames.iter().any(|f| f.contains(text))
        }
    }

    impl Console for Scripted {
        /// Draws `app` 100 by 30 and keeps the frame.
        fn draw(&mut self, app: &App, now: Instant) -> Result<()> {
            self.frames
                .push(crate::tui::ui::tests::screen(app, now, 100, 30));
            Ok(())
        }

        /// The next scripted key once the last frame shows its cue: until
        /// then pending, and polled again after the next redraw. A
        /// [`touch`] key is not passed on: it changes its file instead.
        async fn next_input(&mut self) -> Option<CtEvent> {
            loop {
                let (cue, _) = self.script.front()?;
                if !self.frames.last().is_some_and(|f| f.contains(cue)) {
                    std::future::pending::<()>().await;
                }

                let (_, input) = self.script.pop_front()?;
                let CtEvent::Key(KeyEvent {
                    code: KeyCode::F(n),
                    ..
                }) = input
                else {
                    return Some(input);
                };
                let path = watch::absolute(&self.touched[usize::from(n)]);
                self.changes.as_ref().unwrap().send(path).unwrap();
            }
        }

        /// Records `path` and writes the next of [`Scripted::saves`] into
        /// it, or fails, as without an editor.
        fn edit(&mut self, path: &Path) -> Result<()> {
            self.edits.push(path.to_path_buf());
            let Some(text) = self.saves.pop_front() else {
                bail!("no editor here")
            };
            Ok(std::fs::write(path, text)?)
        }
    }

    /// A key press of `code` without modifiers.
    fn code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Stands for a change of the console's `touched[n]`, which the
    /// console sends to the event loop as the watcher would. No `F` key is
    /// bound.
    fn touch(n: u8) -> KeyEvent {
        code(KeyCode::F(n))
    }

    /// Suite `s`, with a run fixture whose teardown fails, a test with
    /// nested steps, a log line and a failing cleanup, a failing test and
    /// one that pauses for the person; and suite `broken`, whose setup
    /// fails.
    fn suites() -> Vec<Suite> {
        let s = Suite::new("s")
            .fixture_with_teardown(
                "db",
                Scope::Run,
                |_cx| async { Ok(1) },
                |_cx| async { bail!("db gone") },
            )
            .test("ok", |cx| async move {
                cx.log("hello from ok");
                cx.defer("drop", |_| async { bail!("cleanup boom") });
                step("outer", step("inner", async { Ok(()) })).await
            })
            .test("bad", |_cx| async { bail!("boom") })
            .test_with("ask", TestOpts::interactive(), |cx| async move {
                cx.pause("plug in the reader").await
            });
        let broken = Suite::new("broken")
            .setup(|_cx| async { bail!("no db") })
            .test("never", |_cx| async { Ok(()) });
        vec![s, broken]
    }

    /// Options for `suites`, with `s` loaded from `s.rhai`, asking the
    /// person as `--interactive ask` would.
    fn options(suites: Vec<Suite>) -> Options<'static> {
        let cfg = RunConfig {
            interactive: InteractivePolicy::Ask,
            ..RunConfig::default()
        };
        Options {
            suites,
            cfg,
            files: [("s".to_string(), PathBuf::from("s.rhai"))].into(),
            history: None,
            tags: None,
            partial: false,
            regression: Regression::default(),
            watch: None,
            load: LoadProfile::default(),
            mouse: true,
            cargo: None,
            setup: None,
        }
    }

    /// Runs the event loop on `console` until it ends, or fails the test
    /// after 20 s with the last frame.
    async fn drive(console: &mut Scripted, opts: Options<'_>) -> (App, Result<()>) {
        drive_with(console, opts, None).await
    }

    /// [`drive`] with the project's setup steps as `setting`.
    async fn drive_with(
        console: &mut Scripted,
        opts: Options<'_>,
        setting: Option<Setting<'_>>,
    ) -> (App, Result<()>) {
        let (mut app, mut runner, mut watching) = prepare(opts).unwrap();
        watching.debounce = Debounce::new(Duration::from_millis(20));
        console.changes = Some(watching.watcher.tx.clone());
        let ended = tokio::time::timeout(
            Duration::from_secs(20),
            event_loop(console, &mut app, &mut runner, &mut watching, setting),
        )
        .await;
        let result = ended.unwrap_or_else(|_| panic!("stuck at:\n{:?}", console.frames.last()));
        (app, result)
    }

    /// Setup steps that print `seed` and take 100 ms, then mark `done`.
    fn slow_setup(done: &Arc<AtomicUsize>) -> Setting<'static> {
        let (tx, output) = unbounded_channel();
        let done = Arc::clone(done);
        Setting {
            task: Box::pin(async move {
                tx.send("setup: seed".into()).unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                done.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            output,
        }
    }

    /// A suite whose one test fails unless the setup marked `done` first.
    fn after_setup(done: &Arc<AtomicUsize>) -> Vec<Suite> {
        let done = Arc::clone(done);
        vec![Suite::new("p").test("t", move |_cx| {
            let done = Arc::clone(&done);
            async move {
                anyhow::ensure!(done.load(Ordering::SeqCst) == 1, "ran before setup");
                Ok(())
            }
        })]
    }

    /// The setup steps run with the screen up, their output in the status
    /// line, and the first run starts once they passed.
    #[tokio::test]
    async fn setup_runs_inside_the_ui_before_the_first_run() {
        let done = Arc::new(AtomicUsize::new(0));
        let mut console = Scripted::new(&[("run #1 · passed", key('q'))]);
        let opts = options(after_setup(&done));
        let (app, result) = drive_with(&mut console, opts, Some(slow_setup(&done))).await;
        result.unwrap();

        assert!(
            console.frames[0].contains("setup: starting"),
            "{}",
            console.frames[0]
        );
        assert!(console.showed("setup: seed"));
        assert_eq!(app.setup, app::Setup::Done);
        assert_eq!(app.setup_log, ["setup: seed"]);
    }

    /// A failed setup shows why and starts no run, also when asked for one;
    /// its error is the UI's result.
    #[tokio::test]
    async fn a_failed_setup_starts_no_run() {
        let (tx, output) = unbounded_channel();
        let setting = Setting {
            task: Box::pin(async move {
                tx.send("setup: ./seed.sh".into()).unwrap();
                bail!("`./seed.sh` ended with exit status: 1")
            }),
            output,
        };
        let mut console = Scripted::new(&[
            ("setup failed", key('a')),
            ("setup failed, nothing runs", key('q')),
        ]);
        let (app, result) = drive_with(&mut console, options(suites()), Some(setting)).await;

        let err = result.unwrap_err().to_string();
        assert_eq!(err, "`./seed.sh` ended with exit status: 1");
        assert!(
            console.showed("setup failed, nothing runs: `./seed.sh` ended with exit status: 1")
        );
        assert!(!console.showed("run #1"));
        assert_eq!(app.setup_log, ["setup: ./seed.sh"]);
    }

    /// A project's real setup steps in the UI: a `pause:` between two
    /// commands asks in the modal, and `Enter` lets the setup go on to the
    /// first run.
    #[tokio::test]
    async fn a_setup_pause_asks_in_the_modal() {
        use apitest::config::{ProjectConfig, RunStep};

        let dir = tempfile::tempdir().unwrap();
        let run = |line: &str| RunStep {
            run: Some(line.into()),
            ..RunStep::default()
        };
        let pause = RunStep {
            pause: Some("connect the card".into()),
            ..RunStep::default()
        };
        let project = ProjectConfig {
            setup: vec![run("echo one>>log.txt"), pause, run("echo two>>log.txt")],
            root: dir.path().to_path_buf(),
            ..ProjectConfig::default()
        };
        let session = crate::lifecycle::open(Some(&project), false)
            .unwrap()
            .unwrap();
        let opts = options(vec![Suite::new("p").test("t", |_cx| async { Ok(()) })]);
        let (mut app, mut runner, mut watching) = prepare(opts).unwrap();
        let (tx, output) = unbounded_channel();
        let start = crate::tui::setup_job(&session).expect("the project sets up");
        let setting = Setting {
            task: start(runner.cfg.clone(), tx),
            output,
        };
        // The modal's title: the step line names the pause before it opens.
        let mut console = Scripted::new(&[
            ("⏸ waiting for you", code(KeyCode::Enter)),
            ("run #1 · passed", key('q')),
        ]);

        let ended = tokio::time::timeout(
            Duration::from_secs(20),
            event_loop(
                &mut console,
                &mut app,
                &mut runner,
                &mut watching,
                Some(setting),
            ),
        )
        .await;
        let result = ended.unwrap_or_else(|_| panic!("stuck at:\n{:?}", console.frames.last()));
        result.unwrap();

        let log = std::fs::read_to_string(dir.path().join("log.txt")).unwrap();
        assert_eq!(log.split_whitespace().collect::<Vec<_>>(), ["one", "two"]);
        assert_eq!(app.setup, app::Setup::Done);
    }

    /// A second `q` during setup stops it: the steps are dropped, the UI
    /// quits, and its result is the stop.
    #[tokio::test]
    async fn a_second_q_stops_a_setup_that_hangs() {
        /// Counts its drop.
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicUsize::new(0));
        let guard = Dropped(Arc::clone(&dropped));
        let (tx, output) = unbounded_channel();
        let setting = Setting {
            task: Box::pin(async move {
                let _guard = guard;
                tx.send("setup: run: ./wait-for-db.sh".into()).unwrap();
                std::future::pending().await
            }),
            output,
        };
        let mut console = Scripted::new(&[
            ("wait-for-db", key('q')),
            ("q again stops it", key('q')),
            // Never shown: the loop must end without this key.
            ("\u{0}", key('q')),
        ]);
        let opts = options(vec![Suite::new("p").test("t", |_cx| async { Ok(()) })]);
        let (app, result) = drive_with(&mut console, opts, Some(setting)).await;

        let err = result.unwrap_err().to_string();
        assert_eq!(err, "setup stopped by the person");
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(app.done());
        assert!(!console.showed("run #1"));
    }

    /// `q` during setup waits for it to finish, then quits without a run.
    #[tokio::test]
    async fn quitting_during_setup_lets_it_finish() {
        let done = Arc::new(AtomicUsize::new(0));
        // The second cue never shows: the input stays open, as a terminal's does.
        let mut console = Scripted::new(&[("setup: seed", key('q')), ("\u{0}", key('q'))]);
        let opts = options(after_setup(&done));
        let (_, result) = drive_with(&mut console, opts, Some(slow_setup(&done))).await;
        result.unwrap();

        assert_eq!(done.load(Ordering::SeqCst), 1);
        assert!(console.showed("quitting once setup finished"));
        assert!(!console.showed("run #1"));
    }

    /// `q` during a setup that then fails quits once it failed, with its
    /// error as the result, without another key.
    #[tokio::test]
    async fn quitting_during_a_failing_setup_quits_once_it_failed() {
        let (tx, output) = unbounded_channel();
        let setting = Setting {
            task: Box::pin(async move {
                tx.send("setup: seed".into()).unwrap();
                tokio::time::sleep(Duration::from_millis(100)).await;
                bail!("seed failed")
            }),
            output,
        };
        // The second cue never shows: the input stays open, as a terminal's does.
        let mut console = Scripted::new(&[("setup: seed", key('q')), ("\u{0}", key('q'))]);
        let opts = options(vec![Suite::new("p").test("t", |_cx| async { Ok(()) })]);
        let (app, result) = drive_with(&mut console, opts, Some(setting)).await;

        assert_eq!(result.unwrap_err().to_string(), "seed failed");
        assert!(app.done());
        assert!(console.showed("quitting once setup finished"));
    }

    /// `--cargo` end to end, with this test binary's
    /// [`cargo::tests::TEST_PROCESS`] in cargo's place: the run binds,
    /// spawns it, takes its token and events, shows its tests, and writes
    /// one run file for the merged run.
    #[tokio::test]
    async fn a_cargo_run_follows_its_test_processes() {
        let (history, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let opts = cargo_options(cargo::tests::TEST_PROCESS, history.path(), sockets.path());
        let mut console = Scripted::new(&[("run #1 · failed", key('q'))]);
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        for shown in ["✓ ok", "✗ bad", "no baseline · tests not listed yet"] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
        let files = history::run_files(history.path()).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        let run = history::read(&history.path().join(&files[0])).unwrap();
        assert_eq!(run.mode, history::Mode::Cargo);
        assert_eq!(run.outcome, RunOutcome::Failed);
        assert_eq!(run.suites, ["fake".to_string()].into());
        let tests: Vec<&str> = run.reports[0]
            .tests
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(tests, ["ok", "bad"]);
        assert!(run.fingerprint.is_some() && run.dropped_exact);
        assert_eq!(run.build_profile.as_deref(), Some("dev"));
        assert_eq!(run.cargo_targets, ["apitest-cli::api"]);
        assert!(!run.compiled.is_empty());
        assert_eq!(run.selection, history::RecordedSelection::All);
        assert_eq!(app.run.planned, 2);
        // The socket's directory is gone with the run.
        assert_eq!(std::fs::read_dir(sockets.path()).unwrap().count(), 0);
    }

    /// Options for a `--cargo` run with this test binary's stand-in test
    /// `process` in cargo's place, history in `history` and the socket's
    /// directory in `sockets`.
    fn cargo_options(process: &str, history: &Path, sockets: &Path) -> Options<'static> {
        let process = cargo::tests::stand_in_cargo(process, cargo::tests::CARGO_TEST_LIST, sockets);
        Options {
            history: Some(history.to_path_buf()),
            cargo: Some(process),
            ..options(vec![])
        }
    }

    /// Equal `--cargo` runs, one session each: the second is compared with
    /// the first and can be pinned. A run with `--release` after them is
    /// not compared, since its fingerprint differs, and the header says
    /// how.
    #[tokio::test]
    async fn equal_cargo_runs_are_compared() {
        let (history, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let session = async |args: &[&str], until: &'static str| {
            let mut opts =
                cargo_options(cargo::tests::TEST_PROCESS, history.path(), sockets.path());
            if let Some(c) = &mut opts.cargo {
                c.args = args.iter().map(|a| (*a).to_string()).collect();
            }
            let mut console = Scripted::new(&[(until, key('q'))]);
            let (app, result) = drive(&mut console, opts).await;
            result.unwrap();
            app
        };

        session(&[], "run #1 · failed").await;
        let mut second = session(&[], "run #2 · failed").await;
        assert_eq!(second.baselines.label, "vs median of 1");
        let first = history::run_files(history.path()).unwrap()[0].clone();
        assert_eq!(
            baseline::unusable(
                &history::read(&history.path().join(&first)).unwrap(),
                &second.basis
            ),
            None
        );
        second.on_key(code(KeyCode::Tab));
        second.on_key(code(KeyCode::Tab));
        second.on_key(key('b'));
        assert!(
            second
                .notice
                .as_deref()
                .is_some_and(|n| n.starts_with("pinned #")),
            "{:?}",
            second.notice
        );
        history::pin(history.path(), None).unwrap();

        let release = session(&["--release"], "run #3 · failed").await;
        assert_eq!(
            release.baselines.label,
            "no baseline · cargo.profile dev → release"
        );
        let files = history::run_files(history.path()).unwrap();
        let last = history::read(&history.path().join(&files[2])).unwrap();
        assert_eq!(last.build_profile.as_deref(), Some("release"));
        assert_eq!(last.selection, history::RecordedSelection::All);
    }

    /// `x` during a `--cargo` run interrupts cargo: the test that hung ends
    /// as cancelled, and so does the recorded run.
    #[tokio::test]
    async fn x_interrupts_a_cargo_run() {
        let (history, sockets) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let opts = cargo_options(
            cargo::tests::HANGING_PROCESS,
            history.path(),
            sockets.path(),
        );
        let mut console = Scripted::new(&[("hangs", key('x')), ("run #1 · cancelled", key('q'))]);
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert!(console.showed("stopping the run"));
        let files = history::run_files(history.path()).unwrap();
        let run = history::read(&history.path().join(&files[0])).unwrap();
        assert_eq!(run.outcome, RunOutcome::Cancelled);
        let hangs = &run.reports[0].tests[0];
        assert!(
            matches!(&hangs.outcome, apitest::Outcome::Skipped { reason } if reason == "cancelled"),
            "{hangs:?}"
        );
    }

    /// A whole session: the first run, skipping its pause, `e` on a suite,
    /// walking and filtering the tree, scrolling the detail, `f` for a
    /// second run, `q`.
    #[tokio::test]
    async fn keys_drive_runs_and_the_screen_shows_them() {
        let mut console = Scripted::new(&[
            ("plug in the reader", key('s')),
            ("run #1 · failed", key('e')),
            ("no editor here", key('j')),
            ("", key('j')),
            ("", key('j')),
            ("", key('j')),
            ("", key('/')),
            ("", key('n')),
            ("", key('x')),
            ("", code(KeyCode::Backspace)),
            ("", code(KeyCode::Tab)),
            ("", code(KeyCode::Enter)),
            ("", code(KeyCode::Tab)),
            ("", code(KeyCode::PageDown)),
            ("", code(KeyCode::Down)),
            ("", code(KeyCode::Up)),
            ("", code(KeyCode::PageUp)),
            ("", code(KeyCode::BackTab)),
            ("", key('k')),
            ("", code(KeyCode::Left)),
            ("", code(KeyCode::Right)),
            ("", key('/')),
            ("", code(KeyCode::Esc)),
            ("", key('x')),
            ("", key('f')),
            ("run #2 · failed", key('q')),
        ]);
        let (app, result) = drive(&mut console, options(suites())).await;
        result.unwrap();

        assert!(app.done());
        assert_eq!(app.run.number, 2);
        assert_eq!(console.edits, [PathBuf::from("s.rhai")]);
        for shown in [
            "run #1 · failed",
            "cleanup 'fixture 'db'",
            "3 tests: 0 passed, 2 failed, 1 skipped",
            "hello from ok",
            "cleanup failed: cleanup 'drop'",
            "    ✓ inner",
            "skipped:",
            "▸ ✗ broken",
            "Setup",
            "no db",
            " Suites  /n▏ ",
            " Suites  /n ",
            "run #2 · failed · 2/2 · 2 failed",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// Interactive tests that pause, confirm, ask, ask for a secret, retry
    /// a step and abort the run, each answered in the modal.
    fn people() -> Suite {
        let tries = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let interactive = TestOpts::interactive;
        Suite::new("people")
            .test_with("pause", interactive(), |cx| async move {
                cx.defer("note", |_| async { Ok(()) });
                step("inbox", cx.pause("check the inbox")).await
            })
            .test_with("confirm", interactive(), |cx| async move {
                cx.confirm("invoice ok?").await
            })
            .test_with("skip", interactive(), |cx| async move {
                cx.pause("plug in the card").await
            })
            .test_with("ask", interactive(), |cx| async move {
                let code = cx.ask("enter the code").await?;
                anyhow::ensure!(code == "42", "got {code}");
                Ok(())
            })
            .test_with("secret", interactive(), |cx| async move {
                let pw = cx.ask_secret("password?").await?;
                anyhow::ensure!(pw == SECRET, "wrong password");
                Ok(())
            })
            .test_with("retry", interactive(), move |_cx| {
                let tries = tries.clone();
                async move {
                    apitest::dsl::step_retry("mail arrived", || {
                        let n = tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        async move {
                            anyhow::ensure!(n > 0, "no mail yet");
                            Ok(())
                        }
                    })
                    .await
                }
            })
            .test_with("abort", interactive(), |cx| async move {
                cx.pause("last one").await
            })
            .test_with("never", interactive(), |_cx| async { Ok(()) })
    }

    /// A password typed at an `ask_secret` in [`people`].
    const SECRET: &str = "Zebra-77";

    /// The keys that answer the prompts of [`people`], each first key cued
    /// on its own prompt: Ctrl-C, `q` and `l` at the pause, then Enter; no
    /// with a note; skip; an answer; the secret; retry; abort; `q` once the
    /// run ended.
    fn answers() -> Vec<(&'static str, KeyEvent)> {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let enter = code(KeyCode::Enter);
        let mut script = vec![
            ("check the inbox", ctrl_c),
            ("answer the prompt first", key('q')),
            ("", key('l')),
            ("(no response yet)", enter),
            ("Enter/y yes", key('n')),
            ("note (optional)", key('l')),
            ("", key('a')),
            ("", key('t')),
            ("", key('e')),
            ("", enter),
            ("plug in the card", key('s')),
            ("type the answer, Enter sends", key('4')),
            ("", key('2')),
            ("> 42", enter),
            ("(hidden)", key('Z')),
        ];
        script.extend(SECRET.chars().skip(1).map(|c| ("", key(c))));
        script.extend([
            ("> ••••••••", enter),
            ("Enter/r retry", key('r')),
            ("last one", key('a')),
            ("run #1 · cancelled", key('q')),
        ]);
        script
    }

    /// Every prompt opens a modal over the Run tab, and the tree shows the
    /// test waiting. `q` and Ctrl-C don't quit there. Continue, fail with
    /// a note, skip, an answer, a masked secret, retry and abort each end
    /// their test as at the terminal; the secret is never drawn or
    /// written to the history.
    #[tokio::test]
    async fn the_modal_answers_every_kind_of_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("runs");
        let mut opts = options(vec![people()]);
        opts.history = Some(dir.clone());
        let mut console = Scripted::new(&answers());
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        let status = |name: &str| {
            let t = app.tree.suites[0].tests.iter().find(|t| t.name == name);
            t.unwrap().status.clone()
        };
        assert_eq!(status("pause"), tree::Status::Passed);
        assert_eq!(status("confirm"), tree::Status::Failed);
        assert_eq!(
            status("skip"),
            tree::Status::Skipped("skipped at a pause".into())
        );
        for passed in ["ask", "secret", "retry"] {
            assert_eq!(status(passed), tree::Status::Passed, "{passed}");
        }
        assert_eq!(status("abort"), tree::Status::Failed);
        assert_eq!(status("never"), tree::Status::Skipped("cancelled".into()));
        for shown in [
            "⏸ waiting for you",
            "people::pause · step 'inbox'",
            "note (optional): late▏",
            "people::secret",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
        assert!(!console.showed(SECRET), "the secret was drawn");
        assert!(!console.showed("Zebra"), "part of the secret was drawn");

        let runs = history::run_files(&dir).unwrap();
        let text = std::fs::read_to_string(dir.join(&runs[0])).unwrap();
        assert!(!text.contains(SECRET), "{text}");
        for recorded in ["answered no: late", "answer: 42", "provided"] {
            assert!(text.contains(recorded), "{recorded} not in {text}");
        }
        let pause = &app.tree.suites[0].tests[0];
        assert!(
            pause.phases.iter().any(|p| p.label == "cleanup note"),
            "{pause:?}"
        );
    }

    /// A file change while a prompt is open cancels the run and closes the
    /// prompt: the test fails at once, its cleanup runs, and the rerun
    /// starts.
    #[tokio::test]
    async fn a_change_during_a_prompt_closes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<&str>::new()));
        let suite = {
            let log = log.clone();
            move || {
                let log = log.clone();
                let test = move |cx: apitest::Ctx| {
                    let log = log.clone();
                    async move {
                        let first = {
                            let mut l = log.lock().unwrap();
                            l.push("start");
                            l.len() == 1
                        };
                        let cleanup = log.clone();
                        cx.defer("note", move |_| async move {
                            cleanup.lock().unwrap().push("cleanup");
                            Ok(())
                        });
                        if first {
                            cx.pause("first look").await?;
                        }
                        Ok(())
                    }
                };
                vec![Suite::new("s").test_with("asks", TestOpts::interactive(), test)]
            }
        };
        let asking = |mut l: Loaded| {
            l.cfg.interactive = InteractivePolicy::Ask;
            l
        };
        let mut opts = watching(&dir, suite(), {
            let dir = dir.clone();
            move || Ok(asking(loaded(&dir, suite())))
        });
        opts.cfg.interactive = InteractivePolicy::Ask;
        opts.history = Some(dir.join("runs"));
        let mut console = Scripted::new(&[("first look", touch(0)), ("run #2 · passed", key('q'))]);
        console.touched = vec![dir.join("s.rhai")];
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert!(app.modal.is_none());
        assert_eq!(
            *log.lock().unwrap(),
            ["start", "cleanup", "start", "cleanup"]
        );
        let outcomes: Vec<RunOutcome> = history::run_files(&dir.join("runs"))
            .unwrap()
            .iter()
            .map(|n| {
                let text = std::fs::read_to_string(dir.join("runs").join(n)).unwrap();
                serde_json::from_str::<history::RunFile>(&text)
                    .unwrap()
                    .outcome
            })
            .collect();
        assert_eq!(outcomes, [RunOutcome::Cancelled, RunOutcome::Passed]);
    }

    /// A mouse event of `kind` at column `x`, row `y`.
    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> CtEvent {
        CtEvent::Mouse(MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// Through the event loop: the wheel over the detail pane scrolls it
    /// though the tree has the keys, a click on a tab switches to it, and a
    /// click on `q quit` quits.
    #[tokio::test]
    async fn the_mouse_scrolls_switches_tabs_and_presses_key_hints() {
        let left = MouseEventKind::Down(MouseButton::Left);
        let mut console = Scripted::events(&[
            ("run #1 · passed", mouse(MouseEventKind::ScrollDown, 70, 10)),
            // ` apitest  [Run]  Call   Contracts`: the tab from column 23.
            ("run #1 · passed", mouse(left, 25, 0)),
            // ` u update lock · a all · ? help · q quit`: `q` at column 34.
            ("[Contracts]", mouse(left, 35, 29)),
        ]);
        let (app, result) = drive(&mut console, options(two())).await;
        result.unwrap();

        assert!(app.done());
        assert_eq!((app.tab.focus, app.tab.scroll), (run_tab::Focus::Detail, 1));
        assert_eq!(app.screen, app::Tab::Contracts);
    }

    /// `q` while a test still runs stops the run, as `x` does, then quits
    /// once it ended, without waiting for the test.
    #[tokio::test]
    async fn q_during_a_run_stops_it_then_quits() {
        let slow = Suite::new("slow").test("waits", |_cx| async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        // The second cue never shows: the loop must end without that key.
        let mut console = Scripted::new(&[("running", key('q')), ("never", key('x'))]);
        let (app, result) = drive(&mut console, options(vec![slow])).await;
        result.unwrap();

        assert!(app.done());
        assert!(matches!(app.run.ended, Some((_, RunOutcome::Cancelled))));
        assert!(console.showed("stopping the run to quit"));
    }

    /// Options for a load of suite `l` under `executor`, its tests not
    /// asking anyone: `steady` takes 5 ms, `ask` is interactive, and
    /// `slow` takes 10 ms with a VU fixture whose teardown counts in
    /// `torn_down`.
    fn load_options(executor: Executor, torn_down: &Arc<AtomicUsize>) -> Options<'static> {
        let torn_down = torn_down.clone();
        let l = Suite::new("l")
            .fixture_with_teardown(
                "login",
                Scope::Vu,
                |_cx| async { Ok(1) },
                move |_cx| {
                    let torn_down = torn_down.clone();
                    async move {
                        torn_down.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                },
            )
            .test("steady", |_cx| async {
                tokio::time::sleep(Duration::from_millis(5)).await;
                Ok(())
            })
            .test_with("ask", TestOpts::interactive(), |cx| async move {
                cx.pause("never asked").await
            })
            .test("slow", |_cx| async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(())
            });
        let mut opts = options(vec![l]);
        opts.cfg.interactive = InteractivePolicy::Skip;
        opts.load = LoadProfile {
            executor,
            thresholds: vec![
                Threshold::parse("iterations.count == 20").unwrap(),
                Threshold::parse("iterations.p95 < 0ms").unwrap(),
            ],
            validate_every: 100,
        };
        opts
    }

    /// `4` opens the Load tab, `Enter` runs the selected test as a load
    /// scenario with the profile given, and the tab shows its statistics,
    /// thresholds and verdict as `apitest load` reports them. An
    /// interactive test is refused, as `apitest load` refuses it.
    #[tokio::test]
    async fn the_load_tab_runs_a_scenario_and_refuses_an_interactive_one() {
        let torn_down = Arc::new(AtomicUsize::new(0));
        let executor = Executor::Iterations {
            vus: 2,
            iterations: 20,
        };
        let mut console = Scripted::new(&[
            ("passed · 3/3", key('4')),
            ("Enter starts a load run", code(KeyCode::Enter)),
            ("FAILED", code(KeyCode::Down)),
            ("", code(KeyCode::Enter)),
            ("is interactive", key('q')),
        ]);
        let (app, result) = drive(&mut console, load_options(executor, &torn_down)).await;
        result.unwrap();

        assert!(app.done());
        for shown in [
            "[Load]",
            "2 VUs, 20 iterations",
            "l::steady · failed",
            "iters      20      0",
            "✓ iterations.count == 20  (actual 20.000)",
            "✗ iterations.p95 < 0ms",
            "0 failed iterations, 0 failed requests",
            "l::ask · failed",
            "✗ setup failed: scenario 'ask': test 'ask' is interactive",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// A load run of a suite that misses a variable, declared by its file
    /// or its `suites:` entry, runs nothing and says `SKIPPED` with the reason.
    #[tokio::test]
    async fn the_load_tab_skips_a_suite_that_misses_a_variable() {
        let l = Suite::new("l")
            .requires(["F_APITEST"])
            .test("steady", |_cx| async { Ok(()) });
        let mut opts = options(vec![l]);
        opts.cfg.interactive = InteractivePolicy::Skip;
        opts.cfg.suite_requires = [(
            "l".to_string(),
            Requires {
                vars: vec!["E_APITEST".into()],
                hint: Some("ask the vault".into()),
            },
        )]
        .into();
        let mut console = Scripted::new(&[
            ("skipped", key('4')),
            ("Enter starts a load run", code(KeyCode::Enter)),
            ("SKIPPED", key('q')),
        ]);
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();
        for shown in [
            "l::steady · skipped",
            "nothing ran",
            "SKIPPED  missing required variables: E_APITEST, F_APITEST; hint: ask",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// `x` stops a long load run: no new iterations, every VU's teardown
    /// runs, and the tab says it stopped. A run can't start meanwhile.
    #[tokio::test]
    async fn x_stops_a_load_run_and_its_cleanups_run() {
        let torn_down = Arc::new(AtomicUsize::new(0));
        let executor = Executor::ConstantVus {
            vus: 2,
            duration: Duration::from_secs(60),
        };
        let mut console = Scripted::new(&[
            ("passed · 3/3", key('4')),
            ("", code(KeyCode::Up)),
            ("", code(KeyCode::Up)),
            ("", key('j')),
            ("", key('j')),
            ("", key('x')),
            ("no load run to stop", code(KeyCode::Enter)),
            ("slow · running", key('a')),
            ("a run is in progress", code(KeyCode::Enter)),
            // The first tick: the VUs run.
            ("failed iterations", key('x')),
            ("slow · stopped", key('q')),
        ]);
        let (app, result) = drive(&mut console, load_options(executor, &torn_down)).await;
        result.unwrap();

        assert!(app.done());
        // One VU in the first, functional run, two in the load run.
        assert_eq!(torn_down.load(Ordering::SeqCst), 3);
        assert!(console.showed("stopping the load run; its cleanups still run"));
        assert!(console.showed("Throughput"));
    }

    /// `q` during a load run stops it, and the UI quits once its cleanups ran.
    #[tokio::test]
    async fn q_during_a_load_run_stops_it_and_quits() {
        let torn_down = Arc::new(AtomicUsize::new(0));
        let executor = Executor::ConstantVus {
            vus: 2,
            duration: Duration::from_secs(60),
        };
        let mut console = Scripted::new(&[
            ("passed · 3/3", key('4')),
            ("", code(KeyCode::Enter)),
            // The first tick: the VUs run.
            ("failed iterations", key('q')),
            ("never", key('x')),
        ]);
        let (app, result) = drive(&mut console, load_options(executor, &torn_down)).await;
        result.unwrap();

        assert!(app.done());
        assert_eq!(torn_down.load(Ordering::SeqCst), 3);
        assert!(console.showed("stopping the load run to quit"));
    }

    /// The Contracts tab of a real run: its drift check against an
    /// in-process live spec shows in the matrix; `u` asks first, and `y`
    /// runs everything and writes the lockfile, which the tab then shows.
    #[tokio::test]
    async fn the_contracts_tab_shows_drift_and_updates_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let spec = dir.path().join("billing.json");
        let pinned = contracts::tests::spec("1.0.0", &["a", "b"]);
        std::fs::write(&spec, pinned.to_string()).unwrap();
        // Only a new operation, which no suite uses: the run passes.
        let live = contracts::tests::spec("1.1.0", &["a", "b", "c"]);
        let billing = apitest::contract::Contract::pinned("billing", &spec)
            .unwrap()
            .live_document(live);
        let suite = Suite::new("s")
            .contract(billing)
            .test("ok", |_cx| async { Ok(()) });
        let mut opts = options(vec![suite]);
        let lockfile = dir.path().join("apitest.lock.nova");
        opts.cfg.lockfile = Some(lockfile.clone());

        let mut console = Scripted::new(&[
            ("run #1 · passed", key('3')),
            ("→ ok", key('u')),
            ("update the lockfile?", key('n')),
            ("lockfile not changed", key('u')),
            ("update the lockfile?", key('y')),
            ("lockfile updated", key('q')),
        ]);
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert!(console.showed("not locked"));
        assert!(console.showed("Drift     pinned v1.0.0 vs live v1.1.0"));
        let lock = apitest::contract::Lockfile::load(&lockfile)
            .unwrap()
            .unwrap();
        assert_eq!(lock.contract["billing"].version, "1.0.0");
        let last = console.frames.last().unwrap();
        assert!(
            last.contains("0/2") && !last.contains("not locked"),
            "{last}"
        );
    }

    /// `t` cycles the right pane through the timing views of a real run:
    /// the selected test's steps and cleanup on the waterfall, then the
    /// run's slowest steps, then percentiles.
    #[tokio::test]
    async fn t_shows_the_timing_views_of_a_run() {
        let mut console = Scripted::new(&[
            ("plug in the reader", key('s')),
            ("run #1 · failed", key('j')),
            ("", key('t')),
            ("Waterfall · s::ok", key('t')),
            ("Slowest", key('t')),
            ("Percentiles", key('q')),
        ]);
        let (_, result) = drive(&mut console, options(suites())).await;
        result.unwrap();

        for shown in [
            "outer  ",
            "  inner  ",
            "cleanup drop",
            "step     outer  s::ok",
            "no requests yet",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// With history on, every finished run is written, the first one says
    /// where, and the files hold only masked text: the failure, its chain
    /// and the step name, never the secret.
    #[tokio::test]
    async fn finished_runs_go_to_the_history_masked() {
        const SECRET: &str = "hunter2-secret";
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("runs");
        let leaky = Suite::new("s").test("leaks", |cx| async move {
            cx.log(format!("pw {SECRET}"));
            step(format!("as {SECRET}"), async { Ok(()) }).await?;
            Err(anyhow::anyhow!("refused {SECRET}").context("login"))
        });
        let mut opts = options(vec![leaky]);
        opts.history = Some(dir.clone());
        opts.cfg.redactor.secret(SECRET);
        let mut console = Scripted::new(&[
            ("runs are kept in", key('a')),
            ("run #2 · failed", key('q')),
        ]);
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();

        let names = history::run_files(&dir).unwrap();
        assert_eq!(names.len(), 2);
        for name in &names {
            let text = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(!text.contains(SECRET), "{text}");
            assert!(
                text.contains("as ***") && text.contains("refused ***"),
                "{text}"
            );
            let run: history::RunFile = serde_json::from_str(&text).unwrap();
            assert_eq!(run.chains["s"].tests["s::leaks"], ["login", "refused ***"]);
            assert_eq!(run.outcome, RunOutcome::Failed);
        }
    }

    /// With runs in the history: the runs pane lists them newest first,
    /// an unreadable one with its reason; `b` pins the selected run and the
    /// header compares with it, `Enter` opens a run until `Esc`, and a
    /// second `b` unpins. Starting a run closes an opened one, so `q`
    /// during it stops that run, which is kept as cancelled.
    #[tokio::test]
    async fn the_runs_pane_pins_and_opens_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("runs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("20000101T000000.000Z-00000000.json"), "{").unwrap();
        let suite = Suite::new("s").test("slow", |_cx| async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        });
        let mut opts = options(vec![suite]);
        opts.history = Some(dir.clone());
        let tab = code(KeyCode::Tab);
        let mut console = Scripted::new(&[
            ("passed    all", key('a')),
            ("#3   ", tab),
            ("", tab),
            ("", key('j')),
            ("", key('j')),
            ("", code(KeyCode::Enter)),
            ("#1 is unreadable: not JSON", key('k')),
            ("", key('b')),
            ("pinned #2 as the baseline", code(KeyCode::Enter)),
            ("opened, Esc returns", code(KeyCode::Esc)),
            ("vs #2", key('b')),
            ("unpinned #2", code(KeyCode::Enter)),
            ("opened, Esc returns", key('a')),
            ("running", key('q')),
            // Never shown: the loop must end without this key.
            ("never", key('x')),
        ]);
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert!(app.done());
        assert!(matches!(app.run.ended, Some((_, RunOutcome::Cancelled))));
        assert_eq!(app.run.number, 4);
        assert_eq!(history::run_files(&dir).unwrap().len(), 4);
        assert_eq!(history::pinned(&dir), None);
        for shown in [
            "no baseline · no earlier runs",
            "vs median of 1",
            "pinned #2 is this run",
            "#1   01-01 00:00:00 unreadable: not JSON",
            "#2   ",
            "passed    all",
            "● #2",
            "▸ #2",
            "run #2 · passed · 1/1",
            "stopping the run to quit",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// What loading suites `suites` from `<name>.rhai` files in `dir` with
    /// `apitest.nova` there would give, with a cancel grace of 10 ms.
    fn loaded(dir: &Path, suites: Vec<Suite>) -> Loaded {
        let files: HashMap<String, PathBuf> = suites
            .iter()
            .map(|s| (s.name.clone(), dir.join(format!("{}.rhai", s.name))))
            .collect();
        let cfg = RunConfig {
            cancel_grace: Duration::from_millis(10),
            ..RunConfig::default()
        };
        Loaded {
            suites,
            cfg,
            paths: Watched {
                suites: files.values().cloned().collect(),
                config: vec![dir.join("apitest.nova")],
            },
            files,
        }
    }

    /// Options for `suites` in `dir` (see [`loaded`]) with watch mode on,
    /// reloading with `reload`.
    fn watching(
        dir: &Path,
        suites: Vec<Suite>,
        reload: impl FnMut() -> Result<Loaded> + 'static,
    ) -> Options<'static> {
        let Loaded {
            suites,
            cfg,
            files,
            paths,
        } = loaded(dir, suites);
        Options {
            suites,
            cfg,
            files,
            history: None,
            tags: None,
            partial: false,
            regression: Regression::default(),
            watch: Some(Watch {
                on: true,
                paths,
                reload: Box::new(reload),
            }),
            load: LoadProfile::default(),
            mouse: true,
            cargo: None,
            setup: None,
        }
    }

    /// Suites `a` and `b`, one passing test each.
    fn two() -> Vec<Suite> {
        ["a", "b"]
            .into_iter()
            .map(|n| Suite::new(n).test("t", |_cx| async { Ok(()) }))
            .collect()
    }

    /// Two changes of `a.rhai` in a burst reload once and rerun suite `a`
    /// alone. That run has selection `All` but not every suite, so its run
    /// file can't be a baseline, while the first run's can.
    #[tokio::test]
    async fn a_changed_suite_file_reruns_that_suite_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let reloads = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut opts = watching(&dir, two(), {
            let (reloads, dir) = (reloads.clone(), dir.clone());
            move || {
                reloads.set(reloads.get() + 1);
                Ok(loaded(&dir, two()))
            }
        });
        opts.history = Some(dir.join("runs"));
        let mut console = Scripted::new(&[
            ("run #1 · passed", touch(0)),
            ("", touch(0)),
            ("run #2 · passed", key('q')),
        ]);
        console.touched = vec![dir.join("a.rhai")];
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert_eq!(reloads.get(), 1);
        assert_eq!(app.run.number, 2);
        assert!(console.showed("w watch: on"));
        assert!(console.showed("passed    1 suite "));
        let basis: BTreeSet<String> = ["a".into(), "b".into()].into();
        let runs = history::run_files(&dir.join("runs")).unwrap();
        let files: Vec<history::RunFile> = runs
            .iter()
            .map(|n| {
                serde_json::from_str(&std::fs::read_to_string(dir.join("runs").join(n)).unwrap())
                    .unwrap()
            })
            .collect();
        let (full, watched): (Vec<_>, Vec<_>) = files.iter().partition(|f| f.suites == basis);
        assert_eq!((full.len(), watched.len()), (1, 1));
        let basis = baseline::Basis::suites(basis);
        assert_eq!(baseline::unusable(full[0], &basis), None);
        assert_eq!(watched[0].suites, ["a".to_string()].into());
        assert_eq!(watched[0].selection, history::RecordedSelection::All);
        assert_eq!(
            baseline::unusable(watched[0], &basis).as_deref(),
            Some("not a full run: the suite set differs")
        );
    }

    /// A changed `apitest.nova` reloads and reruns every suite, with what
    /// the reload loaded; a failing reload says why, masked, and runs
    /// nothing. With `w` off, changes are ignored.
    #[tokio::test]
    async fn a_changed_config_reloads_and_reruns_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let reloads = std::rc::Rc::new(std::cell::Cell::new(0));
        let redactor = apitest::Redactor::default();
        redactor.secret("hunter2-secret");
        let mut opts = watching(&dir, two(), {
            let (reloads, dir, redactor) = (reloads.clone(), dir.clone(), redactor.clone());
            move || {
                reloads.set(reloads.get() + 1);
                if reloads.get() > 1 {
                    bail!("variable API_USER is not set (hunter2-secret)");
                }

                let mut suites = two();
                let a = suites.remove(0).test("added", |_cx| async { Ok(()) });
                suites.insert(0, a);
                let mut l = loaded(&dir, suites);
                l.cfg.redactor = redactor.clone();
                Ok(l)
            }
        });
        opts.cfg.redactor = redactor;
        let mut console = Scripted::new(&[
            ("run #1 · passed", touch(0)),
            ("run #2 · passed", touch(0)),
            ("not rerun: variable API_USER is not set (***)", key('w')),
            ("w watch: off", touch(0)),
            ("", key('a')),
            ("run #3 · passed", key('q')),
        ]);
        console.touched = vec![dir.join("apitest.nova")];
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert_eq!(reloads.get(), 2);
        assert_eq!(app.run.number, 3);
        for shown in ["run #2 · passed · 3/3", "changed: apitest.nova", "added"] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
    }

    /// Unresolved variables open the Env tab with nothing run; a reload
    /// that still fails shows what it loaded there, and the reload that
    /// resolves them starts the run.
    #[tokio::test]
    async fn unresolved_variables_start_on_env_until_a_reload_fixes_them() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let actor = |l: &mut Loaded| {
            let cfg = std::mem::take(&mut l.cfg);
            l.cfg = cfg.actor("a", "svc", apitest::auth::Auth::bearer("${TOKEN_APITEST}"));
        };
        let reloads = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut opts = watching(&dir, two(), {
            let (reloads, dir) = (reloads.clone(), dir.clone());
            move || {
                reloads.set(reloads.get() + 1);
                let mut l = loaded(&dir, two());
                actor(&mut l);
                l.cfg.vars.insert("SEEN_APITEST".into(), "reloaded".into());
                if reloads.get() > 1 {
                    l.cfg
                        .vars
                        .insert("TOKEN_APITEST".into(), "tok-secret-1".into());
                }
                Ok(l)
            }
        });
        let cfg = std::mem::take(&mut opts.cfg);
        opts.cfg = cfg.actor("a", "svc", apitest::auth::Auth::bearer("${TOKEN_APITEST}"));
        let mut console = Scripted::new(&[
            ("TOKEN_APITEST  (missing)", touch(0)),
            ("reloaded", key('5')),
            ("", touch(0)),
            ("run #1 · passed", key('q')),
        ]);
        console.touched = vec![dir.join(".env")];
        let (app, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert_eq!(reloads.get(), 2);
        let first = &console.frames[0];
        assert!(
            first.contains("[Env]")
                && first.contains("TOKEN_APITEST (used by actors.a.auth.token)"),
            "{first}"
        );
        let before = console
            .frames
            .iter()
            .position(|f| f.contains("run #"))
            .unwrap();
        assert!(
            console.frames[..before]
                .iter()
                .all(|f| !f.contains("run #"))
        );
        assert!(
            console.frames[..before]
                .iter()
                .any(|f| f.contains("reloaded"))
        );
        assert!(console.frames.iter().all(|f| !f.contains("tok-secret-1")));
        assert_eq!((app.screen, app.run.number), (app::Tab::Run, 1));
    }

    /// A change while a test runs cancels the run; its cleanup runs before
    /// the rerun starts the test again.
    #[tokio::test]
    async fn a_change_during_a_run_cancels_it_before_the_rerun() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::<&str>::new()));
        let suite = {
            let log = log.clone();
            move || {
                let log = log.clone();
                vec![Suite::new("s").test("slow", move |cx| {
                    let log = log.clone();
                    async move {
                        let first = {
                            let mut l = log.lock().unwrap();
                            l.push("start");
                            l.len() == 1
                        };
                        let cleanup = log.clone();
                        cx.defer("note", move |_| async move {
                            cleanup.lock().unwrap().push("cleanup");
                            Ok(())
                        });
                        if first {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        Ok(())
                    }
                })]
            }
        };
        let mut opts = watching(&dir, suite(), {
            let dir = dir.clone();
            move || Ok(loaded(&dir, suite()))
        });
        opts.history = Some(dir.join("runs"));
        let mut console = Scripted::new(&[
            // A running test shows its elapsed time so far.
            ("ms…", touch(0)),
            ("run #2 · passed", key('q')),
        ]);
        console.touched = vec![dir.join("s.rhai")];
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();

        assert_eq!(
            *log.lock().unwrap(),
            ["start", "cleanup", "start", "cleanup"]
        );
        let outcomes: Vec<RunOutcome> = history::run_files(&dir.join("runs"))
            .unwrap()
            .iter()
            .map(|n| {
                let text = std::fs::read_to_string(dir.join("runs").join(n)).unwrap();
                serde_json::from_str::<history::RunFile>(&text)
                    .unwrap()
                    .outcome
            })
            .collect();
        assert_eq!(outcomes, [RunOutcome::Cancelled, RunOutcome::Passed]);
        assert!(console.showed("files changed: stopping the run to rerun"));
    }

    /// Without more keys the loop stops with an error instead of spinning.
    #[tokio::test]
    async fn the_loop_fails_once_the_input_ended() {
        let mut console = Scripted::new(&[]);
        let (_, result) = drive(&mut console, options(vec![])).await;
        let err = result.unwrap_err().to_string();
        assert_eq!(err, "the terminal's input ended");
    }

    /// A token the actor of [`call_options`] sends; no frame may show it.
    const TOKEN: &str = "tok-SECRET-123";

    /// An API key typed into a header row; no frame may show it.
    const KEY: &str = "key-SECRET-77";

    /// Options for a suite that pins contract `hub` (`GET /echo`, `/slow`
    /// and `/teapot`, each documenting 200) on service `hub` at `url`, and
    /// an actor `admin` that sends [`TOKEN`] as a bearer token.
    fn call_options(url: &str) -> Options<'static> {
        let doc = contracts::tests::spec("1.0.0", &["echo", "slow", "teapot"]);
        let spec = apitest::contract::Spec::from_value(&doc, String::new()).unwrap();
        let hub = apitest::contract::Contract::from_spec("hub", spec);
        let suite = Suite::new("s")
            .contract(hub)
            .test("ok", |_cx| async { Ok(()) });
        let cfg = RunConfig::default()
            .service("hub", url)
            .actor(
                "admin",
                "hub",
                apitest::auth::Auth::bearer("${TOKEN_APITEST}"),
            )
            .var("TOKEN_APITEST", TOKEN);
        Options {
            cfg,
            ..options(vec![suite])
        }
    }

    /// A server whose `/echo` sends back the credentials and the body it
    /// got, whose `/slow` never answers in time, and whose `/teapot`
    /// answers 418, which the spec doesn't document.
    async fn echo_server() -> apitest::TestServer {
        use axum::http::{HeaderMap, StatusCode};
        use axum::routing::get;

        let echo = |headers: HeaderMap, body: String| async move {
            let h = |n: &str| {
                let v = headers.get(n).and_then(|v| v.to_str().ok());
                v.unwrap_or_default().to_string()
            };
            axum::Json(serde_json::json!({
                "auth": h("authorization"),
                "key": h("x-api-key"),
                "got": body,
                "items": [1, 2],
            }))
        };
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            "late"
        };
        let router = axum::Router::new()
            .route("/echo", get(echo))
            .route("/slow", get(slow))
            .route(
                "/teapot",
                get(|| async { (StatusCode::IM_A_TEAPOT, "tea") }),
            );
        apitest::TestServer::axum(router).await.unwrap()
    }

    /// The keys of [`the_call_tab_sends_validates_and_masks`].
    fn call_script() -> Vec<(&'static str, KeyEvent)> {
        let enter = code(KeyCode::Enter);
        let mut script = vec![
            ("run #1 · passed", key('2')),
            (" Request ", key('j')),
            ("", key('l')),
            ("", key('j')),
            ("", key('l')),
        ];
        script.extend(std::iter::repeat_n(("", key('j')), 4));
        script.push(("", enter));
        let header: &'static str = Box::leak(format!("X-Api-Key: {KEY}").into_boxed_str());
        script.extend(header.chars().map(|c| ("", key(c))));
        script.extend([
            ("", enter),
            ("", key('j')),
            ("", key('j')),
            ("", enter),
            ("… 3 lines", key('s')),
            ("valid against hub:echo", code(KeyCode::Tab)),
            ("", enter),
            ("{…} 4", code(KeyCode::BackTab)),
        ]);
        script.extend(std::iter::repeat_n(("", key('k')), 6));
        script.extend([
            ("", key('l')),
            ("", key('l')),
            ("/teapot", key('s')),
            ("does not match the spec", key('h')),
            ("", key('s')),
            ("Esc cancels", code(KeyCode::Esc)),
            ("call cancelled", code(KeyCode::Tab)),
            ("", code(KeyCode::Tab)),
            ("", key('j')),
            ("", enter),
            ("", key('q')),
        ]);
        script
    }

    /// The Call tab: an actor and an operation picked, a secret header
    /// typed, the body edited, sent and validated, the response folded; an
    /// undocumented status; a call cancelled; an earlier call brought back.
    /// No frame shows the actor's token or the typed key.
    #[tokio::test]
    async fn the_call_tab_sends_validates_and_masks() {
        let server = echo_server().await;
        let script = call_script();
        let mut console = Scripted::new(&script);
        console.saves.push_back("{\n  \"n\": 1\n}".into());
        let (app, result) = drive(&mut console, call_options(&server.base_url())).await;
        result.unwrap();

        for shown in [
            "HTTP 200",
            "> Authorization: Bearer ***",
            "> X-Api-Key: ***",
            "header     X-Api-Key: ***",
            "key: \"***\"",
            "auth: \"***\"",
            r#"got: "{\"n\":1}""#,
            "HTTP 418 ·",
            "does not document",
            "call cancelled",
        ] {
            assert!(console.showed(shown), "never showed {shown:?}");
        }
        for secret in [TOKEN, KEY] {
            assert!(!console.showed(secret), "showed {secret}");
        }

        assert_eq!(app.call.history.len(), 2);
        assert_eq!(app.call.shown, Some(0));
        assert_eq!(app.call.form.path, "/echo");
        server.shutdown().await.unwrap();
    }

    /// Suite files of suites `f` (Gherkin), `j` (JavaScript) and `r`
    /// (Rhai) in `dir`, each with one test, by suite name.
    fn suite_files(dir: &Path) -> HashMap<String, PathBuf> {
        let files = [
            (
                "f",
                "f.feature",
                "Feature: f\n\n  Scenario: ok\n    Given \"a\" is an anonymous actor on \"hub\"\n",
            ),
            (
                "j",
                "j.js",
                "const j = suite(\"j\");\nj.test(\"ok\", (cx) => {});\n",
            ),
            (
                "r",
                "r.rhai",
                "let r = suite(\"r\");\nr.test(\"ok\", |cx| {});\nr\n",
            ),
        ];
        files
            .into_iter()
            .map(|(name, file, text)| {
                let path = dir.join(file);
                std::fs::write(&path, text).unwrap();
                (name.to_string(), path)
            })
            .collect()
    }

    /// The keys that compose a call as `admin` with a query, a header and
    /// a body, send it and save it to each suite file; then add a key
    /// header, send again, and try to save that.
    fn save_script() -> Vec<(&'static str, KeyEvent)> {
        let enter = code(KeyCode::Enter);
        let typed = |text: &'static str| {
            let keys = text.chars().map(|c| ("", key(c)));
            std::iter::once(("", enter))
                .chain(keys)
                .chain([("", enter)])
        };
        let mut script = vec![
            ("run #1 · passed", key('2')),
            (" Request ", key('j')),
            ("", key('l')),
        ];
        script.extend([("", key('j')), ("", key('j')), ("", key('j'))]);
        script.push(("", enter));
        script.push(("", code(KeyCode::Backspace)));
        script.extend("/echo".chars().map(|c| ("", key(c))));
        script.push(("", enter));
        script.push(("", key('j')));
        script.extend(typed("page=2"));
        script.push(("", key('j')));
        script.extend(typed("X-Tenant: 42"));
        script.extend([("", key('j')), ("", key('j')), ("", enter), ("", key('j'))]);
        script.extend([
            ("{\"n\": [1, null]}", key('s')),
            ("HTTP 200", key('S')),
            ("of suite f", key('l')),
            ("", key('S')),
            ("of suite j", key('l')),
            ("", key('S')),
            ("of suite r", key('k')),
            ("", key('k')),
        ]);
        script.extend(typed("X-Api-Key: zzz-SECRET-1"));
        script.extend([
            ("", key('s')),
            ("> X-Api-Key: ***", key('S')),
            ("not saved", key('q')),
        ]);
        script
    }

    /// `S` writes the shown call into a Rhai, a JavaScript and a Gherkin
    /// file, each of which loads and passes against the server; a call
    /// with a credential header is refused, and no file holds a secret.
    #[tokio::test]
    async fn s_saves_the_call_as_a_step_in_each_language() {
        let server = echo_server().await;
        let dir = tempfile::tempdir().unwrap();
        let files = suite_files(dir.path());
        let mut opts = call_options(&server.base_url());
        opts.files = files.clone();
        let mut console = Scripted::new(&save_script());
        console.saves.push_back("{\"n\": [1, null]}".into());
        let (_, result) = drive(&mut console, opts).await;
        result.unwrap();
        assert!(console.showed("not saved: a header 'X-Api-Key' holds a credential"));

        let cfg = call_options(&server.base_url()).cfg;
        for path in files.values() {
            let text = std::fs::read_to_string(path).unwrap();
            assert!(text.contains("/echo") && !text.contains("SECRET"), "{text}");
            let suites =
                apitest::script::load_suites(path, &apitest::script::LoadOptions::default())
                    .unwrap();
            let reports = apitest::run_suites(&suites, &cfg).await.unwrap();
            assert_eq!(reports[0].tests.len(), 2, "{text}");
            assert!(reports[0].passed(), "{text}\n{}", reports[0].render());
        }
        server.shutdown().await.unwrap();
    }

    /// `--only` and an explicit selection together fail before the screen
    /// is set up; either alone is fine, whatever the interactive policy.
    #[test]
    fn a_conflicting_selection_fails_before_the_screen() {
        let mut opts = options(vec![]);
        opts.cfg.interactive = InteractivePolicy::Fail;
        opts.cfg.only = vec!["x".into()];
        assert!(prepare(opts).is_ok());

        let mut opts = options(vec![]);
        opts.cfg.only = vec!["x".into()];
        opts.cfg.select = Selection::Exact(["s::x".to_string()].into());
        let err = prepare(opts).err().unwrap().to_string();
        assert!(err.contains("both `only` and `select`"), "{err}");
    }

    /// A closed stream ends the run as crashed; `RunFinished` ends it, and
    /// any other event without a queue behind it does not.
    #[test]
    fn a_stream_that_closed_ends_the_run_as_crashed() {
        let mut app = App::new(Selection::All, HashMap::new());
        app.run_started(Instant::now());
        assert!(fold(&mut app, None, None));
        assert!(matches!(
            app.run.ended,
            Some((_, RunOutcome::Crashed { .. }))
        ));

        let mut app = App::new(Selection::All, HashMap::new());
        app.run_started(Instant::now());
        assert!(fold(&mut app, None, Some(finished(RunOutcome::Passed))));
        assert!(!fold(
            &mut app,
            None,
            Some(Event::TestStarted { id: "x".into() })
        ));
    }

    #[test]
    fn refuses_without_a_terminal_or_under_an_agent() {
        let no_tty = refusal(false, false).unwrap_err().to_string();
        assert!(
            no_tty.starts_with("apitest tui needs a terminal"),
            "{no_tty}"
        );
        assert!(no_tty.contains("--events ndjson"), "{no_tty}");

        let agent = refusal(true, true).unwrap_err().to_string();
        assert!(agent.contains("APITEST_AGENT"), "{agent}");
        assert!(refusal(true, false).is_ok());
    }
}
