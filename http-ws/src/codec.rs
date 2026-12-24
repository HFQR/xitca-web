use bytes::{Bytes, BytesMut};
use tracing::error;

use super::{
    error::ProtocolError,
    frame::Parser,
    proto::{CloseReason, OpCode},
};

/// A WebSocket message.
#[derive(Debug, Eq, PartialEq)]
pub enum Message {
    /// Text message.
    Text(Bytes),
    /// Binary message.
    Binary(Bytes),
    /// Continuation.
    Continuation(Item),
    /// Ping message.
    Ping(Bytes),
    /// Pong message.
    Pong(Bytes),
    /// Close message with optional reason.
    Close(Option<CloseReason>),
    /// No-op. Useful for low-level services.
    Nop,
}

/// A WebSocket continuation item.
#[derive(Debug, Eq, PartialEq)]
pub enum Item {
    FirstText(Bytes),
    FirstBinary(Bytes),
    Continue(Bytes),
    Last(Bytes),
}

/// WebSocket protocol codec.
#[derive(Debug, Copy, Clone)]
pub struct Codec {
    flags: Flags,
    capacity: usize,
    max_size: usize,
}

#[derive(Debug, Copy, Clone)]
struct Flags(u8);

impl Flags {
    const SERVER: u8 = 0b0001;
    const CONTINUATION: u8 = 0b0010;
    const SEND_CLOSED: u8 = 0b0100;
    const RECV_CLOSED: u8 = 0b1000;
    const VALIDATE_UTF8: u8 = 0b0001_0000;

    #[inline(always)]
    fn remove(&mut self, other: u8) {
        self.0 &= !other;
    }

    #[inline(always)]
    fn insert(&mut self, other: u8) {
        self.0 |= other;
    }

    #[inline(always)]
    const fn contains(&self, other: u8) -> bool {
        (self.0 & other) == other
    }
}

impl Codec {
    /// Create new WebSocket frames decoder.
    pub const fn new() -> Codec {
        Codec {
            max_size: 65_536,
            capacity: 128,
            flags: Flags(Flags::SERVER),
        }
    }

    /// Set max frame size.
    ///
    /// By default max size is set to 64kB.
    pub fn set_max_size(mut self, size: usize) -> Self {
        self.max_size = size;
        self
    }

    pub const fn max_size(&self) -> usize {
        self.max_size
    }

    /// Set capacity for concurrent buffered outgoing message.
    ///
    /// By default capacity is set to 128.
    pub fn set_capacity(mut self, size: usize) -> Self {
        self.capacity = size;
        self
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Set decoder to client mode.
    ///
    /// By default decoder works in server mode.
    pub fn client_mode(mut self) -> Self {
        self.flags.remove(Flags::SERVER);
        self.flags.remove(Flags::CONTINUATION);
        self
    }

    /// Enable or disable UTF-8 validation on decoded unfragmented text frames.
    ///
    /// By default this is `false` in `0.4.x` for backwards compatibility.
    /// When enabled, unfragmented `OpCode::Text` payloads are validated with
    /// `core::str::from_utf8`; invalid UTF-8 produces `ProtocolError::BadOpCode`.
    ///
    /// Note: fragmented text messages (`Message::Continuation`) may split multi-byte UTF-8
    /// sequences across frames and should be validated by the caller after reassembly.
    pub fn set_validate_utf8(mut self, enabled: bool) -> Self {
        if enabled {
            self.flags.insert(Flags::VALIDATE_UTF8);
        } else {
            self.flags.remove(Flags::VALIDATE_UTF8);
        }
        self
    }

    /// Return whether UTF-8 validation is enabled for decoded unfragmented text frames.
    pub const fn validate_utf8(&self) -> bool {
        self.flags.contains(Flags::VALIDATE_UTF8)
    }

    #[doc(hidden)]
    pub fn duplicate(mut self) -> Self {
        self.flags.remove(Flags::CONTINUATION);
        self
    }

    pub(super) fn send_closed(&self) -> bool {
        self.flags.contains(Flags::SEND_CLOSED)
    }

    fn set_send_closed(&mut self) {
        self.flags.insert(Flags::SEND_CLOSED);
    }

    fn recv_closed(&self) -> bool {
        self.flags.contains(Flags::RECV_CLOSED)
    }

    fn set_recv_closed(&mut self) {
        self.flags.insert(Flags::RECV_CLOSED);
    }
}

impl Codec {
    /// Encode a WebSocket frame header into `dst`, returning the number of bytes written (`2..=14`).
    #[inline]
    pub fn encode_header(
        opcode: OpCode,
        fin: bool,
        payload_len: usize,
        mask: Option<[u8; 4]>,
        dst: &mut [u8; 14],
    ) -> usize {
        Parser::encode_header(opcode, fin, payload_len, mask, dst)
    }

