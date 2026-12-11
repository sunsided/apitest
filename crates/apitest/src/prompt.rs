//! Pauses for a person: `cx.pause(..)`, `cx.confirm(..)`, `cx.ask(..)`,
//! `cx.ask_secret(..)` and the question whether to re-run a failed
//! [`step_retry`](crate::dsl::step_retry).
//!
//! A pause asks the run's [`Prompter`] ([`RunConfig::prompter`]), one prompt
//! at a time across the process. The plain [`TerminalPrompter`] writes to
//! stderr and reads lines from stdin on a thread of its own, so a pause that
//! is given up on never leaves a read behind. Time spent paused extends the
//! deadline of the fixture, hook, test or cleanup that paused and is
//! reported as [`TestReport::paused_ms`].
//!
//! An `ask_secret` answer is registered with the run's redactor as soon as it
//! arrives and is recorded only as `provided`, never as the value.
//!
//! [`RunConfig::prompter`]: crate::RunConfig::prompter
//! [`TestReport::paused_ms`]: crate::report::TestReport::paused_ms

use std::future::Future;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::context::Ctx;
use crate::events::StepId;
use crate::interactive::InteractivePolicy;
use crate::report::{Outcome, StepReport};
use crate::suite::BoxFut;

/// What a pause asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptKind {
    /// Wait until the person continues (`cx.pause`).
    Pause,
    /// A yes/no question; no fails the test (`cx.confirm`).
    Confirm,
    /// A question whose typed answer is returned (`cx.ask`).
    Ask,
    /// As [`PromptKind::Ask`], read without echo; the answer is a secret of
    /// the run (`cx.ask_secret`).
    AskSecret,
    /// A [`step_retry`](crate::dsl::step_retry) failed; the message is its
    /// error. [`Verdict::Continue`] runs the step again; [`Verdict::Fail`]
    /// lets it fail with its own error.
    Retry,
}

impl PromptKind {
    /// Whether the person types an answer ([`Verdict::Answer`]).
    #[must_use]
    pub fn asks(self) -> bool {
        matches!(self, Self::Ask | Self::AskSecret)
    }
}

impl std::fmt::Display for PromptKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Pause => "pause",
            Self::Confirm => "confirm",
            Self::Ask => "ask",
            Self::AskSecret => "ask_secret",
            Self::Retry => "retry",
        })
    }
}

/// One question to a person. Every text is already redacted.
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Pause, confirm or ask.
    pub kind: PromptKind,
    /// The harness id of the test (or the scope path outside a test).
    pub test: String,
    /// The innermost [`step`](crate::dsl::step) running, if any.
    pub step: Option<String>,
    /// What to check or do.
    pub message: String,
    /// The last response the scope received, summarized, if any.
    pub last_response: Option<String>,
}

/// The person's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Go on (for a confirm: yes; for a retry: run the step again).
    Continue,
    /// The text typed at an ask ([`PromptKind::asks`]); a prompter answers
    /// an ask with this, or with one of the other verdicts. At a pause or
    /// confirm it counts as [`Verdict::Continue`].
    Answer(String),
    /// Fail the test, with an optional note (for a confirm: no; for a
    /// retry: the step fails with its own error and the note).
    Fail(Option<String>),
    /// End the test as skipped.
    Skip,
    /// Fail the test, then cancel the run through
    /// [`RunConfig::cancel`](crate::RunConfig::cancel): the other tests stop
    /// after [`RunConfig::cancel_grace`](crate::RunConfig::cancel_grace) or
    /// do not start, and every cleanup still runs.
    Abort,
}

/// Asks a person. The plain terminal one is [`TerminalPrompter`]; a UI can
/// plug in its own through [`RunConfig::prompter`](crate::RunConfig::prompter).
///
/// Re-asking and showing the last response are the prompter's business; it
/// returns once the person decided. Only one prompt runs at a time. An ask
/// resolves to [`Verdict::Answer`] unless the person skips, fails or aborts;
/// a [`PromptKind::AskSecret`] answer must not be shown or written anywhere.
/// An error fails the test; in a cancelled run (a UI closing its prompt on
/// [`RunConfig::cancel`](crate::RunConfig::cancel)) it ends the test as
/// skipped `cancelled`, as the cancel would.
pub trait Prompter: Send + Sync + std::fmt::Debug {
    /// Shows `prompt` and resolves to the person's verdict.
    fn ask(&self, prompt: Prompt) -> BoxFut<Verdict>;
}

/// Prompts on stderr and reads the answers as lines from stdin. Shown even
/// with `--quiet`. End of input is an error, which fails the test, and so
/// does every prompt after it. End of input in place of a fail note fails
/// the test as the person chose, without a note.
///
/// At an ask, a non-empty line is the answer and an empty line opens the
/// menu of keys; an `ask_secret` answer is read with the terminal's echo
/// off.
#[derive(Debug, Default)]
pub struct TerminalPrompter;

impl Prompter for TerminalPrompter {
    fn ask(&self, prompt: Prompt) -> BoxFut<Verdict> {
        Box::pin(async move {
            if prompt.kind == PromptKind::AskSecret {
                // Refuse rather than show the secret as it is typed.
                drop(EchoOff::new().context("cannot hide the answer: no echo control")?);
            }

            drain_typed_ahead().await;
            let next_line = |hidden: bool| async move {
                let _echo = if hidden { EchoOff::new().ok() } else { None };
                read_line().await
            };
            answer(&prompt, next_line, &mut std::io::stderr()).await
        })
    }
}

