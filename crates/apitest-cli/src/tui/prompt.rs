//! Prompts of interactive tests as a modal: the run's [`Prompter`] sends
//! each [`Prompt`] to the event loop, which shows it until the person
//! decided and sends the [`Verdict`] back.
//!
//! The modal offers what the terminal prompt offers: continue (yes, retry),
//! fail with an optional note, skip, abort the run and the last response; an
//! ask takes typed text, an `ask_secret` shows it as `•` only.

use std::fmt;

use anyhow::{Context as _, anyhow};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::{mpsc, oneshot};

use apitest::prompt::{Prompt, PromptKind, Prompter, Verdict};
use apitest::suite::BoxFut;

/// A prompt on its way to the UI, with where its verdict goes.
#[derive(Debug)]
pub(crate) struct Asked {
    /// What to show; its texts are already redacted.
    pub(crate) prompt: Prompt,
    /// Takes the person's verdict. Dropping it ends the prompt with an
    /// error, which fails the test.
    pub(crate) reply: oneshot::Sender<Verdict>,
}

/// The TUI's prompter: hands each prompt to the event loop and waits for
/// its verdict.
#[derive(Debug)]
pub(crate) struct TuiPrompter(pub(crate) mpsc::UnboundedSender<Asked>);

impl Prompter for TuiPrompter {
    /// Sends `prompt` to the event loop and resolves to the verdict.
    ///
    /// # Errors
    ///
    /// Fails when the UI is gone or closed the prompt unanswered, as when
    /// watch mode cancels the run.
    fn ask(&self, prompt: Prompt) -> BoxFut<Verdict> {
        let (reply, verdict) = oneshot::channel();
        let sent = self.0.send(Asked { prompt, reply });
        Box::pin(async move {
            sent.map_err(|_| anyhow!("the TUI is closed"))?;
            verdict
                .await
                .context("the prompt was closed: the run was cancelled")
        })
    }
}

/// What the modal's keys do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The keys of the prompt's kind.
    Menu,
    /// Typing the answer of an ask.
    Answer,
    /// Typing the note of a fail.
    Note,
}

/// The open prompt and what the person typed so far.
pub(crate) struct Modal {
    /// The prompt shown.
    pub(crate) prompt: Prompt,
    /// Where the verdict goes.
    reply: oneshot::Sender<Verdict>,
    /// What keys do now.
    pub(crate) mode: Mode,
    /// The answer typed so far; for an `ask_secret` never drawn.
    pub(crate) answer: String,
    /// The fail note typed so far.
    pub(crate) note: String,
    /// Whether the last response is shown.
    pub(crate) last: bool,
}

impl fmt::Debug for Modal {
    /// Leaves out the typed text, which may be a secret.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Modal")
            .field("prompt", &self.prompt)
            .field("mode", &self.mode)
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

impl Modal {
    /// The modal of `asked`: an ask starts at its answer, the rest at the
    /// keys.
    pub(crate) fn new(asked: Asked) -> Self {
        let mode = if asked.prompt.kind.asks() {
            Mode::Answer
        } else {
            Mode::Menu
        };
        Self {
            prompt: asked.prompt,
            reply: asked.reply,
            mode,
            answer: String::new(),
            note: String::new(),
            last: false,
        }
    }

    /// Whether the prompt is gone: its test ended without the answer, by
    /// the prompt's timeout or a cancelled run.
    pub(crate) fn withdrawn(&self) -> bool {
        self.reply.is_closed()
    }

    /// Sends `verdict`; a prompt withdrawn meanwhile takes none.
    pub(crate) fn answer(self, verdict: Verdict) {
        let _ = self.reply.send(verdict);
    }

    /// Handles a key press; returns the verdict once the person decided.
    pub(crate) fn on_key(&mut self, key: KeyEvent) -> Option<Verdict> {
        match self.mode {
            Mode::Answer => match key.code {
                KeyCode::Enter if !self.answer.is_empty() => {
                    return Some(Verdict::Answer(std::mem::take(&mut self.answer)));
                }
                KeyCode::Enter | KeyCode::Esc => self.mode = Mode::Menu,
                _ => edit(&mut self.answer, key),
            },
            Mode::Note => match key.code {
                KeyCode::Enter => {
                    let note = std::mem::take(&mut self.note).trim().to_string();
                    return Some(Verdict::Fail((!note.is_empty()).then_some(note)));
                }
                KeyCode::Esc => self.mode = Mode::Menu,
                _ => edit(&mut self.note, key),
            },
            Mode::Menu => return self.menu_key(key),
        }

        None
    }

