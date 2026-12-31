use core::cell::RefCell;

use std::{collections::VecDeque, net::Shutdown};

use xitca_io::io::{BoundedBuf, BoundedBufMut};
use xitca_unsafe_collection::futures::NowOrPanic;

use crate::{body::BodyExt, h1::io::SharedIo};

use super::*;

#[derive(Default)]
struct MockIo {
    reads: RefCell<VecDeque<io::Result<&'static [u8]>>>,
    written: RefCell<Vec<u8>>,
}

impl AsyncBufRead for MockIo {
    async fn read<B>(&self, mut buf: B) -> (io::Result<usize>, B)
    where
        B: BoundedBufMut,
    {
        match self.reads.borrow_mut().pop_front() {
            Some(Ok(data)) => {
                buf.put_slice(data);
                (Ok(data.len()), buf)
            }
            Some(Err(e)) => (Err(e), buf),
            None => (Ok(0), buf),
        }
    }
}

impl AsyncBufWrite for MockIo {
    async fn write<B>(&self, buf: B) -> (io::Result<usize>, B)
    where
        B: BoundedBuf,
    {
        let slice = buf.chunk();
        self.written.borrow_mut().extend_from_slice(slice);
        (Ok(slice.len()), buf)
    }

    async fn shutdown(self, _: Shutdown) -> io::Result<()> {
        Ok(())
    }
}

fn mock_body(
    reads: impl IntoIterator<Item = io::Result<&'static [u8]>>,
    is_expect: bool,
    decoder: TransferCoding,
    buf: &[u8],
) -> (SharedIo<MockIo>, RequestBody) {
    let mut shared = SharedIo::new(MockIo {
        reads: RefCell::new(reads.into_iter().collect()),
        ..Default::default()
    });
    let req_body = body(shared.notifier(), is_expect, 4096, decoder, BytesMut::from(buf));
    (shared, req_body)
}

#[test]
fn premature_eof_length_returns_error() {
    let (_shared, mut req_body) = mock_body([Ok(b"hello".as_slice())], false, TransferCoding::length(10), b"");
    assert_eq!(req_body.size_hint(), SizeHint::Exact(10));

    let Some(Ok(Frame::Data(chunk))) = req_body.frame().now_or_panic() else {
        panic!("expected data frame");
    };
    assert_eq!(chunk.as_ref(), b"hello");
    assert_eq!(req_body.size_hint(), SizeHint::Exact(5));

    let err = req_body.frame().now_or_panic().unwrap().err().unwrap();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::UnexpectedEof
    );
    assert!(req_body.is_end_stream());
    assert_eq!(req_body.size_hint(), SizeHint::None);
    assert!(req_body.frame().now_or_panic().is_none());
}

#[test]
fn premature_eof_chunked_returns_error() {
    let (_shared, mut req_body) = mock_body(
        [Ok(b"5\r\nhello\r\n".as_slice())],
        false,
        TransferCoding::decode_chunked(64),
        b"",
    );

    let Some(Ok(Frame::Data(chunk))) = req_body.frame().now_or_panic() else {
        panic!("expected data frame");
    };
    assert_eq!(chunk.as_ref(), b"hello");

    let err = req_body.frame().now_or_panic().unwrap().err().unwrap();
    assert_eq!(
        err.downcast_ref::<io::Error>().unwrap().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn repoll_after_chunk_read_error_does_not_panic() {
    let (_shared, mut req_body) = mock_body([Err(io::Error::other("boom"))], false, TransferCoding::length(10), b"");
    assert!(req_body.frame().now_or_panic().unwrap().is_err());
    assert!(req_body.is_end_stream());
    assert!(req_body.frame().now_or_panic().is_none());
}

#[test]
fn expect_write_decodes_eager_buffered_body() {
    let (shared, mut req_body) = mock_body([], true, TransferCoding::length(5), b"hello");

    let Some(Ok(Frame::Data(chunk))) = req_body.frame().now_or_panic() else {
        panic!("expected data frame");
    };
    assert_eq!(chunk.as_ref(), b"hello");
    assert!(req_body.frame().now_or_panic().is_none());
    assert_eq!(shared.io().written.borrow().as_slice(), CONTINUE_BYTES.as_ref());
}
