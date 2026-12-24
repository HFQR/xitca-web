# 0.4.2
## Add
- add `verify_client_handshake` for validating HTTP/1.1 client handshake response headers.
- add `Codec::encode_slice` for encoding frames directly from borrowed `&[u8]`.
- add `Codec::encode_header` for encoding frame headers into a `[u8; 14]` buffer.
- add `Codec::{set_validate_utf8, validate_utf8}` methods for opt-in UTF-8 validation of decoded unfragmented `OpCode::Text` frames (disabled by default for `0.4.x` compatibility).

## Fix
- fix `Codec::decode` yielding `Item::Continue` instead of `Item::Last` on finalized (`FIN=1`) continuation frames.
- reject fragmented `Ping` and `Pong` control frames.
- reject interleaved unfragmented `Text` and `Binary` frames during an active continuation.
- reject frames with non-zero `RSV1`/`RSV2`/`RSV3` bits.
- enforce RFC 6455 control frame rules and continuation state.

# 0.4.1
## Change
- update MSRV to 1.98

# 0.4.0
## Add
- add `client_request_extend` function for extending websocket headers/methods to an existing `Request` type.
- add `ResponseSender::{continuation, ping}` methods
- add `Http2WsProtocol` type for preparing HTTP/2 websocket request

## Change
- `stream::RequestStream` never yield None. Remote peer malicous shutdown activity would be reported as error
- `client_request_from_uri` becomes infallible by receive `Uri` type without try conversion.
- `ProtocolError` covers more error condition and it's part in control flow has been updated
- `ResponseSender::text` method receives a type that can be converted to `Bytes` type. Enable possible zero copy String text message. Unless you already have a valid string type it would be more efficient to pass a u8 buffer to this API. utf-8 validation would be checked in method 

## Remove
- remove `PROTOCOL` header insertion when preparing websocket request for HTTP/2
- remove `ResponseSender::send` method to reduce possible misuse
- remove `ResponseSender::send_error` emthod

# 0.3.0
## Add
- add `RequestStream::inner_mut` method for accessing inner stream type.
- add `RequestStream::codec_mut` method for accessing `Codec` type.
- add `ResponseSender::close` method for sending close message.

## Change
- reduce `stream::RequestStream`'s generic type params. 
- `WsOutput` type does not bound to generic E type anymore.

# 0.2.0
## Add
- export `ResponseWeakSender` type when `stream` features is enabled.
- add `ResponseSender::send_error`.

## Change
- `ResponseStream` as `Stream` produce `std::io::Result<Bytes>` as `Stream::Item`. This enables `ResponseSender` sending arbitrary error type to signal the associated TCP io type to enter error handling path. See `ResponseSender::send_error` for example.
- `ResponseSender::send` would respect outgoing message queue limit(determined by `Codec::set_capacity`) and avoid aggressively encoding message.
