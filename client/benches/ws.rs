use core::{
    hint::black_box,
    ops::{Deref, DerefMut},
    pin::Pin,
    task::{Context, Poll},
};
use std::io;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use futures::SinkExt;
use http_ws::{Codec, Message, OpCode, hash_key};
use xitca_client::{
    Client, ConnectionExclusive, Lease, Leaser, PoolRequest, Service,
    bytes::{Bytes, BytesMut},
    error::Error,
    http::Version,
    ws::WebSocket,
};
use xitca_io::io::{AsyncIo, Interest, Ready};

struct BenchWsIo {
    handshake_req: Vec<u8>,
    handshake_resp: io::Cursor<Vec<u8>>,
    upgraded: bool,
    rx_frame: Vec<u8>,
    rx_pos: usize,
}

impl BenchWsIo {
    fn new(rx_frame: Vec<u8>) -> Self {
        Self {
            handshake_req: Vec::with_capacity(512),
            handshake_resp: io::Cursor::new(Vec::new()),
            upgraded: false,
            rx_frame,
            rx_pos: 0,
        }
    }
}

impl io::Write for BenchWsIo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.upgraded {
            self.handshake_req.extend_from_slice(buf);
            if self.handshake_req.windows(4).any(|w| w == b"\r\n\r\n") {
                let req = core::str::from_utf8(&self.handshake_req).unwrap();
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
                self.handshake_resp = io::Cursor::new(
                    format!(
                        "HTTP/1.1 101 Switching Protocols\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Accept: {accept}\r\n\r\n"
                    )
                    .into_bytes(),
                );
                self.upgraded = true;
            }
        } else {
            black_box(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl io::Read for BenchWsIo {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = io::Read::read(&mut self.handshake_resp, buf)?;
        if n > 0 {
            return Ok(n);
        }

        if self.rx_frame.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }

        let rem = &self.rx_frame[self.rx_pos..];
        let n = rem.len().min(buf.len());
        buf[..n].copy_from_slice(&rem[..n]);
        self.rx_pos = (self.rx_pos + n) % self.rx_frame.len();
        Ok(n)
    }
}

impl AsyncIo for BenchWsIo {
    async fn ready(&mut self, _: Interest) -> io::Result<Ready> {
        Ok(Ready::READABLE | Ready::WRITABLE)
    }

    fn poll_ready(&mut self, _: Interest, _: &mut Context<'_>) -> Poll<io::Result<Ready>> {
        Poll::Ready(Ok(Ready::READABLE | Ready::WRITABLE))
    }

    fn is_vectored_write(&self) -> bool {
        false
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct BenchLease(ConnectionExclusive);

impl Deref for BenchLease {
    type Target = ConnectionExclusive;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for BenchLease {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Leaser<ConnectionExclusive> for BenchLease {
    fn mark_destroy(&mut self) {}
    fn is_marked_destroy(&self) -> bool {
        true
    }
    fn take(self: Box<Self>) -> ConnectionExclusive {
        self.0
    }
}

struct BenchPool {
    rx_frame: Vec<u8>,
}

impl<'a, 'c> Service<PoolRequest<'a, 'c>> for BenchPool {
    type Response = Lease;
    type Error = Error;

    async fn call(&self, _: PoolRequest<'a, 'c>) -> Result<Self::Response, Self::Error> {
        let io: ConnectionExclusive = Box::new(BenchWsIo::new(self.rx_frame.clone()));
        Ok(Lease::exclusive(BenchLease(io), Version::HTTP_11))
    }
}

fn bench_rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn open_bench_ws(rt: &tokio::runtime::Runtime, rx_frame: Vec<u8>) -> WebSocket {
    rt.block_on(async {
        let client = Client::builder().pool(BenchPool { rx_frame }).finish();
        client
            .ws("ws://bench.local/ws")
            .max_size(128 * 1024)
            .send()
            .await
            .unwrap()
    })
}

fn bench_ws_tx(c: &mut Criterion) {
    let rt = bench_rt();
    let mut group = c.benchmark_group("ws_client_tx");

    for size in [64, 256, 4096] {
        let payload = vec![b'a'; size];
        group.throughput(Throughput::Bytes(size as u64));

        let mut ws_sink = open_bench_ws(&rt, Vec::new());
        group.bench_with_input(BenchmarkId::new("sink_send_copy_bytes", size), &payload, |b, data| {
            b.iter(|| {
                futures::executor::block_on(ws_sink.send(Message::Text(Bytes::copy_from_slice(black_box(data)))))
                    .unwrap();
            });
        });

        let mut ws_slice = open_bench_ws(&rt, Vec::new());
        group.bench_with_input(BenchmarkId::new("send_text_slice", size), &payload, |b, data| {
            b.iter(|| {
                futures::executor::block_on(ws_slice.send_text(black_box(data.as_slice()))).unwrap();
            });
        });

        let mut ws_batch = open_bench_ws(&rt, Vec::new());
        group.throughput(Throughput::Bytes((size * 16) as u64));
        group.bench_with_input(
            BenchmarkId::new("feed_text_batch16_flush", size),
            &payload,
            |b, data| {
                b.iter(|| {
                    for _ in 0..16 {
                        ws_batch.feed_text(black_box(data.as_slice())).unwrap();
                    }
                    futures::executor::block_on(ws_batch.flush()).unwrap();
                });
            },
        );
    }

    group.finish();
}

fn bench_ws_rx(c: &mut Criterion) {
    let rt = bench_rt();
    let mut group = c.benchmark_group("ws_client_rx");

    for size in [64, 256, 4096, 32_768] {
        let payload = vec![b'b'; size];
        let mut wire = BytesMut::new();
        Codec::new()
            .encode_slice(OpCode::Binary, true, &payload, &mut wire)
            .unwrap();

        let mut ws = open_bench_ws(&rt, wire.to_vec());
        group.throughput(Throughput::Bytes(size as u64));
        group.bench_function(BenchmarkId::new("recv_single_copy", size), |b| {
            b.iter(|| black_box(futures::executor::block_on(ws.recv()).unwrap()));
        });
    }

    group.finish();
}

criterion_group!(benches, bench_ws_tx, bench_ws_rx);
criterion_main!(benches);