    /// Encode a raw frame directly from a borrowed payload slice without requiring [`Bytes`] ownership.
    ///
    /// Enforces `send_closed`, the continuation state machine, control-frame rules, and `Close`
    /// state transitions identical to [`Codec::encode`].
    pub fn encode_slice(
        &mut self,
        opcode: OpCode,
        fin: bool,
        payload: &[u8],
        dst: &mut BytesMut,
    ) -> Result<(), ProtocolError> {
        self.ensure_open()?;

        match opcode {
            OpCode::Bad => return Err(ProtocolError::BadOpCode),
            OpCode::Continue => {
                if !self.flags.contains(Flags::CONTINUATION) {
                    return Err(ProtocolError::ContinuationNotStarted);
                }
                if fin {
                    self.flags.remove(Flags::CONTINUATION);
                }
            }
            OpCode::Text | OpCode::Binary => {
                if fin {
                    self.ensure_non_continue()?;
                } else {
                    self.try_start_continue()?;
                }
            }
            OpCode::Ping | OpCode::Pong | OpCode::Close => {
                if !fin {
                    return Err(ProtocolError::ContinuationFragment(opcode));
                }
                if payload.len() > 125 {
                    return Err(ProtocolError::InvalidLength(payload.len()));
                }
            }
        }

        let mask = !self.flags.contains(Flags::SERVER);
        Parser::write_message(dst, payload, opcode, fin, mask);

        if opcode == OpCode::Close {
            self.set_send_closed();
        }

        Ok(())
    }

    pub fn encode(&mut self, item: Message, dst: &mut BytesMut) -> Result<(), ProtocolError> {
        match item {
            Message::Text(bytes) => self.encode_slice(OpCode::Text, true, &bytes, dst),
            Message::Binary(bytes) => self.encode_slice(OpCode::Binary, true, &bytes, dst),
            Message::Ping(bytes) => self.encode_slice(OpCode::Ping, true, &bytes, dst),
            Message::Pong(bytes) => self.encode_slice(OpCode::Pong, true, &bytes, dst),
            Message::Close(reason) => {
                self.ensure_open()?;
                let mask = !self.flags.contains(Flags::SERVER);
                Parser::write_close(dst, reason, mask);
                self.set_send_closed();
                Ok(())
            }
            Message::Continuation(cont) => match cont {
                Item::FirstText(ref data) => self.encode_slice(OpCode::Text, false, data, dst),
                Item::FirstBinary(ref data) => self.encode_slice(OpCode::Binary, false, data, dst),
                Item::Continue(ref data) => self.encode_slice(OpCode::Continue, false, data, dst),
                Item::Last(ref data) => self.encode_slice(OpCode::Continue, true, data, dst),
            },
            Message::Nop => self.ensure_open(),
        }
    }