/// Shows `prompt` on `out` and reads answers from `next_line` (`None` at the
/// end of input) until the person decided: the terminal prompt's loop.
/// `next_line(true)` reads without echo: only the answer of an `ask_secret`.
///
/// # Errors
///
/// Fails at the end of input, before a decision, and when `out` cannot be
/// written.
async fn answer<F, Fut>(prompt: &Prompt, mut next_line: F, out: &mut impl Write) -> Result<Verdict>
where
    F: FnMut(bool) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let hidden = prompt.kind == PromptKind::AskSecret;
    // An ask reads its answer until an empty line opens the menu.
    let mut at_menu = !prompt.kind.asks();
    let keys = |at_menu: bool| {
        if at_menu && prompt.kind.asks() {
            ASK_MENU
        } else {
            menu(prompt.kind)
        }
    };

    write!(out, "{}", render(prompt))?;
    loop {
        out.flush()?;
        let Some(line) = next_line(hidden && !at_menu).await else {
            bail!("no answer: end of input");
        };
        if !at_menu {
            if hidden {
                // The person's Enter was not echoed either.
                writeln!(out)?;
            }
            if !line.trim().is_empty() {
                return Ok(Verdict::Answer(line));
            }
            at_menu = true;
            write!(out, "{ASK_MENU}")?;
            continue;
        }

        match key(&line) {
            Key::Answer(Verdict::Fail(_)) => {
                write!(out, "   note (optional): ")?;
                out.flush()?;
                let note = next_line(false).await.unwrap_or_default();
                let note = note.trim();
                return Ok(Verdict::Fail((!note.is_empty()).then(|| note.to_string())));
            }
            Key::Answer(Verdict::Continue) if prompt.kind.asks() => {
                at_menu = false;
                write!(out, "{}", menu(prompt.kind))?;
            }
            Key::Answer(verdict) => return Ok(verdict),
            Key::Reask if prompt.kind == PromptKind::Retry => return Ok(Verdict::Continue),
            Key::Reask => {
                at_menu = !prompt.kind.asks();
                write!(out, "{}", render(prompt))?;
            }
            Key::LastResponse => {
                let last = prompt.last_response.as_deref();
                writeln!(out, "{}", last.unwrap_or("   (no response yet)"))?;
                write!(out, "{}", keys(at_menu))?;
            }
            Key::Unknown => write!(out, "{}", keys(at_menu))?,
        }
    }
}

/// What a line typed at the terminal prompt means.
#[derive(Debug, PartialEq, Eq)]
enum Key {
    /// A decision.
    Answer(Verdict),
    /// Show the prompt again.
    Reask,
    /// Show the last response.
    LastResponse,
    /// Not a key of the menu.
    Unknown,
}

/// Reads one typed line: Enter or `c`/`y` continue, `f`/`n` fail (the note
/// follows), `s` skip, `r` re-ask (at a retry: retry), `l` last response,
/// `a` abort.
fn key(line: &str) -> Key {
    match line.trim().to_ascii_lowercase().as_str() {
        "" | "c" | "y" | "yes" => Key::Answer(Verdict::Continue),
        "f" | "n" | "no" => Key::Answer(Verdict::Fail(None)),
        "s" => Key::Answer(Verdict::Skip),
        "a" => Key::Answer(Verdict::Abort),
        "r" => Key::Reask,
        "l" => Key::LastResponse,
        _ => Key::Unknown,
    }
}

/// The prompt as shown on the terminal.
fn render(p: &Prompt) -> String {
    let (mark, step) = (
        if p.kind == PromptKind::Pause {
            "⏸ "
        } else {
            "? "
        },
        p.step
            .as_ref()
            .map(|s| format!(" · step '{s}'"))
            .unwrap_or_default(),
    );
    let message = p.message.replace('\n', "\n   ");
    format!("\n{mark} {}{step}\n   {message}\n{}", p.test, menu(p.kind))
}

/// The key line of the prompt.
fn menu(kind: PromptKind) -> &'static str {
    match kind {
        PromptKind::Pause => {
            "   [Enter] continue  [f] fail…  [s] skip  [r] re-ask  [l] last response  [a] abort run\n   > "
        }
        PromptKind::Confirm => {
            "   [Enter/y] yes  [n] no…  [s] skip  [r] re-ask  [l] last response  [a] abort run\n   > "
        }
        PromptKind::Ask => "   type the answer, then Enter (an empty line shows the keys)\n   > ",
        PromptKind::AskSecret => {
            "   type the answer (hidden), then Enter (an empty line shows the keys)\n   > "
        }
        PromptKind::Retry => {
            "   [Enter/r] retry  [f] fail…  [s] skip  [l] last response  [a] abort run\n   > "
        }
    }
}

/// The keys of an ask, shown after an empty line.
const ASK_MENU: &str = "   [Enter] back to the answer  [f] fail…  [s] skip  [r] re-ask  [l] last response  [a] abort run\n   > ";

