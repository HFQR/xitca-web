use core::mem;

use super::{error::Error, frame::stream_id::StreamId};

/// Tracks the highest stream id seen from the peer plus whether new streams
/// are still being accepted.
///
/// - `Incrementable(id)` is the normal state. New HEADERS advance the
///   boundary via `try_set` and return `Ok(Some(()))`.
/// - `GoAway(id)` is the post-GOAWAY state (RFC 9113 §6.8). `try_set`
///   continues advancing the seen boundary while returning `Ok(None)` so
///   post-GOAWAY HEADERS and trailing frames on those discarded streams are
///   dropped without triggering idle-stream `PROTOCOL_ERROR`.
///
/// All read paths (DATA / WINDOW_UPDATE / RST_STREAM / trailer routing)
/// use `check_idle` and treat both variants identically — they only need the
/// seen boundary to detect frames addressed to idle stream ids (RFC 9113 §5.1).
#[derive(Clone, Copy)]
pub(crate) enum LastStreamId {
    Incrementable(StreamId),
    GoAway(StreamId),
}

impl LastStreamId {
    pub(crate) const fn new() -> Self {
        Self::Incrementable(StreamId::ZERO)
    }

    pub(crate) const fn is_go_away(self) -> bool {
        matches!(self, Self::GoAway(_))
    }

    /// check given id.
    /// return true when it's an idle id (higher than last stream id)
    pub(crate) fn check_idle(self, id: StreamId) -> bool {
        match self {
            Self::Incrementable(last_id) | Self::GoAway(last_id) => id.is_server_initiated() || id > last_id,
        }
    }

    /// Advance the seen boundary to `id`. Returns `Ok(None)` once in
    /// `GoAway` state so post-GOAWAY HEADERS are dropped while keeping
    /// `check_idle` valid for trailing frames on those discarded streams.
    pub(crate) fn try_set(&mut self, id: StreamId) -> Result<Option<()>, Error> {
        match self {
            Self::Incrementable(last_id) | Self::GoAway(last_id) if !id.is_client_initiated() || id <= *last_id => {
                Err(Error::InvalidStreamId)
            }
            Self::Incrementable(last_id) => {
                *last_id = id;
                Ok(Some(()))
            }
            Self::GoAway(last_id) => {
                *last_id = id;
                Ok(None)
            }
        }
    }

    /// try transit into GoAway state. Returns Some(last_stream_id) when succeeded
    pub(crate) fn try_go_away(&mut self) -> Option<StreamId> {
        match *self {
            Self::Incrementable(id) => {
                let _ = mem::replace(self, LastStreamId::GoAway(id));
                Some(id)
            }
            _ => None,
        }
    }
}