    pub fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Message>, ProtocolError> {
        if self.recv_closed() {
            return Err(ProtocolError::RecvClosed);
        }

        match Parser::parse(src, self.flags.contains(Flags::SERVER), self.max_size)? {
            Some((finished, opcode, payload)) => match opcode {
                OpCode::Continue if !self.flags.contains(Flags::CONTINUATION) => {
                    Err(ProtocolError::ContinuationNotStarted)
                }
                OpCode::Continue => {
                    let payload = payload.unwrap_or_else(Bytes::new);
                    let item = if finished {
                        self.flags.remove(Flags::CONTINUATION);
                        Item::Last(payload)
                    } else {
                        Item::Continue(payload)
                    };
                    Ok(Some(Message::Continuation(item)))
                }
                OpCode::Binary if !finished => {
                    self.try_start_continue()?;
                    Ok(Some(Message::Continuation(Item::FirstBinary(
                        payload.unwrap_or_else(Bytes::new),
                    ))))
                }
                OpCode::Text if !finished => {
                    self.try_start_continue()?;
                    Ok(Some(Message::Continuation(Item::FirstText(
                        payload.unwrap_or_else(Bytes::new),
                    ))))
                }
                OpCode::Close | OpCode::Ping | OpCode::Pong if !finished => {
                    error!("Unfinished fragment {:?}", opcode);
                    Err(ProtocolError::ContinuationFragment(opcode))
                }
                OpCode::Binary => {
                    self.ensure_non_continue()?;
                    Ok(Some(Message::Binary(payload.unwrap_or_else(Bytes::new))))
                }
                OpCode::Text => {
                    self.ensure_non_continue()?;
                    let payload = payload.unwrap_or_else(Bytes::new);
                    if self.validate_utf8() {
                        validate_utf8(&payload)?;
                    }
                    Ok(Some(Message::Text(payload)))
                }
                OpCode::Close => {
                    self.set_recv_closed();
                    Ok(Some(Message::Close(
                        payload.as_deref().and_then(Parser::parse_close_payload),
                    )))
                }
                OpCode::Ping => Ok(Some(Message::Ping(payload.unwrap_or_else(Bytes::new)))),
                OpCode::Pong => Ok(Some(Message::Pong(payload.unwrap_or_else(Bytes::new)))),
                OpCode::Bad => Err(ProtocolError::BadOpCode),
            },
            None => Ok(None),
        }
    }

    fn try_start_continue(&mut self) -> Result<(), ProtocolError> {
        self.ensure_non_continue()?;
        self.flags.insert(Flags::CONTINUATION);
        Ok(())
    }

    fn ensure_open(&self) -> Result<(), ProtocolError> {
        if self.send_closed() {
            Err(ProtocolError::SendClosed)
        } else {
            Ok(())
        }
    }

    fn ensure_non_continue(&self) -> Result<(), ProtocolError> {
        if self.flags.contains(Flags::CONTINUATION) {
            Err(ProtocolError::ContinuationStarted)
        } else {
            Ok(())
        }
    }
}

#[inline]
pub(super) fn validate_utf8(bytes: &[u8]) -> Result<(), ProtocolError> {
    match core::str::from_utf8(bytes) {
        Ok(_) => Ok(()),
        Err(_) => Err(ProtocolError::BadOpCode),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn flag() {
        let mut flags = Flags(Flags::SERVER);

        assert!(flags.contains(Flags::SERVER));
        assert!(!flags.contains(Flags::SEND_CLOSED));

        flags.remove(Flags::SERVER);
        assert!(!flags.contains(Flags::SERVER));
        assert!(!flags.contains(Flags::SEND_CLOSED));

        flags.insert(Flags::SEND_CLOSED);
        assert!(flags.contains(Flags::SEND_CLOSED));
        assert!(!flags.contains(Flags::SERVER));

        flags.insert(Flags::RECV_CLOSED);
        assert!(flags.contains(Flags::SEND_CLOSED));
        assert!(flags.contains(Flags::RECV_CLOSED));
        assert!(!flags.contains(Flags::SERVER));
    }

    #[test]
    fn decode_continuation_yields_last_on_fin() {
        let mut client = Codec::new().client_mode();
        let mut server = Codec::new();
        let mut wire = BytesMut::new();

        client
            .encode(
                Message::Continuation(Item::FirstText(Bytes::from_static(b"hel"))),
                &mut wire,
            )
            .unwrap();
        client
            .encode(
                Message::Continuation(Item::Continue(Bytes::from_static(b"lo "))),
                &mut wire,
            )
            .unwrap();
        client
            .encode(
                Message::Continuation(Item::Last(Bytes::from_static(b"world"))),
                &mut wire,
            )
            .unwrap();
        // Follow up with a fresh message to confirm CONTINUATION flag was cleared.
        client
            .encode(Message::Text(Bytes::from_static(b"done")), &mut wire)
            .unwrap();

        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::FirstText(Bytes::from_static(b"hel"))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::Continue(Bytes::from_static(b"lo "))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::Last(Bytes::from_static(b"world"))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Text(Bytes::from_static(b"done")))
        );
        assert!(wire.is_empty());
    }