/// The terminal's echo, switched off while this lives and restored when it
/// is dropped, also when the prompt is given up on. A no-op when stdin is
/// not a terminal, since then nothing is echoed.
struct EchoOff(Option<EchoMode>);

/// The terminal mode to restore.
#[cfg(unix)]
type EchoMode = rustix::termios::Termios;
/// The console mode to restore.
#[cfg(windows)]
type EchoMode = u32;
/// Nothing to restore: no echo control on this platform.
#[cfg(not(any(unix, windows)))]
type EchoMode = ();

impl EchoOff {
    /// Switches the echo of the terminal on stdin off.
    ///
    /// # Errors
    ///
    /// Fails when stdin is a terminal whose echo cannot be switched off.
    fn new() -> std::io::Result<Self> {
        if !stdin_is_terminal() {
            return Ok(Self(None));
        }
        let saved = get_mode()?;
        set_mode(&without_echo(&saved))?;
        Ok(Self(Some(saved)))
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        if let Some(saved) = self.0.take() {
            let _ = set_mode(&saved);
        }
    }
}

/// The terminal mode of stdin.
#[cfg(unix)]
fn get_mode() -> std::io::Result<EchoMode> {
    Ok(rustix::termios::tcgetattr(std::io::stdin())?)
}

/// Sets the terminal mode of stdin.
#[cfg(unix)]
fn set_mode(mode: &EchoMode) -> std::io::Result<()> {
    use rustix::termios::{OptionalActions, tcsetattr};
    Ok(tcsetattr(std::io::stdin(), OptionalActions::Now, mode)?)
}

/// `mode` with echo off; line editing stays on.
#[cfg(unix)]
fn without_echo(mode: &EchoMode) -> EchoMode {
    let mut quiet = mode.clone();
    quiet.local_modes.remove(rustix::termios::LocalModes::ECHO);
    quiet
}

/// The console mode of stdin.
#[cfg(windows)]
fn get_mode() -> std::io::Result<EchoMode> {
    crossterm_winapi::ConsoleMode::from(crossterm_winapi::Handle::current_in_handle()?).mode()
}

/// Sets the console mode of stdin.
#[cfg(windows)]
fn set_mode(mode: &EchoMode) -> std::io::Result<()> {
    crossterm_winapi::ConsoleMode::from(crossterm_winapi::Handle::current_in_handle()?)
        .set_mode(*mode)
}

/// `mode` with echo off; line input stays on.
#[cfg(windows)]
fn without_echo(mode: &EchoMode) -> EchoMode {
    /// `ENABLE_ECHO_INPUT` of the Windows console API.
    const ENABLE_ECHO_INPUT: u32 = 0x0004;
    mode & !ENABLE_ECHO_INPUT
}

/// Fails: no echo control on this platform.
#[cfg(not(any(unix, windows)))]
fn get_mode() -> std::io::Result<EchoMode> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Never called: [`get_mode`] fails first.
#[cfg(not(any(unix, windows)))]
fn set_mode(_: &EchoMode) -> std::io::Result<()> {
    Ok(())
}

/// Never called: [`get_mode`] fails first.
#[cfg(not(any(unix, windows)))]
fn without_echo(_: &EchoMode) -> EchoMode {}

/// Lines read from stdin and not yet taken by a prompt.
type Lines = tokio::sync::Mutex<tokio::sync::mpsc::Receiver<String>>;

/// How many typed lines wait for a prompt before the reader thread blocks.
const TYPED_AHEAD: usize = 16;

/// Set once stdin ended; every prompt after that fails at once.
static STDIN_ENDED: AtomicBool = AtomicBool::new(false);

/// The next line from stdin, `None` at its end. One thread reads stdin for
/// the whole process, so an abandoned prompt leaves no read behind.
async fn read_line() -> Option<String> {
    if STDIN_ENDED.load(Ordering::Relaxed) {
        return None;
    }

    let line = stdin_lines().lock().await.recv().await;
    if line.is_none() {
        STDIN_ENDED.store(true, Ordering::Relaxed);
    }
    line
}

/// Drops lines typed before the prompt was shown (e.g. after an earlier
/// pause timed out), so they don't answer it, and notes the end of stdin.
async fn drain_typed_ahead() {
    use tokio::sync::mpsc::error::TryRecvError;

    let mut lines = stdin_lines().lock().await;
    loop {
        match lines.try_recv() {
            Ok(_) => {}
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                STDIN_ENDED.store(true, Ordering::Relaxed);
                break;
            }
        }
    }
}

/// Whether stdin is a terminal, found out once before the reader thread
/// starts: on Windows the check of a pipe waits behind a pending read of
/// it, which may never end.
fn stdin_is_terminal() -> bool {
    use std::io::IsTerminal as _;

    static TERMINAL: OnceLock<bool> = OnceLock::new();
    *TERMINAL.get_or_init(|| std::io::stdin().is_terminal())
}

/// The stdin lines, starting the reader thread on first use.
fn stdin_lines() -> &'static Lines {
    static LINES: OnceLock<Lines> = OnceLock::new();
    LINES.get_or_init(|| {
        stdin_is_terminal();
        let (tx, rx) = tokio::sync::mpsc::channel(TYPED_AHEAD);
        std::thread::spawn(move || {
            for line in std::io::stdin().lines() {
                let Ok(line) = line else { break };
                if tx.blocking_send(line).is_err() {
                    break;
                }
            }
        });
        tokio::sync::Mutex::new(rx)
    })
}

