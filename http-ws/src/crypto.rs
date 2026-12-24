//! minimal crypto primitives needed by the websocket protocol.
//!
//! the handshake needs exactly one hash (`sha1(key ++ GUID)`), two fixed size base64
//! encodings and a few random bytes per frame. depending on the `sha1`, `base64` and
//! `rand` crates for this pulls the whole RustCrypto `digest` and `rand` dependency trees
//! into the workspace, so minimal implementations live here instead. only `getrandom` is
//! kept as it is the portable interface to the operating system entropy source.

/// SHA-1 as specified by [RFC 3174].
///
/// only used to derive the `Sec-WebSocket-Accept` header from a client offered key. that
/// derivation is a fixed protocol handshake and carries no secrecy requirement of its own,
/// SHA-1's collision weakness is not relevant to it.
///
/// [RFC 3174]: https://www.rfc-editor.org/rfc/rfc3174
pub(crate) struct Sha1 {
    state: [u32; 5],
    /// buffer for the current partial 64 byte block.
    block: [u8; 64],
    /// total message length in bytes. doubles as the index into `block` via `% 64`.
    len: u64,
}

impl Sha1 {
    pub(crate) const fn new() -> Self {
        Self {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            block: [0; 64],
            len: 0,
        }
    }

    pub(crate) fn update(&mut self, mut input: &[u8]) {
        let mut idx = (self.len % 64) as usize;
        self.len += input.len() as u64;

        // top off the partial block first. bail out early when it is still not full.
        if idx > 0 {
            let n = core::cmp::min(64 - idx, input.len());
            self.block[idx..idx + n].copy_from_slice(&input[..n]);
            input = &input[n..];
            idx += n;
            if idx < 64 {
                return;
            }
            let block = self.block;
            self.compress(&block);
        }

        let (blocks, rem) = input.as_chunks::<64>();
        for block in blocks {
            self.compress(block);
        }

        self.block[..rem.len()].copy_from_slice(rem);
    }