    /// A key at the menu: Enter (or `c`, `y`; at a retry `r`) continues,
    /// `f` or `n` asks for the fail note, `s` skips, `a` aborts, `l` shows
    /// or hides the last response. At an ask, Enter and Esc go back to the
    /// answer.
    fn menu_key(&mut self, key: KeyEvent) -> Option<Verdict> {
        let kind = self.prompt.kind;
        let c = match key.code {
            KeyCode::Enter | KeyCode::Esc if kind.asks() => {
                self.mode = Mode::Answer;
                return None;
            }
            KeyCode::Enter => return Some(Verdict::Continue),
            KeyCode::Char(c) => c.to_ascii_lowercase(),
            _ => return None,
        };

        match c {
            'c' | 'y' if !kind.asks() => return Some(Verdict::Continue),
            'r' if kind == PromptKind::Retry => return Some(Verdict::Continue),
            'f' | 'n' => self.mode = Mode::Note,
            's' => return Some(Verdict::Skip),
            'a' => return Some(Verdict::Abort),
            'l' => self.last = !self.last,
            _ => {}
        }

        None
    }

    /// The key line for the current mode.
    pub(crate) fn keys(&self) -> &'static str {
        match (self.mode, self.prompt.kind) {
            (Mode::Note, _) => "Enter fails the test · Esc back",
            (Mode::Answer, PromptKind::AskSecret) => {
                "type the answer (hidden), Enter sends · Esc keys"
            }
            (Mode::Answer, _) => "type the answer, Enter sends · Esc keys",
            (Mode::Menu, PromptKind::Ask | PromptKind::AskSecret) => {
                "Enter back to the answer · f fail… · s skip · l last response · a abort run"
            }
            (Mode::Menu, PromptKind::Pause) => {
                "Enter continue · f fail… · s skip · l last response · a abort run"
            }
            (Mode::Menu, PromptKind::Confirm) => {
                "Enter/y yes · n no… · s skip · l last response · a abort run"
            }
            (Mode::Menu, PromptKind::Retry) => {
                "Enter/r retry · f fail… · s skip · l last response · a abort run"
            }
        }
    }
}