/// Pause bookkeeping of one scope frame.
#[derive(Debug, Default)]
pub(crate) struct PauseState(Mutex<PauseInner>);

/// The fields of [`PauseState`].
#[derive(Debug, Default)]
struct PauseInner {
    /// Time spent in finished pauses.
    paused: Duration,
    /// When the pauses running now began: the start of the first of them.
    since: Option<Instant>,
    /// How many pauses are running now; `since` is cleared when the last ends.
    active: usize,
    /// How a person ended the scope, if they did (skip or fail).
    ended: Option<Outcome>,
    /// A summary of the last response received in the scope.
    last_response: Option<String>,
}

impl PauseState {
    /// Time paused so far, including a pause running now.
    pub(crate) fn paused(&self) -> Duration {
        let s = self.0.lock().unwrap();
        s.paused + s.since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    /// Whether a pause is running now.
    fn pausing(&self) -> bool {
        self.0.lock().unwrap().since.is_some()
    }

    /// The outcome a person chose for the scope, if any.
    pub(crate) fn ended(&self) -> Option<Outcome> {
        self.0.lock().unwrap().ended.clone()
    }

    /// Remembers `summary` as the scope's last response.
    pub(crate) fn set_last_response(&self, summary: String) {
        self.0.lock().unwrap().last_response = Some(summary);
    }
}

/// Runs `fut` with a deadline `timeout` after now, moved back by the time the
/// scope of `cx` (or one inside it) spends paused. `None` when it ran out.
pub(crate) async fn within<F: Future>(cx: &Ctx, timeout: Duration, fut: F) -> Option<F::Output> {
    let clock = cx.pause_state();
    let (started, base) = (Instant::now(), clock.paused());
    tokio::pin!(fut);
    loop {
        let extra = clock.paused().saturating_sub(base);
        let mut deadline = started + timeout + extra;
        if clock.pausing() {
            // The deadline keeps moving while paused; look again shortly.
            deadline = deadline.max(Instant::now() + Duration::from_millis(50));
        }

        match tokio::time::timeout_at(deadline.into(), &mut fut).await {
            Ok(out) => return Some(out),
            Err(_) if clock.pausing() || clock.paused().saturating_sub(base) > extra => {}
            Err(_) => return None,
        }
    }
}

/// Marks a pause on every frame of a scope chain while it lives; dropping it
/// (also when the pausing task is aborted) ends it, and the last of
/// concurrent pauses books the time they spanned together.
struct Pausing {
    /// The scope that paused.
    cx: Ctx,
    /// When the pause began.
    started: Instant,
}

impl Pausing {
    /// Starts a pause on `cx` and its enclosing scopes.
    fn start(cx: &Ctx) -> Self {
        let started = Instant::now();
        for state in cx.pause_states() {
            let mut s = state.0.lock().unwrap();
            s.since.get_or_insert(started);
            s.active += 1;
        }

        Pausing {
            cx: cx.clone(),
            started,
        }
    }
}

impl Drop for Pausing {
    fn drop(&mut self) {
        for state in self.cx.pause_states() {
            let mut s = state.0.lock().unwrap();
            s.active -= 1;
            // The frame stays paused until the last of concurrent pauses ends.
            if s.active == 0
                && let Some(since) = s.since.take()
            {
                s.paused += since.elapsed();
            }
        }
    }
}

tokio::task_local! {
    /// The name of the innermost step running on this task.
    static STEP: String;
}

/// Runs `work` as step `name`, so a pause inside it names the step.
pub(crate) async fn in_step<F: Future>(name: String, work: F) -> F::Output {
    STEP.scope(name, work).await
}

/// The process-wide prompt lock: one person, one prompt at a time.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl Ctx {
    /// Waits until a person continues, after showing them `message`. Use it
    /// in tests marked interactive.
    ///
    /// # Errors
    ///
    /// Fails when the person fails, skips or aborts (the test then ends that
    /// way, even if the error is caught; an abort also cancels the run), or
    /// when the run does not ask (mark the test interactive).
    pub async fn pause(&self, message: impl Into<String>) -> Result<()> {
        self.prompt(PromptKind::Pause, message.into(), None)
            .await
            .map(drop)
    }

    /// Asks a person `question`; yes returns, no fails the test with the
    /// person's note.
    ///
    /// # Errors
    ///
    /// As [`Ctx::pause`].
    pub async fn confirm(&self, question: impl Into<String>) -> Result<()> {
        self.prompt(PromptKind::Confirm, question.into(), None)
            .await
            .map(drop)
    }

    /// Asks a person `question` and returns the text they typed. The answer
    /// is recorded, redacted, as the step's verdict `answer: <text>`.
    ///
    /// # Errors
    ///
    /// As [`Ctx::pause`].
    pub async fn ask(&self, question: impl Into<String>) -> Result<String> {
        self.prompt(PromptKind::Ask, question.into(), None).await
    }