    pub(crate) fn finalize(mut self) -> [u8; 20] {
        // message is padded with a 0x80 byte, zeroes up to 56 bytes mod 64 and the big
        // endian bit length. worst case padding is 63 + 8 bytes so 72 is always enough.
        let bit_len = self.len * 8;
        let idx = (self.len % 64) as usize;
        let pad_len = if idx < 56 { 56 - idx } else { 120 - idx };

        let mut pad = [0; 72];
        pad[0] = 0x80;
        pad[pad_len..pad_len + 8].copy_from_slice(&bit_len.to_be_bytes());
        self.update(&pad[..pad_len + 8]);

        debug_assert_eq!(self.len % 64, 0, "padded message must be block aligned");

        let mut out = [0; 20];
        for (chunk, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *chunk = word.to_be_bytes();
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 80];
        for (word, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_be_bytes(*chunk);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let [mut a, mut b, mut c, mut d, mut e] = self.state;

        for (i, &w) in w.iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5A827999),
                20..40 => (b ^ c ^ d, 0x6ED9EBA1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }

        for (state, add) in self.state.iter_mut().zip([a, b, c, d, e]) {
            *state = state.wrapping_add(add);
        }
    }
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// standard base64 alphabet with padding. `OUT` must be the exact encoded length of `IN`,
/// which is checked at compile time.
pub(crate) fn base64<const IN: usize, const OUT: usize>(input: &[u8; IN]) -> [u8; OUT] {
    const {
        assert!(OUT == IN.div_ceil(3) * 4, "OUT must be the base64 encoded length of IN");
    }

    /// index the alphabet with the `idx`th six bit group of `n`, counting from the top of
    /// the 24 bit group.
    const fn sextet(n: u32, idx: u32) -> u8 {
        B64[(n >> (18 - idx * 6)) as usize & 0x3f]
    }

    // trailing bytes of a non multiple of 3 input keep the '=' they are initialized with.
    let mut out = [b'='; OUT];

    // every whole three byte group becomes four characters. the const assert above
    // guarantees `out` divides evenly, so `quads` has no remainder of its own.
    let (groups, rem) = input.as_chunks::<3>();
    let (quads, _) = out.as_chunks_mut::<4>();

    for (group, quad) in groups.iter().zip(&mut *quads) {
        let n = u32::from_be_bytes([0, group[0], group[1], group[2]]);
        *quad = [sextet(n, 0), sextet(n, 1), sextet(n, 2), sextet(n, 3)];
    }

    // a trailing one or two bytes encode to two or three characters, the rest stays '='.
    if let Some(quad) = quads.get_mut(groups.len()) {
        match *rem {
            [a] => {
                let n = u32::from_be_bytes([0, a, 0, 0]);
                [quad[0], quad[1]] = [sextet(n, 0), sextet(n, 1)];
            }
            [a, b] => {
                let n = u32::from_be_bytes([0, a, b, 0]);
                [quad[0], quad[1], quad[2]] = [sextet(n, 0), sextet(n, 1), sextet(n, 2)];
            }
            _ => {}
        }
    }

    out
}

const CHACHA_CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

const CHACHA_ROUNDS: [[usize; 4]; 8] = [
    // column rounds
    [0, 4, 8, 12],
    [1, 5, 9, 13],
    [2, 6, 10, 14],
    [3, 7, 11, 15],
    // diagonal rounds
    [0, 5, 10, 15],
    [1, 6, 11, 12],
    [2, 7, 8, 13],
    [3, 4, 9, 14],
];

/// ChaCha quarter round on 4 state words.
#[inline(always)]
fn quarter_round(state: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(16);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(12);

    state[a] = state[a].wrapping_add(state[b]);
    state[d] = (state[d] ^ state[a]).rotate_left(8);

    state[c] = state[c].wrapping_add(state[d]);
    state[b] = (state[b] ^ state[c]).rotate_left(7);
}

/// ChaCha core block function using the RFC 8439 state matrix layout.
#[inline]
fn chacha_block<const DOUBLE_ROUNDS: usize>(state: [u32; 16]) -> [u8; 64] {
    let mut x = state;
    for _ in 0..DOUBLE_ROUNDS {
        for [a, b, c, d] in CHACHA_ROUNDS {
            quarter_round(&mut x, a, b, c, d);
        }
    }

    let mut out = [0u8; 64];
    out.as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(x)
        .zip(state)
        .for_each(|((chunk, word), init)| *chunk = word.wrapping_add(init).to_le_bytes());
    out
}

/// Thread-local ChaCha12 CSPRNG seeded once from the operating system entropy source.
///
/// `state` holds the RFC 8439 matrix: constants (`0..4`), 256-bit key (`4..12`),
/// 32-bit block counter (`12`), and 96-bit nonce (`13..16`). `state[0] == 0` marks
/// an unseeded instance.
struct ChaChaRng {
    state: [u32; 16],
    buf: [u8; 64],
    pos: usize,
}

impl ChaChaRng {
    const fn new() -> Self {
        Self {
            state: [0; 16],
            buf: [0; 64],
            pos: 64,
        }
    }

    #[cold]
    fn reseed(&mut self) {
        let mut seed = [0u8; 44];
        getrandom::fill(&mut seed).expect("operating system entropy source is unavailable");
        let mut words = seed.as_chunks::<4>().0.iter().map(|&c| u32::from_le_bytes(c));

        self.state[..4].copy_from_slice(&CHACHA_CONSTANTS);
        self.state[4..12]
            .iter_mut()
            .zip(words.by_ref())
            .for_each(|(dst, src)| *dst = src);
        self.state[12] = 0;
        self.state[13..16]
            .iter_mut()
            .zip(words)
            .for_each(|(dst, src)| *dst = src);
        seed.fill(0);
        self.pos = 64;
    }

    #[inline(never)]
    fn refill(&mut self) {
        if self.state[0] == 0 || self.state[12] == u32::MAX {
            self.reseed();
        }
        self.buf = chacha_block::<6>(self.state);
        self.state[12] += 1;
        self.pos = 0;
    }

