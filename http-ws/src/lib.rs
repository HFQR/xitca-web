//! WebSocket protocol using high level API that operate over `futures_core::Stream` trait.
//!
//! # HTTP type
//! - `http` crate types are used for input and output
//! - support `http/1.1` and `http/2`
//! ## Examples
//! ```rust
//! use http::{header, Request, StatusCode};
//! use http_ws::handshake;
//!
//! // an incoming http request.
//! let request = Request::get("/")
//!     .header(header::UPGRADE, header::HeaderValue::from_static("websocket"))
//!     .header(header::CONNECTION, header::HeaderValue::from_static("upgrade"))
//!     .header(header::SEC_WEBSOCKET_VERSION, header::HeaderValue::from_static("13"))
//!     .header(header::SEC_WEBSOCKET_KEY, header::HeaderValue::from_static("some_key"))
//!     .body(())
//!     .unwrap();
//!
//! let method = request.method();
//! let headers = request.headers();
//!
//! // handshake with request and return a response builder on success.
//! let response_builder = handshake(method, headers).unwrap();
//!
//! // add body to builder and finalized it.
//! let response = response_builder.body(()).unwrap();
//!
//! // response is valid response to websocket request.
//! assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
//! ```
//!
//! # async HTTP body
//! Please reference [ws] function

extern crate alloc;

use core::ops::Deref;

use http::{
    Method, StatusCode, Version,
    header::{
        ALLOW, CONNECTION, HeaderMap, HeaderValue, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION,
        UPGRADE,
    },
    request::Request,
    response::{Builder, Response},
    uri::Uri,
};

mod codec;
mod crypto;
mod error;
mod frame;
mod mask;
mod proto;

pub use self::{
    codec::{Codec, Item, Message},
    error::{HandshakeError, ProtocolError},
    proto::{CloseCode, CloseReason, OpCode, hash_key},
};

#[allow(clippy::declare_interior_mutable_const)]
mod const_header {
    use super::HeaderValue;

    pub(super) const WEBSOCKET: HeaderValue = HeaderValue::from_static("websocket");
    pub(super) const UPGRADE_VALUE: HeaderValue = HeaderValue::from_static("upgrade");
    pub(super) const SEC_WEBSOCKET_VERSION_VALUE: HeaderValue = HeaderValue::from_static("13");
}

use const_header::*;

impl From<HandshakeError> for Builder {
    fn from(e: HandshakeError) -> Self {
        match e {
            HandshakeError::GetMethodRequired => Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .header(ALLOW, "GET"),

            _ => Response::builder().status(StatusCode::BAD_REQUEST),
        }
    }
}

/// Prepare a [Request] with given [Uri] and [Version]  for websocket connection.
///
/// Only [Version::HTTP_11] and [Version::HTTP_2] are supported.
/// After process the request would be ready to be sent to server.
pub fn client_request_from_uri(uri: Uri, version: Version) -> Request<()> {
    let mut req = Request::new(());
    *req.uri_mut() = uri;
    *req.version_mut() = version;

    client_request_extend(&mut req);

    req
}

/// Extend a [Request] with websocket associated headers and methods.
/// After extension the request would be ready to be sent to server.
///
/// # HTTP/2 specific behavior
///
/// For HTTP/2 websocket a [`Http2WsProtocol`] type is injected into [`Extensions`]
/// It can be used for extending protocol pseudo header for :protocol
///
/// [`Extensions`]: http::Extensions
pub fn client_request_extend<B>(req: &mut Request<B>) {
    match req.version() {
        Version::HTTP_11 => {
            req.headers_mut().insert(UPGRADE, WEBSOCKET);
            req.headers_mut().insert(CONNECTION, UPGRADE_VALUE);

            // generate 24 bytes base64 encoded random key directly from the OS CSPRNG.
            let output = crypto::base64::<16, 24>(&crypto::random_os());

            req.headers_mut()
                .insert(SEC_WEBSOCKET_KEY, HeaderValue::from_bytes(&output).unwrap());
        }
        Version::HTTP_2 => {
            *req.method_mut() = Method::CONNECT;
            req.extensions_mut().insert(Http2WsProtocol::new());
        }
        _ => {}
    }

    req.headers_mut()
        .insert(SEC_WEBSOCKET_VERSION, SEC_WEBSOCKET_VERSION_VALUE);
}

