use core::{
    mem,
    pin::Pin,
    task::{Context, Poll, ready},
};

use std::io;

use pin_project_lite::pin_project;
use xitca_io::io::{AsyncBufRead, AsyncBufWrite};

use crate::{
    body::{Body, BoxBody, Frame, SizeHint},
    bytes::{Bytes, BytesMut},
    error::BodyError,
};

use super::{
    io::{BufIo, NotifierIo},
    proto::{
        encode::CONTINUE_BYTES,
        trasnder_coding::{ChunkResult, TransferCoding},
    },
};

pub use crate::body::RequestBody;

pub(super) fn body<Io>(
    io: NotifierIo<Io>,
    is_expect: bool,
    limit: usize,
    decoder: TransferCoding,
    read_buf: BytesMut,
) -> RequestBody
where
    Io: AsyncBufRead + AsyncBufWrite + 'static,
{
    let body = BodyIo { io, read_buf };

    let state = if is_expect {
        State::ExpectWrite {
            fut: async {
                let (res, _) = body.io.io().write_all(CONTINUE_BYTES).await;
                res.map(|_| body)
            },
        }
    } else {
        State::Body { body }
    };

    RequestBody::Boxed(BoxBody::new(BodyReader {
        decoder,
        limit,
        chunk_read,
        state,
    }))
}

pin_project! {
    #[project = StateProj]
    #[project_replace = StateProjReplace]
    enum State<Io, FutC, FutE> {
        Body {
            body: BodyIo<Io>
        },
        ChunkRead {
            #[pin]
            fut: FutC
        },
        ExpectWrite {
            #[pin]
            fut: FutE,
        },
        None,
    }
}

pin_project! {
    struct BodyReader<Io, F, FutC, FutE> {
        decoder: TransferCoding,
        limit: usize,
        chunk_read: F,
        #[pin]
        state: State<Io, FutC, FutE>
    }
}

struct BodyIo<Io> {
    io: NotifierIo<Io>,
    read_buf: BytesMut,
}

async fn chunk_read<Io>(BodyIo { io, read_buf }: BodyIo<Io>) -> io::Result<(usize, BodyIo<Io>)>
where
    Io: AsyncBufRead,
{
    let (res, read_buf) = read_buf.read(io.io()).await;
    res.map(|read| (read, BodyIo { io, read_buf }))
}

impl<Io, F, FutC, FutE> Body for BodyReader<Io, F, FutC, FutE>
where
    Io: AsyncBufRead,
    F: Fn(BodyIo<Io>) -> FutC,
    FutC: Future<Output = io::Result<(usize, BodyIo<Io>)>>,
    FutE: Future<Output = io::Result<BodyIo<Io>>>,
{
    type Data = Bytes;
    type Error = BodyError;

    #[inline]
    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        loop {
            let err = match this.state.as_mut().project() {
                StateProj::Body { body } => match this.decoder.decode(&mut body.read_buf) {
                    ChunkResult::Ok(bytes) => return Poll::Ready(Some(Ok(Frame::Data(bytes)))),
                    ChunkResult::Trailers(trailers) => return Poll::Ready(Some(Ok(Frame::Trailers(trailers)))),
                    ChunkResult::InsufficientData if body.read_buf.len() >= *this.limit => {
                        Some(limit_err(body.read_buf.len(), *this.limit))
                    }
                    ChunkResult::InsufficientData => {
                        let StateProjReplace::Body { body } = this.state.as_mut().project_replace(State::None) else {
                            unreachable!()
                        };
                        this.state.set(State::ChunkRead {
                            fut: (this.chunk_read)(body),
                        });
                        continue;
                    }
                    ChunkResult::Err(e) => Some(e),
                    _ => {
                        body.io.notify(mem::take(&mut body.read_buf));
                        None
                    }
                },
                StateProj::ChunkRead { fut } => match ready!(fut.poll(cx)) {
                    Ok((0, _)) => (!this.decoder.is_upgrade()).then(|| io::ErrorKind::UnexpectedEof.into()),
                    Ok((_, body)) => {
                        this.state.set(State::Body { body });
                        continue;
                    }
                    Err(e) => Some(e),
                },
                StateProj::ExpectWrite { fut } => match ready!(fut.poll(cx)) {
                    Ok(body) => {
                        this.state.set(State::Body { body });
                        continue;
                    }
                    Err(e) => Some(e),
                },
                StateProj::None => return Poll::Ready(None),
            };

            this.decoder.set_eof();
            this.state.set(State::None);
            return Poll::Ready(err.map(|e| Err(e.into())));
        }
    }

    #[inline]
    fn is_end_stream(&self) -> bool {
        matches!(self.state, State::None)
    }

    #[inline]
    fn size_hint(&self) -> SizeHint {
        match self.decoder {
            TransferCoding::Length(len) => SizeHint::Exact(len),
            TransferCoding::Eof | TransferCoding::Corrupted => SizeHint::None,
            _ => SizeHint::Unknown,
        }
    }
}

#[cold]
#[inline(never)]
fn limit_err(len: usize, limit: usize) -> io::Error {
    io::Error::other(format!("READ_BUF_LIMIT reached: {{ limit: {limit}, length: {len} }}"))
}

#[cfg(test)]
mod tests;