    fn draw<const N: usize>(&mut self) -> [u8; N] {
        const {
            assert!(N <= 64, "requested more random bytes than a single ChaCha block holds");
        }

        if self.pos + N > 64 {
            self.refill();
        }

        let taken = &mut self.buf[self.pos..self.pos + N];
        let mut out = [0; N];
        out.copy_from_slice(taken);
        taken.fill(0);
        self.pos += N;
        out
    }
}

std::thread_local! {
    /// starts unseeded so the first draw seeds from the OS once and refills in userspace.
    static RNG: core::cell::RefCell<ChaChaRng> = const {
        core::cell::RefCell::new(ChaChaRng::new())
    };
}

/// `N` random bytes directly from the operating system CSPRNG.
///
/// Used for one-time handshake keys (`Sec-WebSocket-Key`).
pub(crate) fn random_os<const N: usize>() -> [u8; N] {
    let mut out = [0; N];
    getrandom::fill(&mut out).expect("operating system entropy source is unavailable");
    out
}

/// `N` cryptographically unpredictable random bytes from the thread-local ChaCha12 CSPRNG.
///
/// Seeded once per thread from the OS CSPRNG via `getrandom::fill`, then refilled in
/// userspace (64 bytes per ChaCha12 block, zero syscalls on the per-frame masking hot path).
pub(crate) fn random<const N: usize>() -> [u8; N] {
    RNG.with_borrow_mut(|rng| rng.draw::<N>())
}

#[cfg(test)]
mod test {
    use super::*;

