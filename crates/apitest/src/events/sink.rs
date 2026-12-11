//! The ordered, byte-bounded queue between the runner and a consumer.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::{Event, RunId, RunOutcome, StepId};
use crate::redact::Redactor;

/// Default byte budget of queued `Request` and `Log` events.
pub const DEFAULT_BULK_BYTES: u64 = 8 << 20;

/// Default byte limit of queued lifecycle events (everything else).
pub const DEFAULT_LIFECYCLE_BYTES: u64 = 64 << 20;

/// How often a growing [`Event::Dropped`] is sent at most.
const DROPPED_INTERVAL: Duration = Duration::from_secs(1);

/// Receives a run's events; set it as [`RunConfig::events`](crate::RunConfig::events).
///
/// Cheap to clone; clones feed the same queue. The runner never waits for
/// the consumer. Events are sized by their JSON form. `Request` and `Log`
/// events that would take the queued bulk events past their budget are
/// dropped and counted. Once the queued lifecycle events reach their limit,
/// the sink sends one [`Event::Truncated`] and queues nothing else but the
/// final [`Event::Dropped`] and [`Event::RunFinished`]; what it drops is
/// counted. The run, its report and its exit code are unaffected.
#[derive(Clone)]
pub struct EventSink(Arc<Sink>);

/// The state behind an [`EventSink`] and its clones.
struct Sink {
    /// The queue.
    tx: mpsc::UnboundedSender<Queued>,
    /// Bytes queued and not yet taken, shared with the receiver.
    queued: Arc<Pending>,
    /// Budget of queued bulk bytes.
    bulk_limit: u64,
    /// Limit of queued lifecycle bytes.
    lifecycle_limit: u64,
    /// Set once the lifecycle limit was reached.
    truncated: AtomicBool,
    /// Dropped `Request` events.
    dropped_requests: AtomicU64,
    /// Dropped `Log` events.
    dropped_logs: AtomicU64,
    /// Dropped lifecycle events.
    dropped_lifecycle: AtomicU64,
    /// When a `Dropped` was last sent, and the total it reported.
    reported: Mutex<Option<(Instant, u64)>>,
    /// The last step id handed out.
    steps: AtomicU64,
    /// When the last `RunStarted` was queued, else when the sink was made:
    /// the zero of every `at_ms`.
    epoch: Mutex<Instant>,
}

/// Bytes in the queue, by class.
#[derive(Default)]
struct Pending {
    /// Queued bulk bytes.
    bulk: AtomicU64,
    /// Queued lifecycle bytes.
    lifecycle: AtomicU64,
}

/// One queued event and what it counts against.
struct Queued {
    /// The redacted event.
    event: Event,
    /// Its JSON size.
    bytes: u64,
    /// Whether it counts against the bulk budget.
    bulk: bool,
}

impl fmt::Debug for EventSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventSink")
            .field("bulk_limit", &self.0.bulk_limit)
            .field("lifecycle_limit", &self.0.lifecycle_limit)
            .finish_non_exhaustive()
    }
}

impl EventSink {
    /// A sink with the default limits ([`DEFAULT_BULK_BYTES`],
    /// [`DEFAULT_LIFECYCLE_BYTES`]) and the receiver of its events.
    #[must_use]
    pub fn new() -> (EventSink, EventReceiver) {
        Self::with_limits(DEFAULT_BULK_BYTES, DEFAULT_LIFECYCLE_BYTES)
    }

    /// A sink that queues at most `bulk_bytes` of `Request` and `Log` events
    /// and `lifecycle_bytes` of everything else, and its receiver.
    #[must_use]
    pub fn with_limits(bulk_bytes: u64, lifecycle_bytes: u64) -> (EventSink, EventReceiver) {
        let (tx, rx) = mpsc::unbounded_channel();
        let queued = Arc::new(Pending::default());
        let sink = Sink {
            tx,
            queued: queued.clone(),
            bulk_limit: bulk_bytes,
            lifecycle_limit: lifecycle_bytes,
            truncated: AtomicBool::new(false),
            dropped_requests: AtomicU64::new(0),
            dropped_logs: AtomicU64::new(0),
            dropped_lifecycle: AtomicU64::new(0),
            reported: Mutex::new(None),
            steps: AtomicU64::new(0),
            epoch: Mutex::new(Instant::now()),
        };

        (EventSink(Arc::new(sink)), EventReceiver { rx, queued })
    }

    /// A new step id, unique for this sink.
    pub(crate) fn next_step(&self) -> StepId {
        StepId(self.0.steps.fetch_add(1, Ordering::Relaxed) + 1)
    }

    /// Milliseconds from the run's start (its `RunStarted`) to `at`, for the
    /// `at_ms` of events with a duration; 0 for an `at` before it.
    pub(crate) fn offset_ms(&self, at: Instant) -> f64 {
        let epoch = *self.0.epoch.lock().unwrap_or_else(PoisonError::into_inner);
        at.saturating_duration_since(epoch).as_secs_f64() * 1000.0
    }

