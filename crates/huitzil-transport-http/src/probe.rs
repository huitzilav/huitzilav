// SPDX-License-Identifier: MPL-2.0
//! HTTP-D46. ureq's synchronous call returns only after the response headers.
//! Observe its transition to waiting for headers, including on pooled sockets,
//! so DNS, proxy negotiation and TLS for the probe always get a head start.
use crate::idle::{Key, Socket, Store};
use std::cell::{Cell, RefCell};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

use std::sync::mpsc::Sender;
thread_local! {
    static STOP: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    static ON_SENT: Cell<Option<Sender<()>>> = const { Cell::new(None) };
}

// HTTP-D59. Only a dedicated stream or cache worker sets this flag.
pub(crate) fn watch_stop(flag: Arc<AtomicBool>) {
    STOP.set(Some(flag));
}

// The hook belongs to this synchronous call, never to the shared connection.
// Restore any outer hook on errors and unwinding, too.
pub(crate) struct Guard(Option<Sender<()>>);

pub(crate) fn on_sent(start: Sender<()>) -> Guard {
    Guard(ON_SENT.replace(Some(start)))
}

impl Drop for Guard {
    fn drop(&mut self) {
        ON_SENT.set(self.0.take());
    }
}

pub(crate) struct ProbeConnector {
    dial: DefaultConnector,
    network: Arc<crate::Network>,
    idle: Arc<Store>,
    proxy: bool,
}

impl ProbeConnector {
    pub fn new(network: Arc<crate::Network>, proxy: bool) -> Self {
        Self {
            dial: DefaultConnector::default(),
            idle: Arc::new(Store::new(&network.config)),
            network,
            proxy,
        }
    }
}

impl std::fmt::Debug for ProbeConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeConnector")
    }
}

impl Connector for ProbeConnector {
    type Out = Box<dyn Transport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        // CONNECT recursively dials the proxy with its proxy setting cleared.
        // Pool only the finished tunnel, never its inner socket.
        if self.proxy && details.config.proxy().is_none() {
            return self.dial.connect(details, chained);
        }
        let Some(key) = Key::from_details(details) else {
            return self.dial.connect(details, chained);
        };
        let idle = self.idle.take(&key);
        crate::turn::chosen();
        let socket = if let Some(socket) = idle {
            socket
        } else {
            let transport = if self.proxy {
                let Some(t) = self.dial.connect(details, chained)? else {
                    return Ok(None);
                };
                t
            } else {
                crate::own::direct(&self.network, details)?
            };
            Socket {
                transport,
                received: 0,
            }
        };
        Ok(Some(Box::new(ProbeTransport::new(&self.idle, key, socket))))
    }
}

pub(crate) struct ProbeTransport {
    idle: std::sync::Weak<Store>,
    active: Option<(Key, Socket)>,
    clean: bool,
    #[cfg(any(debug_assertions, feature = "outage"))]
    outage: Option<crate::outage::Request>,
}

impl std::fmt::Debug for ProbeTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProbeTransport")
    }
}

impl Drop for ProbeTransport {
    fn drop(&mut self) {
        // HTTP-D61. ureq 3.6 probes a fully consumed response immediately before
        // dropping it with a zero-sized pool. Without that probe, always close.
        if self.clean
            && let Some(store) = self.idle.upgrade()
            && let Some((key, socket)) = self.active.take()
        {
            store.put(key, socket);
        }
    }
}

impl ProbeTransport {
    pub(crate) fn new(store: &Arc<Store>, key: Key, socket: Socket) -> Self {
        Self {
            idle: Arc::downgrade(store),
            active: Some((key, socket)),
            clean: false,
            #[cfg(any(debug_assertions, feature = "outage"))]
            outage: None,
        }
    }

    fn socket(&mut self) -> &mut Socket {
        let Some((_, s)) = &mut self.active else {
            unreachable!("only Drop takes the socket")
        };
        s
    }

    fn wait(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        let s = self.socket();
        let before = s.transport.buffers().input().len();
        let result = s.transport.await_input(timeout);
        let n = s.transport.buffers().input().len().saturating_sub(before);
        s.received = s.received.saturating_add(n as u64);
        result
    }
}

impl Transport for ProbeTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.socket().transport.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.clean = false;
        #[cfg(any(debug_assertions, feature = "outage"))]
        {
            self.outage = crate::outage::Request::current();
            if let Some(request) = &self.outage {
                request.check()?;
            }
        }
        self.socket().transport.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, mut timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.clean = false;
        if timeout.reason == ureq::Timeout::RecvResponse
            && let Some(start) = ON_SENT.take()
        {
            let _ = start.send(());
        }
        let stop = STOP.with_borrow(Clone::clone);
        #[cfg(any(debug_assertions, feature = "outage"))]
        let outage = self.outage.is_some();
        #[cfg(not(any(debug_assertions, feature = "outage")))]
        let outage = false;
        if stop.is_none() && !outage {
            return self.wait(timeout);
        }
        // HTTP-D57/D59. Poll without shortening the configured read deadline.
        #[cfg(any(debug_assertions, feature = "outage"))]
        let outage = self.outage.clone();
        let check = || {
            #[cfg(any(debug_assertions, feature = "outage"))]
            if let Some(request) = &outage {
                request.check()?;
            }
            if stop
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
            {
                return Err(ureq::Error::ConnectionFailed);
            }
            Ok(())
        };
        let start = Instant::now();
        let limit = timeout.after;
        timeout.after = limit.min(Duration::from_millis(25).into());
        loop {
            check()?;
            let result = self.wait(timeout);
            check()?;
            if !matches!(result, Err(ureq::Error::Timeout(_))) || limit <= start.elapsed().into() {
                return result;
            }
        }
    }

    fn is_open(&mut self) -> bool {
        let s = self.socket();
        self.clean = s.transport.buffers().input().is_empty() && s.transport.is_open();
        self.clean
    }
    fn is_tls(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|(_, s)| s.transport.is_tls())
    }
}