    /// As [`Ctx::ask`], but the answer is read without echo and registered
    /// with the run's redactor as a secret. It is recorded only as
    /// `provided`; a value under [`MIN_SECRET_LEN`] characters is not masked
    /// where the test itself writes it.
    ///
    /// [`MIN_SECRET_LEN`]: crate::redact::MIN_SECRET_LEN
    ///
    /// # Errors
    ///
    /// As [`Ctx::pause`].
    pub async fn ask_secret(&self, question: impl Into<String>) -> Result<String> {
        self.prompt(PromptKind::AskSecret, question.into(), None)
            .await
    }

    /// [`Ctx::pause`], [`Ctx::confirm`], [`Ctx::ask`] or
    /// [`Ctx::ask_secret`] with an optional `timeout`: without an answer by
    /// then, the test fails. Returns the typed answer of an ask, an empty
    /// string otherwise. Prompt texts are redacted; the pause is recorded as
    /// a step `<kind>: <message>` with its verdict, and with an event sink
    /// set it is sent as that step's `StepStarted` and `StepFinished`, so a
    /// UI sees a test wait for a person.
    ///
    /// # Errors
    ///
    /// As [`Ctx::pause`], and when `timeout` runs out.
    ///
    /// # Panics
    ///
    /// Panics if the frame's pause mutex is poisoned.
    pub async fn prompt(
        &self,
        kind: PromptKind,
        message: String,
        timeout: Option<Duration>,
    ) -> Result<String> {
        let cfg = self.config();
        if cfg.interactive != InteractivePolicy::Ask {
            bail!(
                "cx.{kind} needs a person, but this run does not ask (interactive policy `{}`): mark the test interactive",
                cfg.interactive
            );
        }

        if self.under_load() {
            bail!("cx.{kind}: load runs cannot pause for a person");
        }

        let redactor = &cfg.redactor;
        let message = redactor.redact(&message);
        let prompt = Prompt {
            kind,
            test: self.test_id().unwrap_or_else(|| self.path()),
            step: STEP.try_with(Clone::clone).ok(),
            message: message.clone(),
            last_response: self.last_response().map(|r| redactor.redact(&r)),
        };

        // Waiting for another prompt counts as paused too.
        let pausing = Pausing::start(self);
        let name = format!("{kind}: {message}");
        let ids = crate::events::step_started(self, &name);
        let _turn = TURN.lock().await;
        let asked = cfg.prompter.ask(prompt);
        let verdict = match timeout {
            Some(t) => tokio::time::timeout(t, asked).await.ok(),
            None => Some(asked.await),
        };
        let started = pausing.started;
        let paused_ms = started.elapsed().as_secs_f64() * 1000.0;
        drop(pausing);

        let verdict = screen(kind, verdict, redactor);
        let (mut label, result) = conclude(kind, verdict.transpose(), timeout);
        if label == "error" && cfg.cancel.is_cancelled() {
            // The prompter gave up because the run was cancelled (a UI closes
            // its prompt then): the test ends as the cancel ends it. A timeout
            // is `Ok(None)` ("timeout"), never `Err`, so it still fails the test.
            cfg.cancel.mark_cut_short();
            label = crate::runner::CANCELLED.into();
        }

        if let Err(e) = &result
            && let Some(outcome) = ending(kind, e, &label)
        {
            self.pause_state().0.lock().unwrap().ended = Some(outcome);
        }
        // After the test's own outcome is set, so the abort fails it rather than cancelling it.
        if label == "abort" {
            cfg.cancel.cancel();
        }

        let error = result
            .as_ref()
            .err()
            .map(|e| redactor.redact(&format!("{e:#}")));
        self.prompted(name, ids, (started, paused_ms), error, &label);
        result
    }

    /// Ends the prompt step `name` with `ids` (from its `StepStarted`, with
    /// a sink), which began at `started` and paused `paused_ms`: sends its
    /// `StepFinished` and records it with its `error` and verdict `label`.
    fn prompted(
        &self,
        name: String,
        ids: Option<(StepId, Option<StepId>)>,
        (started, paused_ms): (Instant, f64),
        error: Option<String>,
        label: &str,
    ) {
        if let Some((id, _)) = ids {
            crate::events::step_finished(self, id, started, paused_ms, error.clone());
        }

        self.record_step(StepReport {
            name,
            duration_ms: paused_ms,
            error,
            id: ids.map(|(id, _)| id),
            parent: ids.and_then(|(_, parent)| parent),
            verdict: Some(self.config().redactor.redact(label)),
        });
    }

    /// Whether this run asks a person: its policy is `ask` and it is not a
    /// load run.
    pub(crate) fn asks(&self) -> bool {
        self.config().interactive == InteractivePolicy::Ask && !self.under_load()
    }

    /// Whether this scope runs under `apitest load`, which never asks.
    fn under_load(&self) -> bool {
        #[cfg(feature = "load")]
        let loaded = self.metrics().is_some();
        #[cfg(not(feature = "load"))]
        let loaded = false;
        loaded
    }

    /// The last response received in this scope or an enclosing one.
    fn last_response(&self) -> Option<String> {
        self.pause_states()
            .find_map(|s| s.0.lock().unwrap().last_response.clone())
    }
}

