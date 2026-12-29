// SPDX-License-Identifier: MPL-2.0
//! HTTP-D105. Requests that start together would otherwise race for the open connection.
use std::cell::RefCell;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Enough for a thread to start and look into the pool, less than any round trip it could save.
const LONGEST_WAIT: Duration = Duration::from_millis(if cfg!(test) { 1_000 } else { 20 });

#[derive(Debug, Default)]
struct Gate {
    chosen: Mutex<bool>,
    changed: Condvar,
}

/// Decides which of two requests that start together gets the connection that is already open
/// (HTTP-D105). Give it to the larger answer: an open connection is faster at once, and a new one
/// costs one or two round trips first.
///
/// Set one half of [`ConnectionTurn::pair`] as [`HttpConfig::turn`](crate::HttpConfig::turn) of each request.
#[derive(Clone, Debug)]
pub struct ConnectionTurn {
    gate: Arc<Gate>,
    first: bool,
}

impl ConnectionTurn {
    /// The first half chooses a connection, the second one waits for that, at most 20 ms.
    /// Start both requests right away, each on its own thread.
    #[must_use]
    pub fn pair() -> (Self, Self) {
        let gate = Arc::<Gate>::default();
        let first = Self {
            gate: gate.clone(),
            first: true,
        };
        (first, Self { gate, first: false })
    }

    /// Call right before the request. The first half stays announced until the guard drops.
    pub(crate) fn begin(&self) -> Option<Choosing> {
        if self.first {
            return Some(Choosing(CHOOSING.replace(Some(self.gate.clone()))));
        }
        let chosen = self.gate.chosen.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .gate
            .changed
            .wait_timeout_while(chosen, LONGEST_WAIT, |chosen| !*chosen);
        None
    }
}

thread_local! {
    static CHOOSING: RefCell<Option<Arc<Gate>>> = const { RefCell::new(None) };
}

/// Restores an outer request on this thread, on errors too.
pub(crate) struct Choosing(Option<Arc<Gate>>);

impl Drop for Choosing {
    fn drop(&mut self) {
        CHOOSING.set(self.0.take());
    }
}

/// This thread's request has taken an idle connection or is about to open one.
pub(crate) fn chosen() {
    if let Some(gate) = CHOOSING.take() {
        *gate.chosen.lock().unwrap_or_else(|e| e.into_inner()) = true;
        gate.changed.notify_all();
    }
}
