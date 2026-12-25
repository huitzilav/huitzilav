// SPDX-License-Identifier: MPL-2.0
//! HTTP-D55. A generation identifies the entire origin header set used by a GET.
use super::*;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
type Headers = Vec<(String, String)>;
type Callback = Arc<dyn Fn(u64) + Send + Sync>;
#[derive(Default)]
struct State {
    headers: Headers,
    generation: u64,
    callback: Option<Callback>,
    timeout: Duration,
    requested: Option<Instant>,
}
#[derive(Default)]
pub(crate) struct Login {
    state: Mutex<State>,
    changed: Condvar,
}
impl SharedReader {
    /// Register a prompt notification before opening. Return immediately and supply headers later.
    pub fn on_login(&self, timeout: Duration, callback: impl Fn(u64) + Send + Sync + 'static) {
        let mut state = self
            .cancel
            .login
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.cancel.is_cancelled() {
            return;
        }
        state.timeout = timeout;
        let old = state.callback.replace(Arc::new(callback));
        drop(state);
        drop(old);
    }
    /// Replace all origin headers. Identical submissions also advance the generation.
    pub fn set_headers(&self, headers: Headers) -> u64 {
        let login = &self.cancel.login;
        let mut state = login.state.lock().unwrap_or_else(|e| e.into_inner());
        state.headers = headers;
        state.generation += 1;
        state.requested = None;
        login.changed.notify_all();
        state.generation
    }
}
impl Login {
    pub fn new(headers: Headers) -> Self {
        Self {
            state: Mutex::new(State {
                headers,
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    pub fn snapshot(&self) -> (u64, Headers) {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (s.generation, s.headers.clone())
    }
    pub fn close(&self) {
        let old = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .callback
            .take();
        self.changed.notify_all();
        drop(old);
    }
    pub fn refresh(&self, generation: u64, stopped: impl Fn() -> bool) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if stopped() {
            return false;
        }
        if generation != s.generation {
            return true;
        }
        let Some(callback) = s.callback.as_ref() else {
            return false;
        };
        let notify = s.requested.is_none().then(|| callback.clone());
        let start = *s.requested.get_or_insert_with(Instant::now);
        if let Some(callback) = notify {
            drop(s);
            if stopped() {
                return false;
            }
            callback(generation);
            // Captured values may call back into the reader on drop.
            drop(callback);
            s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        }
        while s.generation == generation && !stopped() {
            let left = s.timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return false;
            }
            s = self
                .changed
                .wait_timeout(s, left.min(Duration::from_millis(25)))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        !stopped()
    }
}

#[test]
fn shared_login_releases_callback_outside_lock() {
    struct Capture(std::sync::Weak<Login>);
    impl Drop for Capture {
        fn drop(&mut self) {
            assert!(self.0.upgrade().unwrap().state.try_lock().is_ok());
        }
    }
    let login = Arc::new(Login::default());
    let capture = Capture(Arc::downgrade(&login));
    login.state.lock().unwrap().callback = Some(Arc::new(move |_| {
        let _keep = &capture;
        capture.0.upgrade().unwrap().close();
    }));
    assert!(!login.refresh(0, || false));
}
