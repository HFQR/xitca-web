//! websocket request/response handling.

pub use http_ws::{CloseCode, CloseReason, Item, Message, OpCode};

use core::{
    future::poll_fn,
    pin::Pin,
    task::{Context, Poll, ready},
};

#[cfg(feature = "http1")]
use std::{
    io::{self, Write},
    sync::{Arc, Mutex},
};

use futures_core::stream::Stream;
use futures_sink::Sink;
use http_ws::{Codec, HandshakeError};

#[cfg(any(feature = "http1", feature = "http2"))]
use http_ws::ProtocolError;
#[cfg(feature = "http1")]
use xitca_io::io::{AsyncIo, Interest};

#[cfg(any(feature = "http1", feature = "http2"))]
use super::body::ResponseBody;
#[cfg(feature = "http2")]
use super::bytes::Bytes;
#[cfg(feature = "http1")]
use super::{bytes::Buf, connection::ConnectionExclusive};
use super::{
    bytes::BytesMut,
    error::{Error, ErrorResponse},
    http::{StatusCode, Version, header::SEC_WEBSOCKET_KEY},
    request::RequestBuilder,
    tunnel::{Tunnel, TunnelSink, TunnelStream},
};

const DEFAULT_WRITE_BUF_LIMIT: usize = 64 * 1024;

/// new type of [RequestBuilder] with extended functionality for websocket handling.
///
/// [RequestBuilder]: crate::RequestBuilder
pub type WsRequest<'a> = RequestBuilder<'a, marker::WebSocket>;

mod marker {
    pub struct WebSocket;
}

#[derive(Clone, Copy)]
struct WsConfig {
    codec: Codec,
    write_buf_limit: usize,
}

impl Default for WsConfig {
    fn default() -> Self {
        Self {
            codec: Codec::new().client_mode(),
            write_buf_limit: DEFAULT_WRITE_BUF_LIMIT,
        }
    }
}

/// A unified websocket that can be used as both sender/receiver.
///
/// * This type can not handle concurrent message which means send always block receive and vice versa.
pub type WebSocket = Tunnel<WebSocketTunnel>;

/// sender part of websocket connection.
/// [Sink] trait is used to asynchronously send message.
pub type WebSocketSink<'a> = TunnelSink<'a, WebSocketTunnel>;

/// receiver part of websocket connection.
/// [Stream] trait is used to asynchronously receive message.
pub type WebSocketReader<'a> = TunnelStream<'a, WebSocketTunnel>;

