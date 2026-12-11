//! `apitest run` and `apitest load` with `--events ndjson[=PATH]`: the
//! run's events as newline-delimited JSON, to stderr or a file.

use std::io::Write;
use std::path::PathBuf;
use std::thread::JoinHandle;

use anyhow::{Context as _, Result, anyhow};

use apitest::events::{Event, EventReceiver, EventSink};

/// Where `--events` writes.
#[derive(Clone, Debug)]
pub(crate) enum EventsOut {
    /// `ndjson`: to stderr.
    Stderr,
    /// `ndjson=PATH`: to a file.
    File(PathBuf),
}

/// Parses `--events`: `ndjson` or `ndjson=PATH`.
pub(crate) fn parse(s: &str) -> Result<EventsOut, String> {
    match s.split_once('=') {
        None if s == "ndjson" => Ok(EventsOut::Stderr),
        Some(("ndjson", path)) if !path.is_empty() => Ok(EventsOut::File(path.into())),
        _ => Err("expected `ndjson` or `ndjson=PATH`".into()),
    }
}

/// The thread that writes the events. Dropping it waits for the thread,
/// which ends after `RunFinished` or once the last clone of the sink is
/// dropped, so the end of the stream is written even when the run panics.
/// A load run sends no `RunFinished`: drop every sink before the writer
/// (declare the writer first), or dropping it waits forever.
pub(crate) struct Writer(Option<JoinHandle<std::io::Result<()>>>);

impl Writer {
    /// With `--events`, a sink whose events a new thread writes to `out`,
    /// one JSON object per line, flushed after each.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be created.
    pub(crate) fn start(out: Option<&EventsOut>) -> Result<(Option<Writer>, Option<EventSink>)> {
        let Some(out) = out else {
            return Ok((None, None));
        };

        let out: Box<dyn Write + Send> = match out {
            EventsOut::Stderr => Box::new(std::io::stderr()),
            EventsOut::File(path) => {
                if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(d)?;
                }

                Box::new(
                    std::fs::File::create(path)
                        .with_context(|| format!("creating {}", path.display()))?,
                )
            }
        };
        let (sink, rx) = EventSink::new();

        let thread = std::thread::spawn(move || write(rx, out));
        Ok((Some(Writer(Some(thread))), Some(sink)))
    }

    /// Waits for the thread to write the end of the stream.
    ///
    /// # Errors
    ///
    /// Fails when writing an event failed.
    pub(crate) fn finish(mut self) -> Result<()> {
        match self.0.take() {
            Some(h) => h
                .join()
                .map_err(|_| anyhow!("the events writer panicked"))?
                .context("writing --events"),
            None => Ok(()),
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            let _ = h.join();
        }
    }
}

/// Writes events from `rx` to `out` until `RunFinished` or the end of the queue.
fn write(mut rx: EventReceiver, mut out: Box<dyn Write + Send>) -> std::io::Result<()> {
    while let Some(event) = rx.blocking_recv() {
        let last = matches!(event, Event::RunFinished { .. });
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        out.write_all(&line)?;
        out.flush()?;
        if last {
            break;
        }
    }

    Ok(())
}
