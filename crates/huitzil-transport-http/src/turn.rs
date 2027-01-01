// SPDX-License-Identifier: MPL-2.0
//! HTTP-D105. Requests that start together would otherwise race for the open connection.
use std::cell::RefCell;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Enough for a thread to start and look into the pool, less than any round trip it could save.
const LONGEST_WAIT: Duration = Duration::from_millis(if cfg!(test) { 1_000 } else { 20 });

#[derive(Debug, Default)]
struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    /// The first half has its connection.
    chosen: bool,
    /// The second half is on its way, or doesn't come.
    sent: bool,
}

impl Gate {
    fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.changed.notify_all();
    }
    fn wait(&self, until: impl Fn(&State) -> bool) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let waits = |s: &mut State| !until(s);
        let _ = self.changed.wait_timeout_while(state, LONGEST_WAIT, waits);
    }
}

/// The second half in all its copies. Nobody waits for it once they are gone.
#[derive(Debug)]
struct Second(Arc<Gate>);
impl Drop for Second {
    fn drop(&mut self) {
        self.0.set(|s| s.sent = true);
    }
}

/// Decides which of two requests that start together gets the connection that is already open
/// (HTTP-D105). Give it to the larger answer: an open connection is faster at once, and a new one
/// costs one or two round trips first.
///
/// Where both go over one HTTP/2 or HTTP/3 connection, the other one is sent first instead. A small
/// answer would otherwise come behind what the server has already queued of the large one.
///
/// Set one half of [`ConnectionTurn::pair`] as [`HttpConfig::turn`](crate::HttpConfig::turn) of each request.
#[derive(Clone, Debug)]
pub struct ConnectionTurn {
    gate: Arc<Gate>,
    /// `None` in the first half.
    second: Option<Arc<Second>>,
}

impl ConnectionTurn {
    /// The first half chooses a connection, the second one waits for that, at most 20 ms.
    /// Start both requests right away, each on its own thread.
    #[must_use]
    pub fn pair() -> (Self, Self) {
        let gate = Arc::<Gate>::default();
        let first = Self {
            gate: gate.clone(),
            second: None,
        };
        let second = Some(Arc::new(Second(gate.clone())));
        (first, Self { gate, second })
    }

    /// Call right before the request. The first half stays announced until the guard drops.
    pub(crate) fn begin(&self) -> Option<Choosing> {
        if self.second.is_none() {
            return Some(Choosing(CHOOSING.replace(Some(self.gate.clone()))));
        }
        // It doesn't share the connection of the first half, which has nothing to wait for then.
        self.sent();
        self.gate.wait(|s| s.chosen);
        None
    }

    /// Call right before a request over a shared connection. The first half waits for the second one.
    #[cfg(feature = "http2")]
    pub(crate) fn share(&self) {
        if self.second.is_none() {
            self.gate.wait(|s| s.sent);
        }
    }

    /// The request of this half is on its way.
    pub(crate) fn sent(&self) {
        if self.second.is_some() {
            self.gate.set(|s| s.sent = true);
        }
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
        gate.set(|s| s.chosen = true);
    }
}