impl WsRequest<'_> {
    fn config_mut(&mut self) -> &mut WsConfig {
        self.req.extensions_mut().get_or_insert_with(WsConfig::default)
    }

    /// Set max message size. Default to 64kB.
    pub fn max_size(mut self, size: usize) -> Self {
        let cfg = self.config_mut();
        cfg.codec = cfg.codec.set_max_size(size);
        self
    }

    /// Enable UTF-8 validation on decoded unfragmented text frames. Disabled by default.
    pub fn validate_utf8(mut self, enabled: bool) -> Self {
        let cfg = self.config_mut();
        cfg.codec = cfg.codec.set_validate_utf8(enabled);
        self
    }

    /// Set write buffer backpressure limit in bytes. Default to 64kB.
    pub fn write_buf_limit(mut self, limit: usize) -> Self {
        self.config_mut().write_buf_limit = limit;
        self
    }

    /// Send the request and wait for response asynchronously.
    #[allow(unreachable_code, unused_variables)]
    pub async fn send(mut self) -> Result<WebSocket, Error> {
        let cfg = self.req.extensions_mut().remove::<WsConfig>().unwrap_or_default();

        http_ws::client_request_extend(&mut self.req);

        let ws_key = (self.req.version() == Version::HTTP_11)
            .then(|| self.req.headers().get(SEC_WEBSOCKET_KEY).cloned())
            .flatten();

        let mut res = self._send().await?;

        let status = res.status();
        let expect_status = match res.version() {
            Version::HTTP_11 if status != StatusCode::SWITCHING_PROTOCOLS => Some(StatusCode::SWITCHING_PROTOCOLS),
            Version::HTTP_2 if status != StatusCode::OK => Some(StatusCode::OK),
            _ => None,
        };

        if let Some(expect_status) = expect_status {
            return Err(Error::from(ErrorResponse {
                expect_status,
                res: res.res.map(|_| ()),
                description: "websocket connection can't be established",
            }));
        }

        if res.version() == Version::HTTP_11 {
            ws_key
                .as_ref()
                .ok_or(HandshakeError::NoWebsocketUpgrade)
                .and_then(|key| http_ws::verify_client_handshake(key.as_bytes(), res.headers()))
                .inspect_err(|_| res.res.body_mut().destroy_on_drop())?;
        }

        let (transport, read_buf): (WsTransport, BytesMut) = match res.res.into_body() {
            #[cfg(feature = "http1")]
            ResponseBody::H1(body) => {
                let (lease, read_buf) = body.into_parts();
                (WsTransport::H1(lease.take()), read_buf)
            }
            #[cfg(feature = "http2")]
            ResponseBody::H2(body) => (WsTransport::H2(body), BytesMut::new()),
            _ => unimplemented!("websocket can only be enabled when http1 or http2 feature is also enabled"),
        };

        Ok(WebSocket::new(WebSocketTunnel {
            send: WsSend {
                codec: cfg.codec,
                buf: BytesMut::new(),
                write_buf_limit: cfg.write_buf_limit,
            },
            recv: WsRecv {
                codec: cfg.codec,
                buf: read_buf,
            },
            transport,
        }))
    }
}

impl WebSocket {
    /// Set max message size. Default to 64kB.
    pub fn max_size(mut self, size: usize) -> Self {
        let inner = self.inner.get_mut().unwrap();
        inner.send.codec = inner.send.codec.set_max_size(size);
        inner.recv.codec = inner.recv.codec.set_max_size(size);
        self
    }

    /// Enable UTF-8 validation on decoded unfragmented text frames. Disabled by default.
    pub fn validate_utf8(mut self, enabled: bool) -> Self {
        let inner = self.inner.get_mut().unwrap();
        inner.recv.codec = inner.recv.codec.set_validate_utf8(enabled);
        self
    }

    /// Set write buffer backpressure limit in bytes. Default to 64kB.
    pub fn write_buf_limit(mut self, limit: usize) -> Self {
        self.inner.get_mut().unwrap().send.write_buf_limit = limit;
        self
    }

    /// Split into owned `'static` sink and reader halves for concurrent full-duplex use.
    #[allow(unreachable_code, unused_variables)]
    pub fn into_split(self) -> (OwnedWebSocketSink, OwnedWebSocketReader) {
        let WebSocketTunnel { send, recv, transport } = self.into_inner();
        let (write, read) = match transport {
            #[cfg(feature = "http1")]
            WsTransport::H1(conn) => {
                let conn = Arc::new(Mutex::new(conn));
                (OwnedWriteTransport::H1(conn.clone()), OwnedReadTransport::H1(conn))
            }
            #[cfg(feature = "http2")]
            WsTransport::H2(body) => {
                let (tx, rx) = body.into_split();
                (OwnedWriteTransport::H2(tx), OwnedReadTransport::H2(rx))
            }
        };

        (
            OwnedWebSocketSink { send, transport: write },
            OwnedWebSocketReader { recv, transport: read },
        )
    }
}

