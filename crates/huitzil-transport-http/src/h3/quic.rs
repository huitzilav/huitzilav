// SPDX-License-Identifier: MPL-2.0
//! Transport trait implementations (`h3::quic`) over `quinn_proto::Connection`.
use super::frames::{Frames, Goodbye};
use ::h3::error::Code;
use ::h3::quic::{
    self, BidiStream, ConnectionErrorIncoming, OpenStreams, RecvStream, SendStream, StreamId,
    WriteBuf,
};
use bytes::{Buf, Bytes};
use quinn_proto::{
    Connection, ConnectionError, Dir, Event, FinishError, ReadError, StreamEvent,
    StreamId as QStreamId, VarInt, WriteError,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::task::{Context, Poll};
use std::time::Instant;

pub(super) struct QuicInner {
    pub conn: Connection,
    pub lost: Option<ConnectionErrorIncoming>,
    pub remote_uni: VecDeque<QStreamId>,
    pub remote_bidi: VecDeque<QStreamId>,
    /// The server says that it won't handle requests from this stream on.
    pub goaway: Option<u64>,
}

impl QuicInner {
    pub fn new(conn: Connection) -> Self {
        Self {
            conn,
            lost: None,
            remote_uni: VecDeque::new(),
            remote_bidi: VecDeque::new(),
            goaway: None,
        }
    }

    /// Takes what the connection has to tell.
    pub fn poll_events(&mut self) {
        while let Some(event) = self.conn.poll() {
            match event {
                Event::Stream(StreamEvent::Opened { dir }) => self.drain_opened(dir),
                Event::ConnectionLost { reason } => self.lost = Some(map_conn_error(reason)),
                _ => {}
            }
        }
    }

    pub fn drain_opened(&mut self, dir: Dir) {
        let queue = match dir {
            Dir::Uni => &mut self.remote_uni,
            Dir::Bi => &mut self.remote_bidi,
        };
        while let Some(id) = self.conn.streams().accept(dir) {
            queue.push_back(id);
        }
    }

    pub fn cancel_stream(&mut self, id: QStreamId, code: u64) {
        let code = VarInt::try_from(code).unwrap_or(VarInt::MAX);
        let _ = self.conn.recv_stream(id).stop(code);
        let _ = self.conn.send_stream(id).reset(code);
    }

    fn conn_err(&self) -> quic::StreamErrorIncoming {
        let connection_error = self
            .lost
            .clone()
            .unwrap_or_else(|| ConnectionErrorIncoming::InternalError("closed".into()));
        quic::StreamErrorIncoming::ConnectionErrorIncoming { connection_error }
    }
}

fn map_conn_error(reason: ConnectionError) -> ConnectionErrorIncoming {
    match reason {
        ConnectionError::ApplicationClosed(c) => ConnectionErrorIncoming::ApplicationClose {
            error_code: c.error_code.into_inner(),
        },
        ConnectionError::ConnectionClosed(c) => ConnectionErrorIncoming::ConnectionClosed {
            error_code: u64::from(c.error_code),
        },
        ConnectionError::TransportError(e) => ConnectionErrorIncoming::ConnectionClosed {
            error_code: u64::from(e.code),
        },
        ConnectionError::TimedOut => ConnectionErrorIncoming::Timeout,
        other => ConnectionErrorIncoming::InternalError(other.to_string()),
    }
}

fn to_h3_id(id: QStreamId) -> StreamId {
    StreamId::try_from(u64::from(id)).expect("valid QUIC stream id")
}

#[derive(Clone)]
pub(super) struct QuicConn(pub Rc<RefCell<QuicInner>>);

#[derive(Clone)]
pub(super) struct QuicOpenStreams(pub Rc<RefCell<QuicInner>>);

pub(super) struct QuicSendStream {
    inner: Rc<RefCell<QuicInner>>,
    id: QStreamId,
    pending: Bytes,
    finished: bool,
}

pub(super) struct QuicRecvStream {
    inner: Rc<RefCell<QuicInner>>,
    id: QStreamId,
    /// Taken from the connection together.
    ready: VecDeque<Bytes>,
    eof: bool,
    pass: Pass,
}

/// So much is taken from the connection before `h3` gets it. The server may send as much again
/// then, even if the sink has no more room (HTTP-D108).
const TOGETHER: usize = 64 << 10;

/// What `h3` 0.0.9 needs help with.
enum Pass {
    Answer(Frames),
    Server(Goodbye),
}

pub(super) struct QuicBidiStream {
    send: QuicSendStream,
    recv: QuicRecvStream,
}

impl QuicSendStream {
    fn new(inner: Rc<RefCell<QuicInner>>, id: QStreamId) -> Self {
        Self {
            inner,
            id,
            pending: Bytes::new(),
            finished: false,
        }
    }

    fn flush_pending(&mut self) -> Poll<Result<(), quic::StreamErrorIncoming>> {
        let mut inner = self.inner.borrow_mut();
        while self.pending.has_remaining() {
            match inner.conn.send_stream(self.id).write(self.pending.chunk()) {
                Ok(n) => self.pending.advance(n),
                Err(WriteError::Blocked) => return Poll::Pending,
                Err(WriteError::Stopped(code)) => {
                    return Poll::Ready(Err(quic::StreamErrorIncoming::StreamTerminated {
                        error_code: code.into_inner(),
                    }));
                }
                Err(WriteError::ClosedStream) => return Poll::Ready(Err(inner.conn_err())),
            }
        }
        if inner.lost.is_some() {
            return Poll::Ready(Err(inner.conn_err()));
        }
        Poll::Ready(Ok(()))
    }
}

impl QuicRecvStream {
    fn new(inner: Rc<RefCell<QuicInner>>, id: QStreamId, pass: Pass) -> Self {
        Self {
            inner,
            id,
            ready: VecDeque::new(),
            eof: false,
            pass,
        }
    }
}

impl QuicBidiStream {
    fn new(inner: Rc<RefCell<QuicInner>>, id: QStreamId) -> Self {
        Self {
            send: QuicSendStream::new(inner.clone(), id),
            recv: QuicRecvStream::new(inner, id, Pass::Answer(Frames::default())),
        }
    }
}

impl OpenStreams<Bytes> for QuicOpenStreams {
    type BidiStream = QuicBidiStream;
    type SendStream = QuicSendStream;

    fn poll_open_bidi(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, quic::StreamErrorIncoming>> {
        let mut inner = self.0.borrow_mut();
        if inner.lost.is_some() {
            return Poll::Ready(Err(inner.conn_err()));
        }
        match inner.conn.streams().open(Dir::Bi) {
            Some(id) => Poll::Ready(Ok(QuicBidiStream::new(self.0.clone(), id))),
            None => Poll::Pending,
        }
    }

    fn poll_open_send(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, quic::StreamErrorIncoming>> {
        let mut inner = self.0.borrow_mut();
        if inner.lost.is_some() {
            return Poll::Ready(Err(inner.conn_err()));
        }
        match inner.conn.streams().open(Dir::Uni) {
            Some(id) => Poll::Ready(Ok(QuicSendStream::new(self.0.clone(), id))),
            None => Poll::Pending,
        }
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        let code = VarInt::try_from(code.value()).unwrap_or(VarInt::MAX);
        self.0
            .borrow_mut()
            .conn
            .close(Instant::now(), code, Bytes::copy_from_slice(reason));
    }
}

impl OpenStreams<Bytes> for QuicConn {
    type BidiStream = QuicBidiStream;
    type SendStream = QuicSendStream;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, quic::StreamErrorIncoming>> {
        QuicOpenStreams(self.0.clone()).poll_open_bidi(cx)
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, quic::StreamErrorIncoming>> {
        QuicOpenStreams(self.0.clone()).poll_open_send(cx)
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        QuicOpenStreams(self.0.clone()).close(code, reason);
    }
}

impl quic::Connection<Bytes> for QuicConn {
    type RecvStream = QuicRecvStream;
    type OpenStreams = QuicOpenStreams;

    fn poll_accept_recv(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        let mut inner = self.0.borrow_mut();
        if let Some(id) = inner.remote_uni.pop_front() {
            let pass = Pass::Server(Goodbye::default());
            return Poll::Ready(Ok(QuicRecvStream::new(self.0.clone(), id, pass)));
        }
        if let Some(err) = inner.lost.clone() {
            return Poll::Ready(Err(err));
        }
        Poll::Pending
    }

    fn poll_accept_bidi(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        let mut inner = self.0.borrow_mut();
        if let Some(id) = inner.remote_bidi.pop_front() {
            return Poll::Ready(Ok(QuicBidiStream::new(self.0.clone(), id)));
        }
        if let Some(err) = inner.lost.clone() {
            return Poll::Ready(Err(err));
        }
        Poll::Pending
    }

    fn opener(&self) -> Self::OpenStreams {
        QuicOpenStreams(self.0.clone())
    }
}

impl SendStream<Bytes> for QuicSendStream {
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), quic::StreamErrorIncoming>> {
        self.flush_pending()
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(
        &mut self,
        data: T,
    ) -> Result<(), quic::StreamErrorIncoming> {
        let mut buf = data.into();
        let mut inner = self.inner.borrow_mut();
        while buf.has_remaining() {
            match inner.conn.send_stream(self.id).write(buf.chunk()) {
                Ok(n) => buf.advance(n),
                Err(WriteError::Blocked) => {
                    let rest = buf.copy_to_bytes(buf.remaining());
                    if self.pending.is_empty() {
                        self.pending = rest;
                    } else {
                        let mut merged = Vec::with_capacity(self.pending.len() + rest.len());
                        merged.extend_from_slice(&self.pending);
                        merged.extend_from_slice(&rest);
                        self.pending = Bytes::from(merged);
                    }
                    return Ok(());
                }
                Err(WriteError::Stopped(code)) => {
                    return Err(quic::StreamErrorIncoming::StreamTerminated {
                        error_code: code.into_inner(),
                    });
                }
                Err(WriteError::ClosedStream) => return Err(inner.conn_err()),
            }
        }
        Ok(())
    }

    fn poll_finish(&mut self, _: &mut Context<'_>) -> Poll<Result<(), quic::StreamErrorIncoming>> {
        if self.finished {
            return Poll::Ready(Ok(()));
        }
        if self.flush_pending().is_pending() {
            return Poll::Pending;
        }
        let mut inner = self.inner.borrow_mut();
        match inner.conn.send_stream(self.id).finish() {
            Ok(()) => {
                self.finished = true;
                Poll::Ready(Ok(()))
            }
            Err(FinishError::Stopped(code)) => {
                Poll::Ready(Err(quic::StreamErrorIncoming::StreamTerminated {
                    error_code: code.into_inner(),
                }))
            }
            Err(FinishError::ClosedStream) => {
                self.finished = true;
                Poll::Ready(Ok(()))
            }
        }
    }

    fn reset(&mut self, reset_code: u64) {
        let code = VarInt::try_from(reset_code).unwrap_or(VarInt::MAX);
        let _ = self
            .inner
            .borrow_mut()
            .conn
            .send_stream(self.id)
            .reset(code);
    }

    fn send_id(&self) -> StreamId {
        to_h3_id(self.id)
    }
}

impl RecvStream for QuicRecvStream {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        _: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, quic::StreamErrorIncoming>> {
        if let Some(data) = self.ready.pop_front() {
            return Poll::Ready(Ok(Some(data)));
        }
        if self.eof {
            return Poll::Ready(Ok(None));
        }
        let mut inner = self.inner.borrow_mut();
        let mut stream = inner.conn.recv_stream(self.id);
        let Ok(mut chunks) = stream.read(true) else {
            if inner.lost.is_some() {
                return Poll::Ready(Err(inner.conn_err()));
            }
            self.eof = true;
            return Poll::Ready(Ok(None));
        };
        let mut goaway = None;
        let mut taken = 0;
        let state = loop {
            if taken >= TOGETHER && !self.ready.is_empty() {
                break Err(ReadError::Blocked);
            }
            match chunks.next(usize::MAX) {
                Ok(Some(mut chunk)) => {
                    taken += chunk.bytes.len();
                    match &mut self.pass {
                        Pass::Answer(frames) => frames.pass(chunk.bytes, &mut self.ready),
                        Pass::Server(goodbye) => {
                            goaway = goodbye.pass(&mut chunk.bytes).or(goaway);
                            self.ready.push_back(chunk.bytes);
                        }
                    }
                }
                other => break other,
            }
        };
        let _ = chunks.finalize();
        inner.goaway = goaway.or(inner.goaway);
        match state {
            Err(ReadError::Reset(code)) => {
                return Poll::Ready(Err(quic::StreamErrorIncoming::StreamTerminated {
                    error_code: code.into_inner(),
                }));
            }
            Err(ReadError::Blocked) if self.ready.is_empty() => return Poll::Pending,
            Err(ReadError::Blocked) => {}
            Ok(_) => {
                self.eof = true;
                if let Pass::Answer(frames) = &mut self.pass {
                    frames.end(&mut self.ready);
                }
            }
        }
        Poll::Ready(Ok(self.ready.pop_front()))
    }

    fn stop_sending(&mut self, error_code: u64) {
        let code = VarInt::try_from(error_code).unwrap_or(VarInt::MAX);
        let _ = self.inner.borrow_mut().conn.recv_stream(self.id).stop(code);
    }

    fn recv_id(&self) -> StreamId {
        to_h3_id(self.id)
    }
}

impl SendStream<Bytes> for QuicBidiStream {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), quic::StreamErrorIncoming>> {
        self.send.poll_ready(cx)
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(
        &mut self,
        data: T,
    ) -> Result<(), quic::StreamErrorIncoming> {
        self.send.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), quic::StreamErrorIncoming>> {
        self.send.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.send.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.send.send_id()
    }
}

impl RecvStream for QuicBidiStream {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, quic::StreamErrorIncoming>> {
        self.recv.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.recv.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.recv.recv_id()
    }
}

impl BidiStream<Bytes> for QuicBidiStream {
    type SendStream = QuicSendStream;
    type RecvStream = QuicRecvStream;

    fn split(self) -> (Self::SendStream, Self::RecvStream) {
        (self.send, self.recv)
    }
}
