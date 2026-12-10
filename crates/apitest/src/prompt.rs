//! Pauses for a person: `cx.pause(..)` and `cx.confirm(..)`.
//!
//! A pause asks the run's [`Prompter`] ([`RunConfig::prompter`]), one prompt
//! at a time across the process. The plain [`TerminalPrompter`] writes to
//! stderr and reads lines from stdin on a thread of its own, so a pause that
//! is given up on never leaves a read behind. Time spent paused extends the
//! deadline of the fixture, hook, test or cleanup that paused and is
//! reported as [`TestReport::paused_ms`].
//!
//! [`RunConfig::prompter`]: crate::RunConfig::prompter
//! [`TestReport::paused_ms`]: crate::report::TestReport::paused_ms

use std::future::Future;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};

use crate::context::Ctx;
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
}

impl std::fmt::Display for PromptKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Pause => "pause",
            Self::Confirm => "confirm",
        })
    }
}

/// One question to a person. Every text is already redacted.
#[derive(Debug, Clone)]
pub struct Prompt {
    /// Pause or confirm.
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
    /// Go on (for a confirm: yes).
    Continue,
    /// Fail the test, with an optional note (for a confirm: no).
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
/// returns once the person decided. Only one prompt runs at a time.
pub trait Prompter: Send + Sync + std::fmt::Debug {
    /// Shows `prompt` and resolves to the person's verdict.
    fn ask(&self, prompt: Prompt) -> BoxFut<Verdict>;
}

/// Prompts on stderr and reads the answers as lines from stdin. Shown even
/// with `--quiet`. End of input is an error, which fails the test, and so
/// does every prompt after it. End of input in place of a fail note fails
/// the test as the person chose, without a note.
#[derive(Debug, Default)]
pub struct TerminalPrompter;

impl Prompter for TerminalPrompter {
    fn ask(&self, prompt: Prompt) -> BoxFut<Verdict> {
        Box::pin(async move {
            drain_typed_ahead().await;
            answer(&prompt, read_line, &mut std::io::stderr()).await
        })
    }
}

/// Shows `prompt` on `out` and reads answers from `next_line` (`None` at the
/// end of input) until the person decided: the terminal prompt's loop.
///
/// # Errors
///
/// Fails at the end of input, before a decision, and when `out` cannot be
/// written.
async fn answer<F, Fut>(prompt: &Prompt, mut next_line: F, out: &mut impl Write) -> Result<Verdict>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<String>>,
{
    write!(out, "{}", render(prompt))?;
    loop {
        out.flush()?;
        let Some(line) = next_line().await else {
            bail!("no answer: end of input");
        };
        match key(&line) {
            Key::Answer(Verdict::Fail(_)) => {
                write!(out, "   note (optional): ")?;
                out.flush()?;
                let note = next_line().await.unwrap_or_default();
                let note = note.trim();
                return Ok(Verdict::Fail((!note.is_empty()).then(|| note.to_string())));
            }
            Key::Answer(verdict) => return Ok(verdict),
            Key::Reask => write!(out, "{}", render(prompt))?,
            Key::LastResponse => {
                let last = prompt.last_response.as_deref();
                writeln!(out, "{}", last.unwrap_or("   (no response yet)"))?;
                write!(out, "{}", menu(prompt.kind))?;
            }
            Key::Unknown => write!(out, "{}", menu(prompt.kind))?,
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
/// follows), `s` skip, `r` re-ask, `l` last response, `a` abort.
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
    }
}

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

/// The stdin lines, starting the reader thread on first use.
fn stdin_lines() -> &'static Lines {
    static LINES: OnceLock<Lines> = OnceLock::new();
    LINES.get_or_init(|| {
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
    /// When the pause running now began.
    since: Option<Instant>,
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
/// (also when the pausing task is aborted) books the time.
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
            state.0.lock().unwrap().since.get_or_insert(started);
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
            if s.since == Some(self.started) {
                s.since = None;
                s.paused += self.started.elapsed();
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
        self.prompt(PromptKind::Pause, message.into(), None).await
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
    }

    /// [`Ctx::pause`] or [`Ctx::confirm`] with an optional `timeout`: without
    /// an answer by then, the test fails. Prompt texts are redacted; the
    /// pause is recorded as a step `pause: <message>` with its verdict.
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
    ) -> Result<()> {
        let cfg = self.config();
        if cfg.interactive != InteractivePolicy::Ask {
            bail!(
                "cx.{kind} needs a person, but this run does not ask (interactive policy `{}`): mark the test interactive",
                cfg.interactive
            );
        }

        #[cfg(feature = "load")]
        if self.metrics().is_some() {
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
        let _turn = TURN.lock().await;
        let asked = cfg.prompter.ask(prompt);
        let verdict = match timeout {
            Some(t) => tokio::time::timeout(t, asked).await.ok(),
            None => Some(asked.await),
        };
        let paused_ms = pausing.started.elapsed().as_secs_f64() * 1000.0;
        drop(pausing);

        // The note is typed by a person and may hold a secret of the run.
        let verdict = verdict.map(|v| {
            v.map(|v| match v {
                Verdict::Fail(Some(note)) => Verdict::Fail(Some(redactor.redact(&note))),
                other => other,
            })
        });
        let (label, result) = conclude(kind, verdict.transpose(), timeout);
        if let Err(e) = &result
            && let Some(outcome) = ending(e, &label)
        {
            self.pause_state().0.lock().unwrap().ended = Some(outcome);
        }
        // After the test's own outcome is set, so the abort fails it rather than cancelling it.
        if label == "abort" {
            cfg.cancel.cancel();
        }

        self.record_step(StepReport {
            name: format!("{kind}: {message}"),
            duration_ms: paused_ms,
            error: result
                .as_ref()
                .err()
                .map(|e| redactor.redact(&format!("{e:#}"))),
            id: None,
            parent: None,
            verdict: Some(redactor.redact(&label)),
        });
        result
    }

    /// The last response received in this scope or an enclosing one.
    fn last_response(&self) -> Option<String> {
        self.pause_states()
            .find_map(|s| s.0.lock().unwrap().last_response.clone())
    }
}

/// The verdict as a step label (`continue`, `fail: <note>`, `skip`, `abort`,
/// `timeout`) and what the pause returns. `verdict` is `None` on timeout.
fn conclude(
    kind: PromptKind,
    verdict: Result<Option<Verdict>>,
    timeout: Option<Duration>,
) -> (String, Result<()>) {
    match verdict {
        Err(e) => ("error".into(), Err(e.context(format!("{kind} prompt")))),
        Ok(None) => {
            let t = timeout.unwrap_or_default();
            (
                "timeout".into(),
                Err(anyhow::anyhow!("no answer to the {kind} within {t:?}")),
            )
        }
        Ok(Some(Verdict::Continue)) => ("continue".into(), Ok(())),
        Ok(Some(Verdict::Fail(note))) => {
            let why = if kind == PromptKind::Confirm {
                "answered no"
            } else {
                "failed at a pause"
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

/// The outcome the test keeps after a pause that ended with `e` labelled
/// `label`: skipped for `skip`, failed for a person's `fail` or `abort` and
/// for a prompter error such as end of input.
fn ending(e: &anyhow::Error, label: &str) -> Option<Outcome> {
    if label == "skip" {
        Some(Outcome::Skipped {
            reason: "skipped at a pause".into(),
        })
    } else if label.starts_with("fail") || label == "abort" || label == "error" {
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
        let mut lines: VecDeque<String> = lines.iter().map(|l| (*l).to_string()).collect();
        let mut out = Vec::new();
        let next_line = || {
            let line = lines.pop_front();
            async move { line }
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let verdict = rt.block_on(answer(prompt, next_line, &mut out));
        (verdict, String::from_utf8(out).unwrap())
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

        for _ in 0..2 {
            let e = TerminalPrompter.ask(pause(None)).await.unwrap_err();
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

    #[test]
    fn verdicts_conclude() {
        let c = |v| conclude(PromptKind::Confirm, Ok(Some(v)), None);
        assert!(c(Verdict::Continue).1.is_ok());
        let (label, r) = c(Verdict::Fail(Some("wrong total".into())));
        assert_eq!(label, "fail: wrong total");
        assert_eq!(r.unwrap_err().to_string(), "answered no: wrong total");
        let (label, r) = conclude(PromptKind::Pause, Ok(None), Some(Duration::from_secs(1)));
        assert_eq!(label, "timeout");
        assert!(ending(&r.unwrap_err(), &label).is_none());
    }
}