/// Types `key` into `text`: a character, or Backspace. Keys with Ctrl or
/// Alt type nothing.
fn edit(text: &mut String, key: KeyEvent) {
    match key.code {
        KeyCode::Backspace => {
            text.pop();
        }
        KeyCode::Char(c)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            text.push(c);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::tests::key;

    /// A prompt of `kind` in test `s::t`.
    fn prompt(kind: PromptKind) -> Prompt {
        Prompt {
            kind,
            test: "s::t".into(),
            step: None,
            message: "look".into(),
            last_response: None,
        }
    }

    /// The modal of a `kind` prompt and where its verdict arrives.
    fn modal(kind: PromptKind) -> (Modal, oneshot::Receiver<Verdict>) {
        let (reply, rx) = oneshot::channel();
        let asked = Asked {
            prompt: prompt(kind),
            reply,
        };
        (Modal::new(asked), rx)
    }

    /// The verdict `keys` give at a `kind` prompt, if they decide.
    fn verdict(kind: PromptKind, keys: &[KeyEvent]) -> Option<Verdict> {
        let (mut m, _rx) = modal(kind);
        keys.iter().find_map(|k| m.on_key(*k))
    }

    /// A key press of `code` without modifiers.
    fn code(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// A prompt sent through the prompter arrives on the channel, and its
    /// verdict comes back; a dropped reply or a closed UI is an error.
    #[tokio::test]
    async fn the_prompter_round_trips_through_the_channel() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let prompter = TuiPrompter(tx);
        let asked = prompter.ask(prompt(PromptKind::Pause));
        let Asked {
            prompt: shown,
            reply,
        } = rx.recv().await.unwrap();
        assert_eq!(shown.message, "look");
        reply.send(Verdict::Skip).unwrap();
        assert_eq!(asked.await.unwrap(), Verdict::Skip);

        let asked = prompter.ask(prompt(PromptKind::Pause));
        let m = Modal::new(rx.recv().await.unwrap());
        assert!(!m.withdrawn());
        drop(m);
        let err = asked.await.unwrap_err().to_string();
        assert_eq!(err, "the prompt was closed: the run was cancelled");

        drop(rx);
        let err = prompter.ask(prompt(PromptKind::Pause)).await.unwrap_err();
        assert_eq!(err.to_string(), "the TUI is closed");
    }

    /// A prompt whose test stopped waiting is withdrawn, and answering it
    /// is harmless.
    #[test]
    fn a_prompt_nobody_waits_for_is_withdrawn() {
        let (m, rx) = modal(PromptKind::Pause);
        drop(rx);
        assert!(m.withdrawn());
        m.answer(Verdict::Continue);
    }

    #[test]
    fn menu_keys_decide_by_kind() {
        use PromptKind::{Confirm, Pause, Retry};

        let enter = code(KeyCode::Enter);
        assert_eq!(verdict(Pause, &[enter]), Some(Verdict::Continue));
        assert_eq!(verdict(Pause, &[key('C')]), Some(Verdict::Continue));
        assert_eq!(verdict(Confirm, &[key('y')]), Some(Verdict::Continue));
        assert_eq!(verdict(Retry, &[key('r')]), Some(Verdict::Continue));
        assert_eq!(verdict(Pause, &[key('r'), key('q')]), None);
        assert_eq!(verdict(Pause, &[key('s')]), Some(Verdict::Skip));
        assert_eq!(verdict(Retry, &[key('a')]), Some(Verdict::Abort));
        assert_eq!(verdict(Pause, &[code(KeyCode::Tab)]), None);
    }

    /// `f` or `n` asks for a note: Enter fails with it, trimmed, or without
    /// one; Esc goes back to the keys, and Ctrl types nothing.
    #[test]
    fn a_fail_takes_an_optional_note() {
        let ctrl_x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL);
        let keys = [
            key('n'),
            key(' '),
            key('l'),
            key('a'),
            key('t'),
            key('x'),
            code(KeyCode::Backspace),
            ctrl_x,
            key('e'),
            code(KeyCode::Enter),
        ];
        let late = Some(Verdict::Fail(Some("late".into())));
        assert_eq!(verdict(PromptKind::Confirm, &keys), late);

        let (mut m, _rx) = modal(PromptKind::Pause);
        assert_eq!(m.on_key(key('f')), None);
        assert_eq!(m.keys(), "Enter fails the test · Esc back");
        assert_eq!(m.on_key(code(KeyCode::Esc)), None);
        assert_eq!(m.mode, Mode::Menu);
        assert_eq!(m.on_key(key('l')), None);
        assert!(m.last);
        assert_eq!(m.on_key(key('f')), None);
        assert_eq!(m.on_key(code(KeyCode::Enter)), Some(Verdict::Fail(None)));
    }

    /// An ask starts at its answer: Enter sends a typed one, an empty
    /// Enter or Esc opens the keys, and Enter or Esc there go back.
    #[test]
    fn an_ask_types_its_answer_and_opens_the_keys() {
        let (mut m, _rx) = modal(PromptKind::AskSecret);
        assert_eq!(m.mode, Mode::Answer);
        assert_eq!(m.keys(), "type the answer (hidden), Enter sends · Esc keys");
        assert_eq!(m.on_key(code(KeyCode::Enter)), None);
        assert_eq!(m.mode, Mode::Menu);
        assert!(m.keys().starts_with("Enter back to the answer"));
        assert_eq!(m.on_key(code(KeyCode::Esc)), None);
        assert_eq!(m.on_key(key('4')), None);
        assert_eq!(m.on_key(code(KeyCode::Esc)), None);
        assert_eq!(m.on_key(key('y')), None, "no yes at an ask");
        assert_eq!(m.on_key(code(KeyCode::Enter)), None);
        assert_eq!(m.on_key(key('2')), None);
        assert!(!format!("{m:?}").contains("42"), "{m:?}");
        assert_eq!(
            m.on_key(code(KeyCode::Enter)),
            Some(Verdict::Answer("42".into()))
        );

        let (m, _rx) = modal(PromptKind::Ask);
        assert_eq!(m.keys(), "type the answer, Enter sends · Esc keys");
    }
}
