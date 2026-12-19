//! Foxium G8.6: the response metadata Servo's network stack already builds.
//!
//! Servo 0.8 has no embedder callback for a response. The patched `servo-net`
//! hands one to an observer installed here: a bounded copy of the facts of a
//! load, with no body and no Servo object. The host drains this queue in its own
//! loop and sends the events to the app. Nothing here changes a request, a
//! response or a decision.
//!
//! The queue is bounded. When the consumer falls behind, the oldest event is
//! dropped and counted, so a slow reader can never grow memory without limit.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub use net::observer::{ObservedEvent, ObservedPhase};

/// A second consumer of the events, called after the queue keeps its copy.
pub type Consumer = Arc<dyn Fn(&ObservedEvent) + Send + Sync>;

/// The most events this queue holds. One page load of a heavy site is around
/// a hundred loads; a thousand events is several pages of backlog.
pub const MAX_QUEUED: usize = 1024;

#[derive(Default)]
struct Queue {
    events: VecDeque<ObservedEvent>,
    dropped: u64,
}

/// The one observer of this process, shared with the network threads.
///
/// Servo allows one `Servo` per process, so one observer per process is the
/// same rule. [`Observation::install`] returns `None` when an observer is
/// already installed; the first install wins.
#[derive(Clone)]
pub struct Observation {
    queue: Arc<Mutex<Queue>>,
}

impl Observation {
    /// Installs the observer. Call it once, before the first page exists.
    pub fn install() -> Option<Self> {
        Self::install_with(None)
    }

    /// Installs the observer and one extra consumer of every event.
    ///
    /// The host uses this to turn an event into a protocol message as soon as
    /// the network thread produces it. The consumer must not block: it runs on
    /// that thread.
    pub fn install_with(extra: Option<Consumer>) -> Option<Self> {
        let queue = Arc::new(Mutex::new(Queue::default()));
        let sink = queue.clone();
        let installed = net::observer::set_observer(Box::new(move |event| {
            {
                let Ok(mut queue) = sink.lock() else {
                    return;
                };
                if queue.events.len() == MAX_QUEUED {
                    queue.events.pop_front();
                    queue.dropped = queue.dropped.saturating_add(1);
                }
                queue.events.push_back(event.clone());
            }
            if let Some(extra) = &extra {
                extra(&event);
            }
        }));
        if !installed {
            return None;
        }
        net::observer::set_enabled(false);
        Some(Self { queue })
    }

    /// Turns the events on or off. A closed Network view sends nothing.
    pub fn set_enabled(&self, on: bool) {
        net::observer::set_enabled(on);
    }

    /// Takes up to `limit` events, oldest first, and the number of events
    /// dropped since the last call.
    pub fn drain(&self, limit: usize) -> (Vec<ObservedEvent>, u64) {
        let Ok(mut queue) = self.queue.lock() else {
            return (Vec::new(), 0);
        };
        let take = queue.events.len().min(limit);
        let events: Vec<ObservedEvent> = queue.events.drain(..take).collect();
        let dropped = std::mem::take(&mut queue.dropped);
        (events, dropped)
    }

    /// True when the network crate will report to this observer.
    pub fn active(&self) -> bool {
        net::observer::is_observing()
    }

    /// How many events the network crate produced, whether or not they were
    /// drained. Zero means the call sites never ran.
    pub fn reported(&self) -> u64 {
        net::observer::reported()
    }

    /// How many events wait now. For tests and for the status line.
    pub fn queued(&self) -> usize {
        self.queue
            .lock()
            .map(|queue| queue.events.len())
            .unwrap_or(0)
    }
}