    #[test]
    fn decode_rejects_fragmented_control_frames() {
        for opcode in [OpCode::Ping, OpCode::Pong, OpCode::Close] {
            let mut client = Codec::new().client_mode();
            let mut wire = BytesMut::new();
            // Craft raw unfinalized (FIN=0) unmasked control frame from server.
            Parser::write_message(&mut wire, b"hi", opcode, false, false);

            let err = client.decode(&mut wire).unwrap_err();
            assert!(
                matches!(err, ProtocolError::ContinuationFragment(op) if op == opcode),
                "expected ContinuationFragment({opcode:?}), got {err:?}"
            );
        }
    }

    #[test]
    fn decode_allows_interleaved_ping_and_rejects_interleaved_data() {
        let mut client = Codec::new().client_mode();
        let mut server = Codec::new();
        let mut wire = BytesMut::new();

        client.encode_slice(OpCode::Binary, false, b"part1", &mut wire).unwrap();
        client.encode_slice(OpCode::Ping, true, b"p", &mut wire).unwrap();
        client
            .encode_slice(OpCode::Continue, true, b"part2", &mut wire)
            .unwrap();

        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::FirstBinary(Bytes::from_static(b"part1"))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Ping(Bytes::from_static(b"p")))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::Last(Bytes::from_static(b"part2"))))
        );

        // Interleaved complete data frame during continuation must be rejected.
        let mut wire = BytesMut::new();
        Parser::write_message(&mut wire, b"first", OpCode::Text, false, false);
        Parser::write_message(&mut wire, b"interleaved", OpCode::Text, true, false);
        assert_eq!(
            client.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::FirstText(Bytes::from_static(b"first"))))
        );
        assert!(matches!(
            client.decode(&mut wire).unwrap_err(),
            ProtocolError::ContinuationStarted
        ));
    }

    #[test]
    fn encode_slice_state_machine_and_roundtrip() {
        let mut client = Codec::new().client_mode();
        let mut server = Codec::new();
        let mut wire = BytesMut::new();

        // Continuation before start is rejected.
        assert!(matches!(
            client.encode_slice(OpCode::Continue, true, b"x", &mut wire),
            Err(ProtocolError::ContinuationNotStarted)
        ));
        // Fragmented control frame is rejected.
        assert!(matches!(
            client.encode_slice(OpCode::Ping, false, b"x", &mut wire),
            Err(ProtocolError::ContinuationFragment(OpCode::Ping))
        ));
        // Oversized control frame is rejected.
        assert!(matches!(
            client.encode_slice(OpCode::Pong, true, &[0u8; 126], &mut wire),
            Err(ProtocolError::InvalidLength(126))
        ));
        // Bad opcode is rejected.
        assert!(matches!(
            client.encode_slice(OpCode::Bad, true, b"x", &mut wire),
            Err(ProtocolError::BadOpCode)
        ));

        // Normal frames & continuation.
        client.encode_slice(OpCode::Text, true, b"hello", &mut wire).unwrap();
        client.encode_slice(OpCode::Binary, false, b"a", &mut wire).unwrap();
        // Cannot send another data frame while continuation is active.
        assert!(matches!(
            client.encode_slice(OpCode::Text, true, b"nope", &mut wire),
            Err(ProtocolError::ContinuationStarted)
        ));
        client.encode_slice(OpCode::Continue, false, b"b", &mut wire).unwrap();
        client.encode_slice(OpCode::Continue, true, b"c", &mut wire).unwrap();
        client
            .encode_slice(OpCode::Close, true, &1000u16.to_be_bytes(), &mut wire)
            .unwrap();

        // After Close, further sends return SendClosed.
        assert!(matches!(
            client.encode_slice(OpCode::Text, true, b"after", &mut wire),
            Err(ProtocolError::SendClosed)
        ));
        assert!(matches!(
            client.encode(Message::Text(Bytes::from_static(b"after")), &mut wire),
            Err(ProtocolError::SendClosed)
        ));

        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Text(Bytes::from_static(b"hello")))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::FirstBinary(Bytes::from_static(b"a"))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::Continue(Bytes::from_static(b"b"))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Continuation(Item::Last(Bytes::from_static(b"c"))))
        );
        assert_eq!(
            server.decode(&mut wire).unwrap(),
            Some(Message::Close(Some(super::super::proto::CloseCode::Normal.into())))
        );
    }

    #[test]
    fn codec_encode_header_matches_server_frame() {
        let mut server = Codec::new();
        let payload = b"binance-bookTicker";
        let mut wire = BytesMut::new();
        server.encode_slice(OpCode::Text, true, payload, &mut wire).unwrap();

        let mut hdr = [0u8; 14];
        let hdr_len = Codec::encode_header(OpCode::Text, true, payload.len(), None, &mut hdr);
        assert_eq!(&wire[..hdr_len], &hdr[..hdr_len]);
        assert_eq!(&wire[hdr_len..], payload);
    }

    #[test]
    fn decode_utf8_validation_opt_in() {
        let invalid_utf8 = &[0xff, 0xfe, 0xfd][..];
        let valid_utf8 = "hello 世界 🚀".as_bytes();

        // Default (0.4.x compat): validate_utf8 is false, invalid UTF-8 passes.
        let mut default_codec = Codec::new().client_mode();
        assert!(!default_codec.validate_utf8());
        let mut wire = BytesMut::new();
        Parser::write_message(&mut wire, invalid_utf8, OpCode::Text, true, false);
        assert_eq!(
            default_codec.decode(&mut wire).unwrap(),
            Some(Message::Text(Bytes::copy_from_slice(invalid_utf8)))
        );

        // Opt-in validation: valid UTF-8 passes, invalid UTF-8 fails with BadOpCode.
        let mut strict_codec = Codec::new().client_mode().set_validate_utf8(true);
        assert!(strict_codec.validate_utf8());

        let mut wire = BytesMut::new();
        Parser::write_message(&mut wire, valid_utf8, OpCode::Text, true, false);
        assert_eq!(
            strict_codec.decode(&mut wire).unwrap(),
            Some(Message::Text(Bytes::copy_from_slice(valid_utf8)))
        );

        let mut wire = BytesMut::new();
        Parser::write_message(&mut wire, invalid_utf8, OpCode::Text, true, false);
        assert!(matches!(strict_codec.decode(&mut wire), Err(ProtocolError::BadOpCode)));

        // Binary frames are not UTF-8 validated even when validate_utf8 is enabled.
        let mut wire = BytesMut::new();
        Parser::write_message(&mut wire, invalid_utf8, OpCode::Binary, true, false);
        assert_eq!(
            strict_codec.decode(&mut wire).unwrap(),
            Some(Message::Binary(Bytes::copy_from_slice(invalid_utf8)))
        );
    }
}