#[derive(Clone)]
pub struct Http2WsProtocol(&'static str);

impl AsRef<str> for Http2WsProtocol {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl Deref for Http2WsProtocol {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl Http2WsProtocol {
    const fn new() -> Self {
        Self("websocket")
    }
}

/// Verify HTTP/1.1 WebSocket handshake request and create handshake response.
pub fn handshake(method: &Method, headers: &HeaderMap) -> Result<Builder, HandshakeError> {
    let key = verify_handshake(method, headers)?;
    let builder = handshake_response(key);
    Ok(builder)
}

/// Verify HTTP/2 WebSocket handshake request and create handshake response.
///
/// # Protocol validation
/// This function does **not** verify the `:protocol` pseudo-header. Per [RFC 8441], the caller
/// must ensure the request's `:protocol` is `"websocket"` before calling this function.
/// Typically the HTTP/2 transport layer exposes the parsed pseudo-header; the caller should
/// check it and only proceed to this handshake when the value matches.
///
/// [RFC 8441]: https://www.rfc-editor.org/rfc/rfc8441
pub fn handshake_h2(method: &Method, headers: &HeaderMap) -> Result<Builder, HandshakeError> {
    // Check for method
    if method != Method::CONNECT {
        return Err(HandshakeError::ConnectMethodRequired);
    }

    ws_version_check(headers)?;

    Ok(Response::builder().status(StatusCode::OK))
}

/// Verify HTTP/1.1 WebSocket client handshake response headers against the original client
/// `Sec-WebSocket-Key`.
///
/// Checks that:
/// - `Upgrade` header contains `"websocket"` (ASCII case-insensitive),
/// - `Connection` header contains `"upgrade"` (ASCII case-insensitive),
/// - `Sec-WebSocket-Accept` header matches [`hash_key(key)`].
pub fn verify_client_handshake(key: &[u8], headers: &HeaderMap) -> Result<(), HandshakeError> {
    if !has_header_substring_ignore_case(headers, UPGRADE, b"websocket") {
        return Err(HandshakeError::NoWebsocketUpgrade);
    }

    if !has_header_substring_ignore_case(headers, CONNECTION, b"upgrade") {
        return Err(HandshakeError::NoConnectionUpgrade);
    }

    let accept = headers
        .get(SEC_WEBSOCKET_ACCEPT)
        .ok_or(HandshakeError::BadWebsocketKey)?;
    let expected = hash_key(key);

    if accept.as_bytes() != expected.as_slice() {
        return Err(HandshakeError::BadWebsocketKey);
    }

    Ok(())
}

/// Verify WebSocket handshake request and return `SEC_WEBSOCKET_KEY` header value as `&[u8]`
fn verify_handshake<'a>(method: &'a Method, headers: &'a HeaderMap) -> Result<&'a [u8], HandshakeError> {
    // Check for method
    if method != Method::GET {
        return Err(HandshakeError::GetMethodRequired);
    }

    // Check for "Upgrade" header
    if !has_header_substring_ignore_case(headers, UPGRADE, b"websocket") {
        return Err(HandshakeError::NoWebsocketUpgrade);
    }

    // Check for "Connection" header
    if !has_header_substring_ignore_case(headers, CONNECTION, b"upgrade") {
        return Err(HandshakeError::NoConnectionUpgrade);
    }

    ws_version_check(headers)?;

    // check client handshake for validity
    let value = headers.get(SEC_WEBSOCKET_KEY).ok_or(HandshakeError::BadWebsocketKey)?;

    Ok(value.as_bytes())
}

fn has_header_substring_ignore_case(headers: &HeaderMap, name: http::header::HeaderName, needle: &[u8]) -> bool {
    headers.get_all(name).iter().any(|hdr| {
        hdr.to_str()
            .ok()
            .is_some_and(|s| contains_ascii_ignore_case(s.as_bytes(), needle))
    })
}

fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// Create WebSocket handshake response.
///
/// This function returns handshake `http::response::Builder`, ready to send to peer.
fn handshake_response(key: &[u8]) -> Builder {
    let key = hash_key(key);

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, WEBSOCKET)
        .header(CONNECTION, UPGRADE_VALUE)
        .header(
            SEC_WEBSOCKET_ACCEPT,
            // key is known to be header value safe ascii
            HeaderValue::from_bytes(&key).unwrap(),
        )
}

// check supported version
fn ws_version_check(headers: &HeaderMap) -> Result<(), HandshakeError> {
    let value = headers
        .get(SEC_WEBSOCKET_VERSION)
        .ok_or(HandshakeError::NoVersionHeader)?;

    if value != "13" && value != "8" && value != "7" {
        Err(HandshakeError::UnsupportedVersion)
    } else {
        Ok(())
    }
}

#[cfg(feature = "stream")]
pub mod stream;

#[cfg(feature = "stream")]
pub use self::stream::{RequestStream, ResponseSender, ResponseStream, ResponseWeakSender, WsError};

#[cfg(feature = "stream")]
pub type WsOutput<B> = (RequestStream<B>, Response<ResponseStream>, ResponseSender);

#[cfg(feature = "stream")]
/// A shortcut for generating a set of response types with given [Request] and `<Body>` type.
///
/// `<Body>` must be a type impl [futures_core::Stream] trait with `Result<T: AsRef<[u8]>, E>`
/// as `Stream::Item` associated type.
///
/// # HTTP/2
/// For HTTP/2 requests, the caller must verify the `:protocol` pseudo-header is `"websocket"`
/// before calling this function. See [`handshake_h2`] for details.
///
/// # Examples:
/// ```rust
/// # use std::pin::Pin;
/// # use std::task::{Context, Poll};
/// # use http::{header, Request};
/// # use futures_core::Stream;
/// # #[derive(Default)]
/// # struct DummyRequestBody;
/// #
/// # impl Stream for DummyRequestBody {
/// #   type Item = Result<Vec<u8>, ()>;
/// #   fn poll_next(self:Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
/// #        Poll::Ready(Some(Ok(vec![1, 2, 3])))
/// #    }
/// # }
/// # async fn ws() {
/// use http_ws::{ws, Message};
///
/// // an incoming http request.
/// let mut req = Request::get("/")
///     .header(header::UPGRADE, header::HeaderValue::from_static("websocket"))
///     .header(header::CONNECTION, header::HeaderValue::from_static("upgrade"))
///     .header(header::SEC_WEBSOCKET_VERSION, header::HeaderValue::from_static("13"))
///     .header(header::SEC_WEBSOCKET_KEY, header::HeaderValue::from_static("some_key"))
///     .body(())
///     .unwrap();
///
/// // http request body associated with http request.
/// let body = DummyRequestBody;
///
/// // generate response from request and it's body.
/// let (mut req_stream, response, res_stream) = ws(&mut req, DummyRequestBody).unwrap();
///
/// // req_stream must be polled with Stream interface to receive websocket message
/// use futures_util::stream::StreamExt;
/// if let Some(Ok(msg)) = req_stream.next().await {
///     if let Message::Text(text) = msg {
///         res_stream.text(text).await.unwrap();
///     }
/// }
///
/// # }
/// ```
pub fn ws<ReqB, B, T, E>(req: &Request<ReqB>, body: B) -> Result<WsOutput<B>, HandshakeError>
where
    B: futures_core::Stream<Item = Result<T, E>>,
    T: AsRef<[u8]>,
{
    let builder = match req.version() {
        Version::HTTP_2 => handshake_h2(req.method(), req.headers())?,
        _ => handshake(req.method(), req.headers())?,
    };

    let decode = RequestStream::new(body);
    let (res, tx) = decode.response_stream();

    let res = builder
        .body(res)
        .expect("handshake function failed to generate correct Response Builder");

    Ok((decode, res, tx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_handshake() {
        let req = Request::builder().method(Method::POST).body(()).unwrap();
        assert_eq!(
            HandshakeError::GetMethodRequired,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let req = Request::builder().body(()).unwrap();
        assert_eq!(
            HandshakeError::NoWebsocketUpgrade,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let req = Request::builder()
            .header(UPGRADE, HeaderValue::from_static("test"))
            .body(())
            .unwrap();
        assert_eq!(
            HandshakeError::NoWebsocketUpgrade,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let req = Request::builder().header(UPGRADE, WEBSOCKET).body(()).unwrap();
        assert_eq!(
            HandshakeError::NoConnectionUpgrade,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let req = Request::builder()
            .header(UPGRADE, WEBSOCKET)
            .header(CONNECTION, UPGRADE_VALUE)
            .body(())
            .unwrap();
        assert_eq!(
            HandshakeError::NoVersionHeader,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let req = Request::builder()
            .header(UPGRADE, WEBSOCKET)
            .header(CONNECTION, UPGRADE_VALUE)
            .header(SEC_WEBSOCKET_VERSION, HeaderValue::from_static("5"))
            .body(())
            .unwrap();
        assert_eq!(
            HandshakeError::UnsupportedVersion,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let builder = || {
            Request::builder()
                .header(UPGRADE, WEBSOCKET)
                .header(CONNECTION, UPGRADE_VALUE)
                .header(SEC_WEBSOCKET_VERSION, SEC_WEBSOCKET_VERSION_VALUE)
        };

        let req = builder().body(()).unwrap();
        assert_eq!(
            HandshakeError::BadWebsocketKey,
            verify_handshake(req.method(), req.headers()).unwrap_err(),
        );

        let req = builder()
            .header(SEC_WEBSOCKET_KEY, SEC_WEBSOCKET_VERSION_VALUE)
            .body(())
            .unwrap();
        let key = verify_handshake(req.method(), req.headers()).unwrap();
        assert_eq!(
            StatusCode::SWITCHING_PROTOCOLS,
            handshake_response(key).body(()).unwrap().status()
        );
    }

    #[test]
    fn test_ws_error_http_response() {
        let res = Builder::from(HandshakeError::GetMethodRequired).body(()).unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
        let res = Builder::from(HandshakeError::NoWebsocketUpgrade).body(()).unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = Builder::from(HandshakeError::NoConnectionUpgrade).body(()).unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = Builder::from(HandshakeError::NoVersionHeader).body(()).unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = Builder::from(HandshakeError::UnsupportedVersion).body(()).unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        let res = Builder::from(HandshakeError::BadWebsocketKey).body(()).unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn test_verify_client_handshake() {
        let req = client_request_from_uri(Uri::from_static("ws://example.com/ws"), Version::HTTP_11);
        let key = req.headers().get(SEC_WEBSOCKET_KEY).unwrap().as_bytes().to_vec();
        assert_eq!(key.len(), 24);

        let res = handshake(req.method(), req.headers()).unwrap().body(()).unwrap();
        assert_eq!(res.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(verify_client_handshake(&key, res.headers()), Ok(()));

        // Case-insensitive headers and multi-token Connection header.
        let mut headers = HeaderMap::new();
        headers.insert(UPGRADE, HeaderValue::from_static("WebSocket"));
        headers.insert(CONNECTION, HeaderValue::from_static("keep-alive, Upgrade"));
        headers.insert(SEC_WEBSOCKET_ACCEPT, HeaderValue::from_bytes(&hash_key(&key)).unwrap());
        assert_eq!(verify_client_handshake(&key, &headers), Ok(()));

        // Missing or wrong Upgrade header.
        let mut bad_upgrade = headers.clone();
        bad_upgrade.insert(UPGRADE, HeaderValue::from_static("h2c"));
        assert_eq!(
            verify_client_handshake(&key, &bad_upgrade),
            Err(HandshakeError::NoWebsocketUpgrade)
        );
        bad_upgrade.remove(UPGRADE);
        assert_eq!(
            verify_client_handshake(&key, &bad_upgrade),
            Err(HandshakeError::NoWebsocketUpgrade)
        );

        // Missing or wrong Connection header.
        let mut bad_conn = headers.clone();
        bad_conn.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
        assert_eq!(
            verify_client_handshake(&key, &bad_conn),
            Err(HandshakeError::NoConnectionUpgrade)
        );
        bad_conn.remove(CONNECTION);
        assert_eq!(
            verify_client_handshake(&key, &bad_conn),
            Err(HandshakeError::NoConnectionUpgrade)
        );

        // Missing or mismatched Sec-WebSocket-Accept header.
        let mut bad_accept = headers.clone();
        bad_accept.insert(
            SEC_WEBSOCKET_ACCEPT,
            HeaderValue::from_bytes(&hash_key(b"different-key-0000000000")).unwrap(),
        );
        assert_eq!(
            verify_client_handshake(&key, &bad_accept),
            Err(HandshakeError::BadWebsocketKey)
        );
        bad_accept.remove(SEC_WEBSOCKET_ACCEPT);
        assert_eq!(
            verify_client_handshake(&key, &bad_accept),
            Err(HandshakeError::BadWebsocketKey)
        );
    }
}