/// Registers the answer of an `ask_secret` with `redactor`, before anything
/// is recorded (a value too short to mask is never written), and redacts a
/// fail note, which a person typed and may hold a secret of the run.
fn screen(
    kind: PromptKind,
    verdict: Option<Result<Verdict>>,
    redactor: &crate::redact::Redactor,
) -> Option<Result<Verdict>> {
    verdict.map(|v| {
        v.map(|v| match v {
            Verdict::Answer(secret) if kind == PromptKind::AskSecret => {
                redactor.secret(&secret);
                Verdict::Answer(secret)
            }
            Verdict::Fail(Some(note)) => Verdict::Fail(Some(redactor.redact(&note))),
            other => other,
        })
    })
}

/// The verdict as a step label (`continue`, `retry`, `answer: <text>`,
/// `provided`, `fail: <note>`, `skip`, `abort`, `timeout`) and what the pause
/// returns.
/// `verdict` is `None` on timeout.
fn conclude(
    kind: PromptKind,
    verdict: Result<Option<Verdict>>,
    timeout: Option<Duration>,
) -> (String, Result<String>) {
    match verdict {
        Err(e) => ("error".into(), Err(e.context(format!("{kind} prompt")))),
        Ok(None) => {
            let t = timeout.unwrap_or_default();
            (
                "timeout".into(),
                Err(anyhow::anyhow!("no answer to the {kind} within {t:?}")),
            )
        }
        Ok(Some(Verdict::Answer(text))) if kind == PromptKind::AskSecret => {
            ("provided".into(), Ok(text))
        }
        Ok(Some(Verdict::Answer(text))) if kind == PromptKind::Ask => {
            (format!("answer: {text}"), Ok(text))
        }
        Ok(Some(Verdict::Continue | Verdict::Answer(_))) if kind == PromptKind::Retry => {
            ("retry".into(), Ok(String::new()))
        }
        Ok(Some(Verdict::Continue | Verdict::Answer(_))) => ("continue".into(), Ok(String::new())),
        Ok(Some(Verdict::Fail(note))) => {
            let why = match kind {
                PromptKind::Confirm => "answered no",
                PromptKind::Retry => "not retried",
                _ => "failed at a pause",
            };
            match note {
                Some(n) => (format!("fail: {n}"), Err(anyhow::anyhow!("{why}: {n}"))),
                None => ("fail".into(), Err(anyhow::anyhow!("{why}"))),
            }
        }
        Ok(Some(Verdict::Skip)) => ("skip".into(), Err(anyhow::anyhow!("skipped at a pause"))),
        Ok(Some(Verdict::Abort)) => (
            "abort".into(),
            Err(anyhow::anyhow!("the run was aborted at a pause")),
        ),
    }
}