    /// Redacts `event` with `redactor` and queues it, or counts it as dropped
    /// (see [`EventSink`]). [`Event::Unknown`] is never queued, and nothing
    /// is once the receiver is gone.
    pub(crate) fn emit(&self, event: Event, redactor: &Redactor) {
        if self.0.tx.is_closed() {
            return;
        }

        if matches!(event, Event::Unknown) {
            debug_assert!(false, "Event::Unknown is only for reading");
            return;
        }

        if matches!(event, Event::RunStarted { .. }) {
            *self.0.epoch.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
        }

        let bulk = event.is_bulk();
        if self.0.truncated.load(Ordering::Acquire) {
            self.count_drop(&event);
            self.report_drops(redactor);
            return;
        }

        let (event, bytes) = redacted(event, redactor);
        let (queued, limit) = if bulk {
            (&self.0.queued.bulk, self.0.bulk_limit)
        } else {
            (&self.0.queued.lifecycle, self.0.lifecycle_limit)
        };

        if queued.fetch_add(bytes, Ordering::AcqRel) + bytes <= limit {
            self.send(event, bytes, bulk);
        } else {
            queued.fetch_sub(bytes, Ordering::AcqRel);
            self.count_drop(&event);
            if !bulk && !self.0.truncated.swap(true, Ordering::AcqRel) {
                let lifecycle_bytes = self.0.queued.lifecycle.load(Ordering::Acquire);
                self.force(Event::Truncated { lifecycle_bytes }, redactor);
            }
        }

        self.report_drops(redactor);
    }

    /// Queues the final `Dropped` and the `RunFinished` of a run, whatever
    /// the limits say.
    pub(crate) fn finish(&self, run: RunId, outcome: RunOutcome, ms: f64, redactor: &Redactor) {
        self.force(self.dropped(), redactor);
        self.force(Event::RunFinished { run, outcome, ms }, redactor);
    }

    /// Queues `event` regardless of the limits.
    fn force(&self, event: Event, redactor: &Redactor) {
        let (event, bytes) = redacted(event, redactor);
        let bulk = event.is_bulk();
        let queued = if bulk {
            &self.0.queued.bulk
        } else {
            &self.0.queued.lifecycle
        };
        queued.fetch_add(bytes, Ordering::AcqRel);
        self.send(event, bytes, bulk);
    }

    /// Puts an already counted event on the queue. A consumer that is gone
    /// is not an error: the run goes on.
    fn send(&self, event: Event, bytes: u64, bulk: bool) {
        let _ = self.0.tx.send(Queued { event, bytes, bulk });
    }

    /// Counts `event` as dropped.
    fn count_drop(&self, event: &Event) {
        let counter = match event {
            Event::Request(_) => &self.0.dropped_requests,
            Event::Log { .. } => &self.0.dropped_logs,
            _ => &self.0.dropped_lifecycle,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// The cumulative drop counts.
    fn dropped(&self) -> Event {
        Event::Dropped {
            requests: self.0.dropped_requests.load(Ordering::Relaxed),
            logs: self.0.dropped_logs.load(Ordering::Relaxed),
            lifecycle: self.0.dropped_lifecycle.load(Ordering::Relaxed),
        }
    }

    /// Sends the drop counts if they grew and none were sent within the last
    /// second. Once truncated, only the final counts are sent.
    fn report_drops(&self, redactor: &Redactor) {
        if self.0.truncated.load(Ordering::Acquire) {
            return;
        }

        let Event::Dropped {
            requests,
            logs,
            lifecycle,
        } = self.dropped()
        else {
            return;
        };
        let total = requests + logs + lifecycle;
        {
            let mut reported = self
                .0
                .reported
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let due = match *reported {
                None => total > 0,
                Some((at, sent)) => total > sent && at.elapsed() >= DROPPED_INTERVAL,
            };
            if !due {
                return;
            }

            *reported = Some((Instant::now(), total));
        }

        self.emit(
            Event::Dropped {
                requests,
                logs,
                lifecycle,
            },
            redactor,
        );
    }
}

/// `event` redacted, and the size of its JSON form.
fn redacted(mut event: Event, redactor: &Redactor) -> (Event, u64) {
    event.redact(redactor);
    let bytes = serde_json::to_vec(&event).map_or(0, |b| b.len() as u64);
    (event, bytes)
}

/// The reading end of an [`EventSink`]. Taking an event frees its bytes in
/// the sink's budget.
pub struct EventReceiver {
    /// The queue.
    rx: mpsc::UnboundedReceiver<Queued>,
    /// Bytes queued and not yet taken, shared with the sink.
    queued: Arc<Pending>,
}

impl fmt::Debug for EventReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventReceiver").finish_non_exhaustive()
    }
}

impl EventReceiver {
    /// The next event; `None` once every sink clone is gone and the queue is
    /// empty.
    pub async fn recv(&mut self) -> Option<Event> {
        let q = self.rx.recv().await?;
        Some(self.take(q))
    }

    /// [`recv`](Self::recv) for a thread outside the async runtime.
    ///
    /// # Panics
    ///
    /// Panics when called on an async runtime thread.
    pub fn blocking_recv(&mut self) -> Option<Event> {
        let q = self.rx.blocking_recv()?;
        Some(self.take(q))
    }

    /// The next event if one is queued.
    pub fn try_recv(&mut self) -> Option<Event> {
        let q = self.rx.try_recv().ok()?;
        Some(self.take(q))
    }

    /// Frees the bytes of `q` and returns its event.
    fn take(&self, q: Queued) -> Event {
        let queued = if q.bulk {
            &self.queued.bulk
        } else {
            &self.queued.lifecycle
        };
        queued.fetch_sub(q.bytes, Ordering::AcqRel);
        q.event
    }
}