macro_rules! impl_ws_send {
    ($ty:ty, |$this:ident| $send:expr) => {
        impl $ty {
            #[inline]
            pub fn feed_slice(&mut self, opcode: OpCode, fin: bool, payload: &[u8]) -> Result<(), Error> {
                let $this = self;
                $send.feed_slice(opcode, fin, payload)
            }

            #[inline]
            pub fn feed_text(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.feed_slice(OpCode::Text, true, data.as_ref())
            }

            #[inline]
            pub fn feed_binary(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.feed_slice(OpCode::Binary, true, data.as_ref())
            }

            #[inline]
            pub fn feed_ping(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.feed_slice(OpCode::Ping, true, data.as_ref())
            }

            #[inline]
            pub fn feed_pong(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.feed_slice(OpCode::Pong, true, data.as_ref())
            }

            #[inline]
            pub fn feed_close(&mut self, reason: Option<CloseReason>) -> Result<(), Error> {
                let $this = self;
                $send.encode(Message::Close(reason))
            }

            pub async fn send_slice(&mut self, opcode: OpCode, fin: bool, payload: &[u8]) -> Result<(), Error> {
                poll_fn(|cx| Pin::new(&mut *self).poll_ready(cx)).await?;
                self.feed_slice(opcode, fin, payload)?;
                self.flush().await
            }

            #[inline]
            pub async fn send_text(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.send_slice(OpCode::Text, true, data.as_ref()).await
            }

            #[inline]
            pub async fn send_binary(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.send_slice(OpCode::Binary, true, data.as_ref()).await
            }

            #[inline]
            pub async fn send_ping(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.send_slice(OpCode::Ping, true, data.as_ref()).await
            }

            #[inline]
            pub async fn send_pong(&mut self, data: impl AsRef<[u8]>) -> Result<(), Error> {
                self.send_slice(OpCode::Pong, true, data.as_ref()).await
            }

            pub async fn send_close(&mut self, reason: Option<CloseReason>) -> Result<(), Error> {
                self.feed_close(reason)?;
                self.flush().await
            }

            pub async fn flush(&mut self) -> Result<(), Error> {
                poll_fn(|cx| Pin::new(&mut *self).poll_flush(cx)).await
            }

            pub async fn close(&mut self) -> Result<(), Error> {
                poll_fn(|cx| Pin::new(&mut *self).poll_close(cx)).await
            }
        }
    };
}

macro_rules! impl_ws_recv {
    ($($ty:ty),+) => {
        $(
            impl $ty {
                pub async fn recv(&mut self) -> Result<Message, Error> {
                    poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await.unwrap()
                }
            }
        )+
    };
}

macro_rules! impl_sink {
    ($($ty:ty),+) => {
        $(
            impl Sink<Message> for $ty {
                type Error = Error;

                #[inline]
                fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                    let this = self.get_mut();
                    this.send.poll_ready(&mut this.transport, cx)
                }

                #[inline]
                fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
                    self.get_mut().send.encode(item)
                }

                #[inline]
                fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                    let this = self.get_mut();
                    this.send.poll_flush(&mut this.transport, cx)
                }

                #[inline]
                fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
                    let this = self.get_mut();
                    this.send.poll_close(&mut this.transport, cx)
                }
            }
        )+
    };
}

macro_rules! impl_stream {
    ($($ty:ty),+) => {
        $(
            impl Stream for $ty {
                type Item = Result<Message, Error>;

                #[inline]
                fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                    let this = self.get_mut();
                    this.recv.poll_recv(&mut this.transport, cx).map(Some)
                }
            }
        )+
    };
}

pub struct WebSocketTunnel {
    send: WsSend,
    recv: WsRecv,
    transport: WsTransport,
}

pub struct OwnedWebSocketSink {
    send: WsSend,
    transport: OwnedWriteTransport,
}

impl OwnedWebSocketSink {
    pub fn set_max_size(&mut self, size: usize) {
        self.send.codec = self.send.codec.set_max_size(size);
    }

    pub fn set_write_buf_limit(&mut self, limit: usize) {
        self.send.write_buf_limit = limit;
    }
}

pub struct OwnedWebSocketReader {
    recv: WsRecv,
    transport: OwnedReadTransport,
}

impl OwnedWebSocketReader {
    pub fn set_max_size(&mut self, size: usize) {
        self.recv.codec = self.recv.codec.set_max_size(size);
    }

    pub fn set_validate_utf8(&mut self, enabled: bool) {
        self.recv.codec = self.recv.codec.set_validate_utf8(enabled);
    }

