// SPDX-License-Identifier: MPL-2.0
//! Only the receiving thread blocks on reads. TLS belongs to the driver.
use super::pieces::Pieces;
use crate::gather::Need;
use crate::tls_record::{Quiet, Records};
use bytes::{Buf, Bytes};
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::pin::Pin;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Everything the connection carries, also answers that nobody wants any more.
#[derive(Default)]
pub(super) struct Meter {
    pub received: Arc<AtomicU64>,
    /// The longest pause before one of the records taken since the driver last looked, in µs.
    pub silence: AtomicU64,
    /// The same since `Session::watch`.
    pub gap: AtomicU64,
    /// Nobody needs what comes next soon.
    pub calm: AtomicBool,
}
impl Meter {
    /// Not known here is whether a read waits, only that none does while it is calm.
    pub fn need(&self) -> Need {
        if self.calm.load(Relaxed) {
            Need::Later
        } else {
            Need::Waited
        }
    }
}
pub(super) struct Wire {
    tcp: TcpStream,
    tls: rustls::Connection,
    chunks: Receiver<(Instant, Bytes)>,
    left: Bytes,
    pieces: Pieces,
    closed: bool,
    last: Instant,
    meter: Arc<Meter>,
}

impl Wire {
    // The caller polls on this same thread, with a waker that unparks it.
    pub fn new(
        tcp: TcpStream,
        mut tls: rustls::Connection,
        meter: Arc<Meter>,
        rtt: Duration,
    ) -> io::Result<Self> {
        tcp.set_read_timeout(None)?;
        let mut input = tcp.try_clone()?;
        let driver = thread::current();
        // Bound ciphertext even when a callback or write stalls.
        let (tx, chunks) = mpsc::sync_channel(8);
        let needed = meter.clone();
        thread::Builder::new()
            .name("hz-h2-read".into())
            .spawn(move || {
                let mut waiting = Records::new(rtt);
                while let Ok(records) = next(&mut waiting, &mut input, &needed) {
                    if tx.send((Instant::now(), records)).is_err() {
                        return;
                    }
                    driver.unpark();
                }
                drop(tx);
                driver.unpark();
            })?;
        // The end of the handshake can bring the first frames.
        let state = tls.process_new_packets().map_err(io::Error::other)?;
        Ok(Self {
            tcp,
            tls,
            chunks,
            left: Bytes::new(),
            pieces: Pieces::new(state.plaintext_bytes_to_read()),
            closed: state.peer_has_closed(),
            last: Instant::now(),
            meter,
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        while self.tls.wants_write() {
            if self.tls.write_tls(&mut Quiet(&self.tcp))? == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
        }
        Ok(())
    }
}
/// All complete records that have arrived, at least one.
fn next(waiting: &mut Records, input: &mut TcpStream, needed: &Meter) -> io::Result<Bytes> {
    loop {
        let records = Bytes::copy_from_slice(waiting.ready()?);
        if !records.is_empty() {
            waiting.taken(records.len());
            return Ok(records);
        }
        waiting.fill(needed.need(), |out| input.read(out))?;
    }
}
impl Drop for Wire {
    fn drop(&mut self) {
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
}
impl AsyncRead for Wire {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            let before = out.filled().len();
            this.pieces.read(&mut this.tls.reader(), out)?;
            if out.filled().len() > before || this.closed {
                return Poll::Ready(Ok(()));
            }
            if this.left.is_empty() {
                this.left = match this.chunks.try_recv() {
                    Ok((at, chunk)) => {
                        let pause = at.saturating_duration_since(this.last);
                        if this.meter.need() != Need::Later {
                            this.pieces.paused(pause);
                        }
                        let pause = pause.as_micros() as u64;
                        this.meter.silence.fetch_max(pause, Relaxed);
                        this.meter.gap.fetch_max(pause, Relaxed);
                        this.meter.received.fetch_add(chunk.len() as u64, Relaxed);
                        this.last = at;
                        chunk
                    }
                    Err(TryRecvError::Empty) => return Poll::Pending,
                    Err(TryRecvError::Disconnected) => return Poll::Ready(Ok(())),
                };
            }
            let n = this.tls.read_tls(&mut &this.left[..])?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            this.left.advance(n);
            let state = this.tls.process_new_packets().map_err(io::Error::other)?;
            this.pieces.ready = state.plaintext_bytes_to_read();
            this.closed = state.peer_has_closed();
            this.flush()?;
        }
    }
}
impl AsyncWrite for Wire {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let n = self.tls.writer().write(buf)?;
        self.flush()?;
        Poll::Ready(Ok(n))
    }
    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.flush())
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(self.tcp.shutdown(Shutdown::Both))
    }
}
