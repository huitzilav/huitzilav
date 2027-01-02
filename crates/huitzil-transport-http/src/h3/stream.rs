// SPDX-License-Identifier: MPL-2.0
//! One request and its answer.
use super::Pending;
use super::quic::{QuicBidiStream, QuicInner, QuicOpenStreams};
use crate::h2::{Sink, StreamError};
use ::h3::client::{RequestStream, SendRequest};
use ::h3::error::{Code, ConnectionError as H3ConnError, LocalError, StreamError as H3StreamError};
use ::h3::quic::ConnectionErrorIncoming;
use bytes::{Buf, Bytes};
use quinn_proto::{StreamId as QStreamId, VarInt};
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

pub(super) fn map_h3_conn_err(e: &H3ConnError) -> StreamError {
    match e {
        H3ConnError::Remote(ConnectionErrorIncoming::ApplicationClose { error_code })
            if *error_code == Code::H3_VERSION_FALLBACK.value() =>
        {
            StreamError::RequireHttp1
        }
        H3ConnError::Local {
            error: LocalError::Closing { .. },
        } => StreamError::GoAway,
        _ => StreamError::Lost,
    }
}

fn map_h3_stream_err(e: H3StreamError) -> StreamError {
    match e {
        H3StreamError::RemoteTerminate { code } | H3StreamError::StreamError { code, .. } => {
            if code == Code::H3_REQUEST_REJECTED {
                StreamError::Refused
            } else if code == Code::H3_VERSION_FALLBACK {
                StreamError::RequireHttp1
            } else {
                StreamError::Reset
            }
        }
        H3StreamError::RemoteClosing => StreamError::GoAway,
        H3StreamError::HeaderTooBig { .. } => StreamError::Reset,
        H3StreamError::ConnectionError(ce) => map_h3_conn_err(&ce),
        _ => StreamError::Lost,
    }
}

/// So much of an answer that the reader waits for is passed on without delay.
const FRESH: usize = 256 << 10;

type H3Stream = RequestStream<QuicBidiStream, Bytes>;
type SendFut = Pin<Box<dyn Future<Output = Result<H3Stream, H3StreamError>>>>;
type HeadFut = Pin<Box<dyn Future<Output = Result<(http::Response<()>, H3Stream), H3StreamError>>>>;

enum StreamState {
    Sending(SendFut),
    Head(HeadFut),
    Body(Box<H3Stream>),
}

pub(super) struct ActiveStream {
    pub id: usize,
    /// None while there is no stream for it yet.
    quic_id: Rc<Cell<Option<QStreamId>>>,
    state: StreamState,
    /// RFC 9218: the reader waits for this one.
    urgent: bool,
    brought: usize,
    pub sink: Box<dyn Sink>,
}

impl ActiveStream {
    pub fn start(p: Pending, mut tx: SendRequest<QuicOpenStreams, Bytes>) -> Self {
        let Pending {
            id,
            request,
            body,
            sink,
        } = p;
        let urgent = request
            .headers()
            .get("priority")
            .is_some_and(|p| p == "u=1");
        let quic_id = Rc::new(Cell::new(None));
        let opened = quic_id.clone();
        let fut = Box::pin(async move {
            let mut stream = tx.send_request(request).await?;
            let number = VarInt::try_from(stream.id().into_inner());
            opened.set(Some(number.unwrap_or(VarInt::MAX).into()));
            if let Some(body) = body {
                stream.send_data(body).await?;
            }
            stream.finish().await?;
            Ok(stream)
        });
        Self {
            id,
            quic_id,
            state: StreamState::Sending(fut),
            urgent,
            brought: 0,
            sink,
        }
    }

    pub fn poll(
        &mut self,
        cx: &mut Context<'_>,
        silence: Duration,
    ) -> Poll<Result<bool, StreamError>> {
        loop {
            match &mut self.state {
                StreamState::Sending(fut) => {
                    let mut stream = ready!(fut.as_mut().poll(cx)).map_err(map_h3_stream_err)?;
                    let head = Box::pin(async move {
                        let mut resp = stream.recv_response().await?;
                        // Hints that come before the answer.
                        while resp.status().is_informational() {
                            resp = stream.recv_response().await?;
                        }
                        Ok((resp, stream))
                    });
                    self.state = StreamState::Head(head);
                }
                StreamState::Head(fut) => {
                    let (resp, stream) =
                        ready!(fut.as_mut().poll(cx)).map_err(map_h3_stream_err)?;
                    let (parts, ()) = resp.into_parts();
                    if parts.headers.len() > 128 {
                        return Poll::Ready(Err(StreamError::Reset));
                    }
                    if !self.sink.head(parts.status, parts.headers, silence) {
                        return Poll::Ready(Ok(false));
                    }
                    self.state = StreamState::Body(Box::new(stream));
                }
                StreamState::Body(stream) => {
                    loop {
                        if !self.sink.room() {
                            return Poll::Pending;
                        }
                        let data = ready!(stream.poll_recv_data(cx)).map_err(map_h3_stream_err)?;
                        let Some(mut buf) = data else {
                            break;
                        };
                        let data = buf.copy_to_bytes(buf.remaining());
                        self.brought += data.len();
                        if !self.sink.data(data) {
                            return Poll::Ready(Ok(false));
                        }
                    }
                    ready!(stream.poll_recv_trailers(cx)).map_err(map_h3_stream_err)?;
                    return Poll::Ready(Ok(true));
                }
            }
        }
    }

    /// Whether its answer waits for its sink, and not for the server.
    pub fn full(&mut self) -> bool {
        matches!(self.state, StreamState::Body(_)) && !self.sink.room()
    }

    /// The reader waits for what comes next, so nothing should hold it up.
    pub fn eager(&self) -> bool {
        self.urgent && self.brought < FRESH
    }

    /// Whether the answer goes on. Tells its sink about the end otherwise.
    pub fn goes_on(
        &mut self,
        state: Poll<Result<bool, StreamError>>,
        inner: &Rc<RefCell<QuicInner>>,
    ) -> bool {
        let Poll::Ready(result) = state else {
            return true;
        };
        if result != Ok(true) {
            // What still comes would fill the connection's window.
            self.cancel(inner);
        }
        if result != Ok(false) {
            self.sink.end(result.map(|_| ()));
        }
        false
    }

    /// Whether the server won't answer it after a GOAWAY with this number.
    pub fn left_out(&self, goaway: u64) -> bool {
        !matches!(self.state, StreamState::Body(_))
            && (self.quic_id.get()).is_none_or(|id| u64::from(id) >= goaway)
    }

    pub fn cancel(&self, inner: &Rc<RefCell<QuicInner>>) {
        if let Some(qid) = self.quic_id.get() {
            inner
                .borrow_mut()
                .cancel_stream(qid, Code::H3_REQUEST_CANCELLED.value());
        }
    }
}