/// The outcome the test keeps after a `kind` pause that ended with `e`
/// labelled `label`: skipped for `skip` and `cancelled` (a prompter error
/// in a cancelled run), failed for a person's `fail` or
/// `abort` and for a prompter error such as end of input. At a retry only
/// `skip` and `abort` stick; otherwise the step fails with its own error.
fn ending(kind: PromptKind, e: &anyhow::Error, label: &str) -> Option<Outcome> {
    let failed = label.starts_with("fail") || label == "error";
    if label == "skip" {
        Some(Outcome::Skipped {
            reason: "skipped at a pause".into(),
        })
    } else if label == crate::runner::CANCELLED {
        Some(Outcome::Skipped {
            reason: label.into(),
        })
    } else if label == "abort" || (failed && kind != PromptKind::Retry) {
        Some(Outcome::failed(e))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::IsTerminal;

    /// A pause in test `people::check` with `last_response`.
    fn pause(last_response: Option<&str>) -> Prompt {
        Prompt {
            kind: PromptKind::Pause,
            test: "people::check".into(),
            step: None,
            message: "Look.".into(),
            last_response: last_response.map(Into::into),
        }
    }

    /// Runs the answer loop for `prompt` on the typed `lines`, then end of
    /// input; returns the result and what was written.
    fn answer_lines(prompt: &Prompt, lines: &[&str]) -> (Result<Verdict>, String) {
        let (verdict, out, _) = answer_hidden(prompt, lines);
        (verdict, out)
    }

    /// As [`answer_lines`], and whether each line was read without echo.
    fn answer_hidden(prompt: &Prompt, lines: &[&str]) -> (Result<Verdict>, String, Vec<bool>) {
        let mut lines: VecDeque<String> = lines.iter().map(|l| (*l).to_string()).collect();
        let (mut out, mut hidden) = (Vec::new(), Vec::new());
        let next_line = |h| {
            hidden.push(h);
            let line = lines.pop_front();
            async move { line }
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let verdict = rt.block_on(answer(prompt, next_line, &mut out));
        (verdict, String::from_utf8(out).unwrap(), hidden)
    }

    /// A prompt of `kind`, otherwise as [`pause`].
    fn of(kind: PromptKind) -> Prompt {
        Prompt {
            kind,
            ..pause(None)
        }
    }

    /// At an ask, a non-empty line is the answer, kept as typed.
    #[test]
    fn an_ask_returns_the_typed_line() {
        let (verdict, out, hidden) = answer_hidden(&of(PromptKind::Ask), &["  the code ", "x"]);
        assert_eq!(verdict.unwrap(), Verdict::Answer("  the code ".into()));
        assert!(
            out.ends_with("an empty line shows the keys)\n   > "),
            "{out}"
        );
        assert_eq!(hidden, [false]);
    }

    /// An empty line shows the keys; Enter goes back to the answer, and the
    /// keys skip, abort, fail with a note, re-ask or show the last response.
    #[test]
    fn an_empty_line_at_an_ask_shows_the_keys() {
        let ask = of(PromptKind::Ask);
        let (verdict, out) = answer_lines(&ask, &["", "", "42"]);
        assert_eq!(verdict.unwrap(), Verdict::Answer("42".into()));
        assert_eq!(
            out.matches("[Enter] back to the answer").count(),
            1,
            "{out}"
        );
        assert_eq!(
            out.matches("type the answer, then Enter").count(),
            2,
            "{out}"
        );

        for (lines, expected) in [
            (&["", "s"][..], Verdict::Skip),
            (&["", "a"][..], Verdict::Abort),
            (
                &["", "f", "wrong code"][..],
                Verdict::Fail(Some("wrong code".into())),
            ),
            (&["", "r", "7"][..], Verdict::Answer("7".into())),
            (&["", "l", "?", "c", "8"][..], Verdict::Answer("8".into())),
        ] {
            let (verdict, _) = answer_lines(&ask, lines);
            assert_eq!(verdict.unwrap(), expected, "{lines:?}");
        }

        let (_, out) = answer_lines(&ask, &["", "l", "?"]);
        assert!(
            out.contains("(no response yet)\n   [Enter] back to the answer"),
            "{out}"
        );
        assert_eq!(
            out.matches("[Enter] back to the answer").count(),
            3,
            "{out}"
        );
    }

    /// An `ask_secret` reads only its answer without echo, never writes it,
    /// and ends each hidden line itself; keys and the note are echoed.
    #[test]
    fn secret_answers_are_read_hidden_and_never_written() {
        let secret = of(PromptKind::AskSecret);
        let (verdict, out, hidden) = answer_hidden(&secret, &["", "?", "", "hunter2"]);
        assert_eq!(verdict.unwrap(), Verdict::Answer("hunter2".into()));
        assert_eq!(hidden, [true, false, false, true]);
        assert!(!out.contains("hunter2"), "{out}");
        assert!(
            out.ends_with("(hidden), then Enter (an empty line shows the keys)\n   > \n"),
            "{out}"
        );

        let (verdict, _, hidden) = answer_hidden(&secret, &["", "f", "no code"]);
        assert_eq!(verdict.unwrap(), Verdict::Fail(Some("no code".into())));
        assert_eq!(hidden, [true, false, false]);
    }

    /// Without a terminal on stdin there is no echo to switch off.
    #[test]
    fn echo_off_is_a_no_op_without_a_terminal() {
        if !std::io::stdin().is_terminal() {
            assert!(EchoOff::new().unwrap().0.is_none());
        }
    }

    /// Enter, `s` and `a` decide at once, after the prompt was shown.
    #[test]
    fn keys_decide() {
        for (line, expected) in [
            ("", Verdict::Continue),
            ("s", Verdict::Skip),
            ("A", Verdict::Abort),
        ] {
            let (verdict, out) = answer_lines(&pause(None), &[line, "never read"]);
            assert_eq!(verdict.unwrap(), expected, "{line:?}");
            assert!(out.contains("people::check"), "{out}");
            assert!(out.ends_with("[a] abort run\n   > "), "{out}");
        }
    }

    /// A fail note is trimmed; a blank note or none at all is `None`.
    #[test]
    fn fail_notes_are_trimmed_and_blank_ones_dropped() {
        let cases: [(&[&str], Option<&str>); 3] = [
            (&["f", "  wrong total  "], Some("wrong total")),
            (&["no", "   "], None),
            (&["n"], None),
        ];
        for (lines, note) in cases {
            let (verdict, out) = answer_lines(&pause(None), lines);
            assert_eq!(
                verdict.unwrap(),
                Verdict::Fail(note.map(Into::into)),
                "{lines:?}"
            );
            assert!(out.ends_with("   note (optional): "), "{out}");
        }
    }

    /// `r` shows the prompt again, an unknown key the menu, and the loop
    /// still takes the answer after them.
    #[test]
    fn reask_and_unknown_keys_keep_asking() {
        let (verdict, out) = answer_lines(&pause(None), &["r", "what", "c"]);
        assert_eq!(verdict.unwrap(), Verdict::Continue);
        assert_eq!(out.matches("people::check").count(), 2, "{out}");
        assert_eq!(out.matches("[Enter] continue").count(), 3, "{out}");
    }

    /// `l` shows the last response, or says there is none, then the menu.
    #[test]
    fn last_response_is_shown_on_request() {
        let (verdict, out) = answer_lines(&pause(Some("   GET /echo → 200\nhi")), &["l", "y"]);
        assert_eq!(verdict.unwrap(), Verdict::Continue);
        assert!(
            out.contains("   GET /echo → 200\nhi\n   [Enter] continue"),
            "{out}"
        );

        let (_, out) = answer_lines(&pause(None), &["l", ""]);
        assert!(
            out.contains("   (no response yet)\n   [Enter] continue"),
            "{out}"
        );
    }

    /// End of input before a decision is an error.
    #[test]
    fn end_of_input_is_an_error() {
        let (verdict, _) = answer_lines(&pause(None), &["x"]);
        let e = verdict.unwrap_err();
        assert!(e.to_string().contains("end of input"), "{e}");
    }

    /// A confirm shows its own mark and yes/no menu.
    #[test]
    fn confirms_ask_yes_or_no() {
        let prompt = Prompt {
            kind: PromptKind::Confirm,
            ..pause(None)
        };
        let (verdict, out) = answer_lines(&prompt, &["?", "yes"]);
        assert_eq!(verdict.unwrap(), Verdict::Continue);
        assert!(out.starts_with("\n?  people::check\n"), "{out}");
        assert_eq!(out.matches("[Enter/y] yes  [n] no…").count(), 2, "{out}");
    }

    /// The terminal prompter reads the process's stdin, which nextest
    /// closes: the first prompt fails at end of input and so does the next,
    /// at once. Only under nextest, so `cargo test` at a terminal never
    /// waits for a person.
    #[tokio::test]
    async fn the_terminal_prompter_fails_when_stdin_is_closed() {
        if std::env::var_os("NEXTEST_RUN_ID").is_none() || std::io::stdin().is_terminal() {
            return;
        }

        for kind in [PromptKind::Pause, PromptKind::AskSecret] {
            let e = TerminalPrompter.ask(of(kind)).await.unwrap_err();
            assert!(e.to_string().contains("end of input"), "{e}");
        }
    }

    #[test]
    fn keys() {
        assert_eq!(key(""), Key::Answer(Verdict::Continue));
        assert_eq!(key(" Y "), Key::Answer(Verdict::Continue));
        assert_eq!(key("n"), Key::Answer(Verdict::Fail(None)));
        assert_eq!(key("s"), Key::Answer(Verdict::Skip));
        assert_eq!(key("a"), Key::Answer(Verdict::Abort));
        assert_eq!(key("r"), Key::Reask);
        assert_eq!(key("l"), Key::LastResponse);
        assert_eq!(key("x"), Key::Unknown);
    }

    #[test]
    fn rendering_names_test_and_step() {
        let p = Prompt {
            kind: PromptKind::Pause,
            test: "billing::refund".into(),
            step: Some("finalize".into()),
            message: "Check the inbox.\nThen continue.".into(),
            last_response: None,
        };
        let shown = render(&p);
        assert!(
            shown.contains("billing::refund · step 'finalize'"),
            "{shown}"
        );
        assert!(shown.contains("   Then continue."), "{shown}");
        assert!(shown.contains("[a] abort run"), "{shown}");
    }

    /// At a retry, Enter and `r` run the step again, and the menu offers no
    /// re-ask; fail lets the step's own error stand, skip and abort stick.
    #[test]
    fn retries() {
        let retry = of(PromptKind::Retry);
        for line in ["", "R"] {
            let (verdict, out) = answer_lines(&retry, &[line]);
            assert_eq!(verdict.unwrap(), Verdict::Continue, "{line:?}");
            assert!(
                out.ends_with(
                    "[Enter/r] retry  [f] fail…  [s] skip  [l] last response  [a] abort run\n   > "
                ),
                "{out}"
            );
            assert!(!out.contains("re-ask"), "{out}");
        }

        let c = |v| conclude(PromptKind::Retry, Ok(Some(v)), None);
        assert_eq!(c(Verdict::Continue).0, "retry");
        let (label, r) = c(Verdict::Fail(Some("down".into())));
        let e = r.unwrap_err();
        assert_eq!(
            (label.as_str(), e.to_string().as_str()),
            ("fail: down", "not retried: down")
        );
        assert!(ending(PromptKind::Retry, &e, &label).is_none());
        assert!(ending(PromptKind::Retry, &e, "error").is_none());
        assert!(ending(PromptKind::Retry, &e, "skip").is_some());
        assert!(ending(PromptKind::Retry, &e, "abort").is_some());
        assert_eq!(PromptKind::Retry.to_string(), "retry");
    }

    #[test]
    fn verdicts_conclude() {
        let c = |v| conclude(PromptKind::Confirm, Ok(Some(v)), None);
        assert!(c(Verdict::Continue).1.is_ok());
        let (label, r) = c(Verdict::Fail(Some("wrong total".into())));
        assert_eq!(label, "fail: wrong total");
        assert_eq!(r.unwrap_err().to_string(), "answered no: wrong total");
        let answer = |kind| conclude(kind, Ok(Some(Verdict::Answer("1234".into()))), None);
        let (label, r) = answer(PromptKind::Ask);
        assert_eq!(
            (label.as_str(), r.unwrap().as_str()),
            ("answer: 1234", "1234")
        );
        let (label, r) = answer(PromptKind::AskSecret);
        assert_eq!((label.as_str(), r.unwrap().as_str()), ("provided", "1234"));
        let (label, r) = answer(PromptKind::Pause);
        assert_eq!((label.as_str(), r.unwrap().as_str()), ("continue", ""));
        let (label, r) = conclude(PromptKind::Pause, Ok(None), Some(Duration::from_secs(1)));
        assert_eq!(label, "timeout");
        assert!(ending(PromptKind::Pause, &r.unwrap_err(), &label).is_none());
    }
}
