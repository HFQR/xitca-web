use std::hint::black_box;

use bytes::{Bytes, BytesMut};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use http_ws::{Codec, Message, OpCode};

const SIZES: [usize; 4] = [64, 256, 4 * 1024, 64 * 1024];

fn make_payload(size: usize) -> Vec<u8> {
    // Valid ASCII payload so both binary and text/UTF-8 paths can be benchmarked cleanly.
    (0..size).map(|i| b'a' + (i % 26) as u8).collect()
}

fn bench_encode(c: &mut Criterion) {
    let mut group = c.benchmark_group("encode_client_masked");

    for size in SIZES {
        let payload = make_payload(size);
        let bytes = Bytes::from(payload.clone());
        group.throughput(Throughput::Bytes(size as u64));

        group.bench_with_input(BenchmarkId::new("encode", size), &bytes, |b, bytes| {
            let mut codec = Codec::new().client_mode().set_max_size(size);
            let mut dst = BytesMut::with_capacity(size + 16);
            b.iter(|| {
                dst.clear();
                codec
                    .encode(Message::Binary(black_box(bytes.clone())), &mut dst)
                    .unwrap();
                black_box(dst.len())
            });
        });

        group.bench_with_input(BenchmarkId::new("encode_slice", size), &payload, |b, slice| {
            let mut codec = Codec::new().client_mode().set_max_size(size);
            let mut dst = BytesMut::with_capacity(size + 16);
            b.iter(|| {
                dst.clear();
                codec
                    .encode_slice(OpCode::Binary, true, black_box(slice.as_slice()), &mut dst)
                    .unwrap();
                black_box(dst.len())
            });
        });
    }

    group.finish();
}

fn decode_batch_size(payload_size: usize) -> BatchSize {
    // Keep the pre-allocated batch working set within CPU cache (~20 KiB - 1 MiB)
    // so decode measures codec + SIMD work rather than cold DRAM streaming.
    let iters = match payload_size {
        0..=64 => 256,
        65..=256 => 128,
        257..=4096 => 32,
        _ => 16,
    };
    BatchSize::NumIterations(iters)
}

fn bench_decode(c: &mut Criterion) {
    let mut group = c.benchmark_group("decode");

    for size in SIZES {
        let payload = make_payload(size);
        let batch_size = decode_batch_size(size);
        group.throughput(Throughput::Bytes(size as u64));

        // Masked frame decoded by server (exercises SIMD unmask + BytesMut split/freeze).
        let mut client_enc = Codec::new().client_mode().set_max_size(size);
        let mut masked_frame = BytesMut::with_capacity(size + 16);
        client_enc
            .encode_slice(OpCode::Text, true, &payload, &mut masked_frame)
            .unwrap();

        group.bench_with_input(BenchmarkId::new("server_masked", size), &masked_frame, |b, frame| {
            let mut codec = Codec::new().set_max_size(size);
            b.iter_batched(
                || frame.clone(),
                |mut src| black_box(codec.decode(&mut src).unwrap().unwrap()),
                batch_size,
            );
        });

        // Unmasked frame decoded by client (typical Binance RX path).
        let mut server_enc = Codec::new().set_max_size(size);
        let mut unmasked_frame = BytesMut::with_capacity(size + 16);
        server_enc
            .encode_slice(OpCode::Text, true, &payload, &mut unmasked_frame)
            .unwrap();

        group.bench_with_input(
            BenchmarkId::new("client_unmasked", size),
            &unmasked_frame,
            |b, frame| {
                let mut codec = Codec::new().client_mode().set_max_size(size);
                b.iter_batched(
                    || frame.clone(),
                    |mut src| black_box(codec.decode(&mut src).unwrap().unwrap()),
                    batch_size,
                );
            },
        );

        group.bench_with_input(
            BenchmarkId::new("client_unmasked_utf8", size),
            &unmasked_frame,
            |b, frame| {
                let mut codec = Codec::new().client_mode().set_max_size(size).set_validate_utf8(true);
                b.iter_batched(
                    || frame.clone(),
                    |mut src| black_box(codec.decode(&mut src).unwrap().unwrap()),
                    batch_size,
                );
            },
        );
    }

    group.finish();
}

criterion_group!(benches, bench_encode, bench_decode);
criterion_main!(benches);