    fn sha1(input: &[u8]) -> [u8; 20] {
        let mut hasher = Sha1::new();
        hasher.update(input);
        hasher.finalize()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha1_rfc3174_vectors() {
        // test vectors from RFC 3174 section 7.3.
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hex(&sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            hex(&sha1(&[b'a'; 1_000_000])),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
        assert_eq!(
            hex(&sha1(
                &b"0123456701234567012345670123456701234567012345670123456701234567".repeat(10)
            )),
            "dea356a2cddd90c7a7ecedc5ebb563934f460452"
        );
    }

    #[test]
    fn sha1_empty() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    /// every length around the 56/64 byte padding boundaries must agree with a single
    /// shot hash, and splitting the same input at any point must not change the digest.
    #[test]
    fn sha1_block_boundaries_and_split_updates() {
        let data = (0..200u32).map(|i| i as u8).collect::<Vec<_>>();

        // reference digests generated for each prefix length by the one shot path.
        for len in 0..data.len() {
            let input = &data[..len];
            let expected = sha1(input);

            for split in 0..=len {
                let mut hasher = Sha1::new();
                hasher.update(&input[..split]);
                hasher.update(&input[split..]);
                assert_eq!(hasher.finalize(), expected, "len {len} split at {split}");
            }
        }
    }

    #[test]
    fn sha1_many_small_updates() {
        let data = (0..500u32).map(|i| i as u8).collect::<Vec<_>>();
        let mut hasher = Sha1::new();
        for byte in &data {
            hasher.update(&[*byte]);
        }
        assert_eq!(hasher.finalize(), sha1(&data));
    }

    #[test]
    fn base64_rfc4648_vectors() {
        // test vectors from RFC 4648 section 10. one per input length mod 3.
        assert_eq!(&base64::<1, 4>(b"f"), b"Zg==");
        assert_eq!(&base64::<2, 4>(b"fo"), b"Zm8=");
        assert_eq!(&base64::<3, 4>(b"foo"), b"Zm9v");
        assert_eq!(&base64::<4, 8>(b"foob"), b"Zm9vYg==");
        assert_eq!(&base64::<5, 8>(b"fooba"), b"Zm9vYmE=");
        assert_eq!(&base64::<6, 8>(b"foobar"), b"Zm9vYmFy");
    }

    /// the two sizes the handshake actually uses: a 20 byte sha1 digest and a 16 byte nonce.
    #[test]
    fn base64_handshake_sizes() {
        assert_eq!(&base64::<20, 28>(&[0xff; 20]), b"//////////////////////////8=");
        assert_eq!(&base64::<16, 24>(&[0; 16]), b"AAAAAAAAAAAAAAAAAAAAAA==");
    }

    /// exercises the whole alphabet including the `+` and `/` characters.
    #[test]
    fn base64_full_alphabet() {
        let mut input = [0u8; 48];
        for (i, b) in input.iter_mut().enumerate() {
            *b = (i * 5 + i / 3) as u8;
        }
        let encoded = base64::<48, 64>(&input);
        assert!(encoded.iter().all(|b| B64.contains(b)));
    }

    fn chacha_state(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u32; 16] {
        let mut state = [0u32; 16];
        state[..4].copy_from_slice(&CHACHA_CONSTANTS);
        state[4..12]
            .iter_mut()
            .zip(key.as_chunks::<4>().0)
            .for_each(|(w, c)| *w = u32::from_le_bytes(*c));
        state[12] = counter;
        state[13..16]
            .iter_mut()
            .zip(nonce.as_chunks::<4>().0)
            .for_each(|(w, c)| *w = u32::from_le_bytes(*c));
        state
    }

    #[test]
    fn chacha12_tc1_vector() {
        // draft-strombergson-chacha-test-vectors TC1: 256-bit all-zero key, counter=0, all-zero nonce, 12 rounds.
        let out = chacha_block::<6>(chacha_state(&[0; 32], 0, &[0; 12]));
        assert_eq!(
            hex(&out),
            concat!(
                "9bf49a6a0755f953811fce125f2683d5",
                "0429c3bb49e074147e0089a52eae155f",
                "0564f879d27ae3c02ce82834acfa8c79",
                "3a629f2ca0de6919610be82f411326be",
            )
        );
    }

    #[test]
    fn chacha20_rfc8439_section_2_3_2_vector() {
        // RFC 8439 Section 2.3.2 block test vector exercises all key, counter, and nonce positions.
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let nonce = [0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x4a, 0x00, 0x00, 0x00, 0x00];

        let out = chacha_block::<10>(chacha_state(&key, 1, &nonce));
        assert_eq!(
            hex(&out),
            concat!(
                "10f1e7e4d13b5915500fdd1fa32071c4",
                "c7d1f4c733c068030422aa9ac3d46c4e",
                "d2826446079faa0914c2d705d98b02a2",
                "b5129cd1de164eb9cbd083e8a2503c4e",
            )
        );
    }

    #[test]
    fn chacha_rng_reseeds_on_counter_limit() {
        let mut rng = ChaChaRng::new();
        let _ = rng.draw::<4>();
        assert_eq!(&rng.state[..4], &CHACHA_CONSTANTS);
        assert_eq!(rng.state[12], 1);

        let old_state = rng.state;
        rng.state[12] = u32::MAX;
        rng.pos = 64;

        let _ = rng.draw::<4>();
        assert_eq!(rng.state[12], 1);
        assert!(rng.state[4..12] != old_state[4..12] || rng.state[13..16] != old_state[13..16]);
    }

    #[test]
    fn random_is_not_constant() {
        // 10,000 draws of 4-byte masking keys (625 ChaCha12 block refills).
        let mut seen = std::collections::HashSet::with_capacity(10_000);
        for _ in 0..10_000 {
            seen.insert(random::<4>());
        }
        assert!(seen.len() >= 9_990, "masking keys repeat far too often: {}", seen.len());

        let mut seen = std::collections::HashSet::new();
        for _ in 0..100 {
            seen.insert(random::<16>());
        }
        assert_eq!(seen.len(), 100);

        let mut seen_os = std::collections::HashSet::new();
        for _ in 0..100 {
            seen_os.insert(random_os::<16>());
        }
        assert_eq!(seen_os.len(), 100);
    }
}