    pub const fn validate_utf8(&self) -> bool {
        self.recv.codec.validate_utf8()
    }
}

impl_sink!(WebSocketTunnel, OwnedWebSocketSink);
impl_stream!(WebSocketTunnel, OwnedWebSocketReader);
impl_ws_send!(WebSocket, |this| this.inner.get_mut().unwrap().send);
impl_ws_send!(WebSocketSink<'_>, |this| this.0.inner.lock().unwrap().send);
impl_ws_send!(OwnedWebSocketSink, |this| this.send);
impl_ws_recv!(WebSocket, WebSocketReader<'_>, OwnedWebSocketReader);

struct WsSend {
    codec: Codec,
    buf: BytesMut,
    write_buf_limit: usize,
}

impl WsSend {
    #[inline]
    fn feed_slice(&mut self, opcode: OpCode, fin: bool, payload: &[u8]) -> Result<(), Error> {
        self.codec
            .encode_slice(opcode, fin, payload, &mut self.buf)
            .map_err(Into::into)
    }

    #[inline]
    fn encode(&mut self, msg: Message) -> Result<(), Error> {
        self.codec.encode(msg, &mut self.buf).map_err(Into::into)
    }

    fn poll_ready(&mut self, io: &mut impl WriteTransport, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        if !self.buf.is_empty() && self.buf.len() >= self.write_buf_limit {
            io.poll_flush_buf(&mut self.buf, cx)
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_flush(&mut self, io: &mut impl WriteTransport, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        io.poll_flush_buf(&mut self.buf, cx)
    }

    fn poll_close(&mut self, io: &mut impl WriteTransport, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        ready!(io.poll_flush_buf(&mut self.buf, cx))?;
        io.poll_shutdown(cx)
    }
}

struct WsRecv {
    codec: Codec,
    buf: BytesMut,
}

impl WsRecv {
    fn poll_recv(&mut self, io: &mut impl ReadTransport, cx: &mut Context<'_>) -> Poll<Result<Message, Error>> {
        loop {
            if let Some(msg) = self.codec.decode(&mut self.buf)? {
                return Poll::Ready(Ok(msg));
            }
            ready!(io.poll_read_buf(&mut self.buf, cx))?;
        }
    }
}

trait WriteTransport {
    fn poll_flush_buf(&mut self, buf: &mut BytesMut, cx: &mut Context<'_>) -> Poll<Result<(), Error>>;
    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>>;
}

trait ReadTransport {
    fn poll_read_buf(&mut self, buf: &mut BytesMut, cx: &mut Context<'_>) -> Poll<Result<(), Error>>;
}

enum WsTransport {
    #[cfg(feature = "http1")]
    H1(ConnectionExclusive),
    #[cfg(feature = "http2")]
    H2(super::h2::body::ResponseBody),
}

enum OwnedWriteTransport {
    #[cfg(feature = "http1")]
    H1(Arc<Mutex<ConnectionExclusive>>),
    #[cfg(feature = "http2")]
    H2(super::h2::body::SendHalf),
}

enum OwnedReadTransport {
    #[cfg(feature = "http1")]
    H1(Arc<Mutex<ConnectionExclusive>>),
    #[cfg(feature = "http2")]
    H2(super::h2::body::RecvHalf),
}

impl WriteTransport for WsTransport {
    fn poll_flush_buf(&mut self, _buf: &mut BytesMut, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match *self {
            #[cfg(feature = "http1")]
            Self::H1(ref mut conn) => conn.poll_flush_buf(_buf, _cx),
            #[cfg(feature = "http2")]
            Self::H2(ref mut body) => body.send.poll_flush_buf(_buf, _cx),
        }
    }

    fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match *self {
            #[cfg(feature = "http1")]
            Self::H1(ref mut conn) => conn.poll_shutdown(_cx),
            #[cfg(feature = "http2")]
            Self::H2(ref mut body) => body.send.poll_shutdown(_cx),
        }
    }
}

impl ReadTransport for WsTransport {
    fn poll_read_buf(&mut self, _buf: &mut BytesMut, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match *self {
            #[cfg(feature = "http1")]
            Self::H1(ref mut conn) => {
                super::h1::body::ensure_read_spare(_buf);
                poll_read_h1(conn, _buf, _cx)
            }
            #[cfg(feature = "http2")]
            Self::H2(ref mut body) => body.recv.poll_read_buf(_buf, _cx),
        }
    }
}

impl WriteTransport for OwnedWriteTransport {
    fn poll_flush_buf(&mut self, _buf: &mut BytesMut, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match *self {
            #[cfg(feature = "http1")]
            Self::H1(ref conn) => conn.lock().unwrap().poll_flush_buf(_buf, _cx),
            #[cfg(feature = "http2")]
            Self::H2(ref mut tx) => tx.poll_flush_buf(_buf, _cx),
        }
    }

    fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match *self {
            #[cfg(feature = "http1")]
            Self::H1(ref conn) => conn.lock().unwrap().poll_shutdown(_cx),
            #[cfg(feature = "http2")]
            Self::H2(ref mut tx) => tx.poll_shutdown(_cx),
        }
    }
}

impl ReadTransport for OwnedReadTransport {
    fn poll_read_buf(&mut self, _buf: &mut BytesMut, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match *self {
            #[cfg(feature = "http1")]
            Self::H1(ref conn) => {
                super::h1::body::ensure_read_spare(_buf);
                poll_read_h1(&mut conn.lock().unwrap(), _buf, _cx)
            }
            #[cfg(feature = "http2")]
            Self::H2(ref mut rx) => rx.poll_read_buf(_buf, _cx),
        }
    }
}

#[cfg(feature = "http1")]
impl WriteTransport for ConnectionExclusive {
    fn poll_flush_buf(&mut self, buf: &mut BytesMut, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        while !buf.is_empty() {
            match self.write(buf) {
                Ok(0) => return Poll::Ready(Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())),
                Ok(n) => buf.advance(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    ready!(self.poll_ready(Interest::WRITABLE, cx))?;
                }
                Err(e) => return Poll::Ready(Err(e.into())),
            }
        }

        while let Err(e) = self.flush() {
            if e.kind() != io::ErrorKind::WouldBlock {
                return Poll::Ready(Err(e.into()));
            }
            ready!(self.poll_ready(Interest::WRITABLE, cx))?;
        }

        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        AsyncIo::poll_shutdown(Pin::new(self), cx).map_err(Into::into)
    }
}

#[cfg(feature = "http1")]
fn poll_read_h1(conn: &mut ConnectionExclusive, buf: &mut BytesMut, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
    loop {
        match xitca_unsafe_collection::bytes::read_buf(conn, buf) {
            Ok(0) => return Poll::Ready(Err(ProtocolError::UnexpectedEof.into())),
            Ok(_) => return Poll::Ready(Ok(())),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                ready!(conn.poll_ready(Interest::READABLE, cx))?;
            }
            Err(e) => return Poll::Ready(Err(e.into())),
        }
    }
}

#[cfg(feature = "http2")]
impl WriteTransport for super::h2::body::SendHalf {
    fn poll_flush_buf(&mut self, buf: &mut BytesMut, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        while !buf.is_empty() {
            ready!(self.poll_send_buf(buf, cx))?;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        self.send_data(Bytes::new(), true)?;
        Poll::Ready(Ok(()))
    }
}

#[cfg(feature = "http2")]
impl ReadTransport for super::h2::body::RecvHalf {
    fn poll_read_buf(&mut self, buf: &mut BytesMut, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        match ready!(self.poll_data(cx)) {
            Some(Ok(data)) => {
                buf.extend_from_slice(&data);
                Poll::Ready(Ok(()))
            }
            Some(Err(e)) => Poll::Ready(Err(Error::Std(e))),
            None => Poll::Ready(Err(ProtocolError::UnexpectedEof.into())),
        }
    }
}

#[cfg(all(test, feature = "http1"))]
mod tests {
    use core::{
        ops::{Deref, DerefMut},
        pin::Pin,
        task::{Context, Poll},
        time::Duration,
    };
    use std::{
        io::{self, Read, Write},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use futures::{SinkExt, StreamExt};
    use http_ws::{Codec, HandshakeError, Message, OpCode, ProtocolError, hash_key};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use xitca_io::{
        io::{AsyncIo, Interest, Ready},
        net::TcpStream,
    };

    use super::*;
    use crate::{
        Client, ConnectionExclusive, Lease, Leaser, PoolRequest, Service,
        bytes::Bytes,
        error::{Error, ParseError},
    };

    #[test]
    fn owned_split_types_are_send_unpin_static() {
        fn assert_bounds<T: Send + Unpin + 'static>() {}
        assert_bounds::<WebSocket>();
        assert_bounds::<WebSocketTunnel>();
        assert_bounds::<OwnedWebSocketSink>();
        assert_bounds::<OwnedWebSocketReader>();
    }

    async fn read_http_request(tcp: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::with_capacity(1024);
        let mut tmp = [0u8; 1024];
        loop {
            let n = tcp.read(&mut tmp).await.unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return String::from_utf8(buf).unwrap();
            }
        }
    }

    async fn accept_ws(listener: &TcpListener, tail: &[u8]) -> tokio::net::TcpStream {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut tcp).await;
        let key = req
            .lines()
            .find_map(|line| {
                let (name, val) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| val.trim().as_bytes())
            })
            .unwrap();
        let accept = hash_key(key);
        let accept = core::str::from_utf8(&accept).unwrap();
        let mut resp = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        )
        .into_bytes();
        resp.extend_from_slice(tail);
        tcp.write_all(&resp).await.unwrap();
        tcp.flush().await.unwrap();
        tcp
    }

    #[tokio::test]
    async fn h1_ws_handshake_verification_rejects_bad_headers() {
        let cases = [
            (
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: invalid-accept-value\r\n\r\n",
                HandshakeError::BadWebsocketKey,
            ),
            (
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: h2c\r\n\
                 Connection: Upgrade\r\n\
                 Sec-WebSocket-Accept: unused\r\n\r\n",
                HandshakeError::NoWebsocketUpgrade,
            ),
            (
                "HTTP/1.1 101 Switching Protocols\r\n\
                 Upgrade: websocket\r\n\
                 Connection: keep-alive\r\n\
                 Sec-WebSocket-Accept: unused\r\n\r\n",
                HandshakeError::NoConnectionUpgrade,
            ),
            (
                "HTTP/1.1 101 Switching Protocols\r\n\r\n",
                HandshakeError::NoWebsocketUpgrade,
            ),
        ];

        for (raw, expected) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let server = tokio::spawn(async move {
                let (mut tcp, _) = listener.accept().await.unwrap();
                let _ = read_http_request(&mut tcp).await;
                tcp.write_all(raw.as_bytes()).await.unwrap();
                tcp.flush().await.unwrap();
            });

            let err = Client::new().ws(format!("ws://{addr}/ws")).send().await.err().unwrap();
            assert!(
                matches!(err, Error::Parse(ParseError::WebSocketHandshake(ref e)) if *e == expected),
                "expected {expected:?}, got {err:?}"
            );

            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn h1_ws_preserves_coalesced_frames_and_utf8_validation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut server_codec = Codec::new();
            let mut frames = BytesMut::new();
            server_codec
                .encode_slice(OpCode::Text, true, b"hello \xf0\x9f\x9a\x80", &mut frames)
                .unwrap();
            server_codec
                .encode_slice(OpCode::Text, true, &[0xff, 0xfe, 0xfd], &mut frames)
                .unwrap();

            let _tcp1 = accept_ws(&listener, &frames).await;
            let _tcp2 = accept_ws(&listener, &frames).await;
        });

        let client = Client::new();

        let mut ws = client
            .ws(format!("ws://{addr}/ws"))
            .validate_utf8(true)
            .send()
            .await
            .unwrap();
        assert_eq!(
            ws.recv().await.unwrap(),
            Message::Text(Bytes::from_static(b"hello \xf0\x9f\x9a\x80"))
        );
        let err = ws.recv().await.unwrap_err();
        assert!(
            matches!(err, Error::Parse(ParseError::WebSocket(ProtocolError::BadOpCode))),
            "got {err:?}"
        );

        let mut ws2 = client.ws(format!("ws://{addr}/ws")).send().await.unwrap();
        assert_eq!(
            ws2.recv().await.unwrap(),
            Message::Text(Bytes::from_static(b"hello \xf0\x9f\x9a\x80"))
        );
        assert_eq!(
            ws2.recv().await.unwrap(),
            Message::Text(Bytes::from_static(&[0xff, 0xfe, 0xfd]))
        );

        server.await.unwrap();
    }

    struct CountingIo {
        inner: TcpStream,
        read_calls: Arc<AtomicUsize>,
        min_buf_len: Arc<AtomicUsize>,
    }

    impl Read for CountingIo {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.read_calls.fetch_add(1, Ordering::Relaxed);
            self.min_buf_len.fetch_min(buf.len(), Ordering::Relaxed);
            self.inner.read(buf)
        }
    }

    impl Write for CountingIo {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl AsyncIo for CountingIo {
        async fn ready(&mut self, interest: Interest) -> io::Result<Ready> {
            self.inner.ready(interest).await
        }

        fn poll_ready(&mut self, interest: Interest, cx: &mut Context<'_>) -> Poll<io::Result<Ready>> {
            self.inner.poll_ready(interest, cx)
        }

        fn is_vectored_write(&self) -> bool {
            self.inner.is_vectored_write()
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            AsyncIo::poll_shutdown(Pin::new(&mut self.get_mut().inner), cx)
        }
    }

    struct CountingLease(ConnectionExclusive);

    impl Deref for CountingLease {
        type Target = ConnectionExclusive;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl DerefMut for CountingLease {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }

    impl Leaser<ConnectionExclusive> for CountingLease {
        fn mark_destroy(&mut self) {}
        fn is_marked_destroy(&self) -> bool {
            true
        }
        fn take(self: Box<Self>) -> ConnectionExclusive {
            self.0
        }
    }

    struct CountingPool {
        addr: std::net::SocketAddr,
        read_calls: Arc<AtomicUsize>,
        min_buf_len: Arc<AtomicUsize>,
    }

    impl<'a, 'c> Service<PoolRequest<'a, 'c>> for CountingPool {
        type Response = Lease;
        type Error = Error;

        async fn call(&self, _req: PoolRequest<'a, 'c>) -> Result<Self::Response, Self::Error> {
            let tcp = TcpStream::connect(self.addr).await?;
            let _ = tcp.set_nodelay(true);
            let io: ConnectionExclusive = Box::new(CountingIo {
                inner: tcp,
                read_calls: self.read_calls.clone(),
                min_buf_len: self.min_buf_len.clone(),
            });
            Ok(Lease::exclusive(CountingLease(io), Version::HTTP_11))
        }
    }

    #[tokio::test]
    async fn h1_ws_large_payload_read_count() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let payload: Vec<u8> = (0..32 * 1024).map(|i| (i * 31) as u8).collect();
        let server_payload = payload.clone();

        let server = tokio::spawn(async move {
            let mut tcp = accept_ws(&listener, &[]).await;
            let mut frame = BytesMut::new();
            Codec::new()
                .encode_slice(OpCode::Binary, true, &server_payload, &mut frame)
                .unwrap();
            tcp.write_all(&frame).await.unwrap();
            tcp.flush().await.unwrap();

            let _ = tcp.read(&mut [0u8; 64]).await;
        });

        let read_calls = Arc::new(AtomicUsize::new(0));
        let min_buf_len = Arc::new(AtomicUsize::new(usize::MAX));

        let client = Client::builder()
            .pool(CountingPool {
                addr,
                read_calls: read_calls.clone(),
                min_buf_len: min_buf_len.clone(),
            })
            .finish();

        let mut ws = client
            .ws(format!("ws://{addr}/large"))
            .max_size(64 * 1024)
            .send()
            .await
            .unwrap();

        assert_eq!(ws.recv().await.unwrap(), Message::Binary(Bytes::from(payload)));

        let calls = read_calls.load(Ordering::Relaxed);
        let min_len = min_buf_len.load(Ordering::Relaxed);
        assert!(calls <= 8, "observed {calls} reads");
        assert!(min_len >= crate::h1::body::MIN_READ_SPARE, "observed min_len {min_len}");

        drop(ws);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn h1_ws_slice_api_backpressure_and_into_split() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut tcp = accept_ws(&listener, &[]).await;
            let mut server_codec = Codec::new();
            let mut rbuf = BytesMut::with_capacity(8192);
            let mut wbuf = BytesMut::with_capacity(8192);
            let mut tmp = [0u8; 4096];

            loop {
                while let Some(msg) = server_codec.decode(&mut rbuf).unwrap() {
                    match msg {
                        Message::Text(b) => server_codec.encode_slice(OpCode::Text, true, &b, &mut wbuf).unwrap(),
                        Message::Binary(b) => server_codec.encode_slice(OpCode::Binary, true, &b, &mut wbuf).unwrap(),
                        Message::Ping(b) => server_codec.encode_slice(OpCode::Pong, true, &b, &mut wbuf).unwrap(),
                        Message::Close(r) => {
                            server_codec.encode(Message::Close(r), &mut wbuf).unwrap();
                            tcp.write_all(&wbuf).await.unwrap();
                            tcp.flush().await.unwrap();
                            return;
                        }
                        _ => {}
                    }
                }
                if !wbuf.is_empty() {
                    tcp.write_all(&wbuf).await.unwrap();
                    tcp.flush().await.unwrap();
                    wbuf.clear();
                }
                let n = tcp.read(&mut tmp).await.unwrap();
                if n == 0 {
                    return;
                }
                rbuf.extend_from_slice(&tmp[..n]);
            }
        });

        let mut ws = Client::new()
            .ws(format!("ws://{addr}/echo"))
            .write_buf_limit(64)
            .send()
            .await
            .unwrap();

        ws.send_text("alpha").await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), Message::Text(Bytes::from_static(b"alpha")));

        ws.feed_text("batch-1").unwrap();
        ws.feed_binary(b"\x01\x02\x03").unwrap();
        ws.feed_ping(b"hb").unwrap();
        ws.flush().await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), Message::Text(Bytes::from_static(b"batch-1")));
        assert_eq!(
            ws.recv().await.unwrap(),
            Message::Binary(Bytes::from_static(b"\x01\x02\x03"))
        );
        assert_eq!(ws.recv().await.unwrap(), Message::Pong(Bytes::from_static(b"hb")));

        let big = Bytes::from(vec![b'x'; 80]);
        ws.feed(Message::Text(big.clone())).await.unwrap();
        ws.feed(Message::Text(Bytes::from_static(b"after-backpressure")))
            .await
            .unwrap();
        ws.flush().await.unwrap();
        assert_eq!(ws.recv().await.unwrap(), Message::Text(big));
        assert_eq!(
            ws.recv().await.unwrap(),
            Message::Text(Bytes::from_static(b"after-backpressure"))
        );

        let (mut tx, mut rx) = ws.into_split();
        let send_task = tokio::spawn(async move {
            for i in 0..32 {
                tx.send_text(format!("msg-{i}")).await.unwrap();
            }
            tx.send_close(None).await.unwrap();
        });
        let recv_task = tokio::spawn(async move {
            for i in 0..32 {
                let msg = rx.next().await.unwrap().unwrap();
                assert_eq!(msg, Message::Text(Bytes::from(format!("msg-{i}"))));
            }
            assert_eq!(rx.recv().await.unwrap(), Message::Close(None));
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::try_join!(send_task, recv_task, server).unwrap();
        })
        .await
        .expect("owned split echo timed out");
    }
}
