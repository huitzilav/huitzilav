// SPDX-License-Identifier: MPL-2.0
//! HTTP-D61 and D62 use separate stores with the same limits.
use crate::SpareConnections;
use std::cell::RefCell;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use ureq::http::uri::{Authority, Scheme};
use ureq::unversioned::transport::{ConnectionDetails, Transport};

/// Which of the idle connections a request takes.
#[derive(Clone, Debug, Default)]
pub(crate) enum Choice {
    /// The one that is likely to be the fastest.
    #[default]
    Best,
    /// The one that has received the least, when nobody waits for the answer.
    Coldest,
    /// The best one as well, but it leaves some idle (HTTP-D117).
    Ahead(SpareConnections),
}

thread_local! {
    static CHOICE: RefCell<Choice> = const { RefCell::new(Choice::Best) };
}

pub(crate) fn with_choice<T>(choice: Choice, call: impl FnOnce() -> T) -> T {
    struct Restore(Choice);
    impl Drop for Restore {
        fn drop(&mut self) {
            CHOICE.set(std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(CHOICE.replace(choice));
    call()
}

// Match ureq's PoolKey. Neither the authority nor the proxy belongs in Debug.
#[derive(PartialEq, Eq)]
pub(crate) struct Key(Scheme, Authority, Option<ureq::Proxy>);

impl Key {
    pub fn from_details(details: &ConnectionDetails) -> Option<Self> {
        Some(Self(
            details.uri.scheme()?.clone(),
            details.uri.authority()?.clone(),
            details.config.proxy().cloned(),
        ))
    }

    /// Without a proxy.
    #[cfg(feature = "http2")]
    pub fn direct(uri: &ureq::http::Uri) -> Option<Self> {
        Some(Self(uri.scheme()?.clone(), uri.authority()?.clone(), None))
    }
}

pub(crate) struct Socket {
    pub transport: Box<dyn Transport>,
    pub received: u64,
}

struct Entry<K, S> {
    key: K,
    since: Instant,
    priority: u64,
    socket: S,
}

/// The most recent of the best connections to this host.
fn best<K: Eq, S>(entries: &[Entry<K, S>], key: &K) -> Option<usize> {
    let matching = entries.iter().enumerate().filter(|(_, e)| &e.key == key);
    Some(matching.max_by_key(|(_, e)| e.priority)?.0)
}

pub(crate) struct Store<K = Key, S = Socket> {
    entries: Mutex<Vec<Entry<K, S>>>,
    total: usize,
    per_host: usize,
    age: Duration,
}

impl<K: Eq, S> Store<K, S> {
    pub fn new(cfg: &crate::HttpClientConfig) -> Self {
        Self {
            entries: Mutex::default(),
            total: cfg.max_idle_connections,
            per_host: cfg.max_idle_connections_per_host,
            age: Duration::from_millis(cfg.max_idle_age_ms),
        }
    }

    // Entries are in return order. Move evictions out before closing any sockets.
    fn edit<T>(&self, f: impl FnOnce(&mut Vec<Entry<K, S>>) -> T) -> T {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let expired = entries.partition_point(|e| e.since.elapsed() >= self.age);
        let retired: Vec<_> = entries.drain(..expired).collect();
        let result = f(&mut entries);
        drop(entries);
        drop(retired);
        result
    }

    pub fn insert(&self, key: K, socket: S, priority: u64) {
        if self.total == 0 || self.per_host == 0 || self.age.is_zero() {
            return;
        }
        self.edit(|entries| {
            let host_full = entries.iter().filter(|e| e.key == key).count() >= self.per_host;
            entries.push(Entry {
                key,
                priority,
                since: Instant::now(),
                socket,
            });
            if !host_full && entries.len() <= self.total {
                return None;
            }
            // min_by_key selects the oldest on ties, max_by_key the newest.
            let last = entries.last()?;
            let (i, _) = entries
                .iter()
                .enumerate()
                .filter(|(_, e)| !host_full || e.key == last.key)
                .min_by_key(|(_, e)| e.priority)?;
            Some(entries.remove(i))
        });
    }

    pub fn clear(&self) {
        drop(self.edit(std::mem::take));
    }

    pub fn checkout(&self, key: &K, healthy: impl FnMut(&mut S) -> bool) -> Option<S> {
        self.checkout_by(key, best, healthy)
    }

    fn checkout_by(
        &self,
        key: &K,
        mut pick: impl FnMut(&[Entry<K, S>], &K) -> Option<usize>,
        mut healthy: impl FnMut(&mut S) -> bool,
    ) -> Option<S> {
        loop {
            let mut entry = self.edit(|entries| Some(entries.remove(pick(entries, key)?)))?;
            if healthy(&mut entry.socket) && entry.since.elapsed() < self.age {
                return Some(entry.socket);
            }
        }
    }
}

fn coldest(entries: &[Entry<Key, Socket>], key: &Key) -> Option<usize> {
    let matching = entries.iter().enumerate().filter(|(_, e)| &e.key == key);
    Some(matching.min_by_key(|(_, e)| e.socket.received)?.0)
}

impl Store {
    pub fn put(&self, key: Key, socket: Socket) {
        let priority = u64::from(socket.received >= 256 << 10);
        self.insert(key, socket, priority);
    }

    pub fn take(&self, key: &Key) -> Option<Socket> {
        let healthy = |s: &mut Socket| s.transport.is_open();
        match CHOICE.with_borrow(Clone::clone) {
            Choice::Best => self.checkout(key, healthy),
            Choice::Coldest => self.checkout_by(key, coldest, healthy),
            Choice::Ahead(spare) => {
                let pick = |idle: &[_], key: &_| self.ahead(idle, key, &spare);
                self.checkout_by(key, pick, healthy)
            }
        }
    }

    /// HTTP-D117. None opens a new connection.
    fn ahead(
        &self,
        entries: &[Entry<Key, Socket>],
        key: &Key,
        spare: &SpareConnections,
    ) -> Option<usize> {
        let idle = entries.iter().filter(|e| &e.key == key).count();
        // With room for just one it is for whoever comes first.
        let room = self.per_host.min(self.total);
        let kept = crate::spare::COUNT.min(room.saturating_sub(1));
        if (1..=kept).contains(&idle) && spare.open_another() {
            return None;
        }
        // One that rests for long would be closed here or at the server.
        let oldest = entries.iter().position(|e| &e.key == key)?;
        if entries[oldest].since.elapsed() >= self.age / 3 {
            return Some(oldest);
        }
        best(entries, key)
    }
}

#[cfg(test)]
mod tests;
