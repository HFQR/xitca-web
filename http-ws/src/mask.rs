//! Safe WebSocket payload masking and single-pass fused copy+mask.

use core::mem::MaybeUninit;

/// Mask/unmask a frame payload in-place.
#[inline]
pub fn apply_mask(buf: &mut [u8], mask: [u8; 4]) {
    let mask_u32 = u32::from_ne_bytes(mask);
    let (chunks, tail) = buf.as_chunks_mut::<4>();
    chunks
        .iter_mut()
        .for_each(|c| *c = (u32::from_ne_bytes(*c) ^ mask_u32).to_ne_bytes());
    tail.iter_mut().zip(mask).for_each(|(b, m)| *b ^= m);
}

/// Copy `src` into uninitialized `dst` while applying `mask` in a single pass.
///
/// # Panics
/// Panics if `dst.len() != src.len()`.
#[inline]
pub(crate) fn copy_masked(dst: &mut [MaybeUninit<u8>], src: &[u8], mask: [u8; 4]) {
    assert_eq!(dst.len(), src.len());

    let mask_u32 = u32::from_ne_bytes(mask);
    let (src_chunks, src_tail) = src.as_chunks::<4>();
    let (dst_chunks, dst_tail) = dst.as_chunks_mut::<4>();
    dst_chunks.iter_mut().zip(src_chunks).for_each(|(d, s)| {
        d.write_copy_of_slice(&(u32::from_ne_bytes(*s) ^ mask_u32).to_ne_bytes());
    });
    dst_tail.iter_mut().zip(src_tail).zip(mask).for_each(|((d, &s), m)| {
        d.write(s ^ m);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_mask_fallback(buf: &mut [u8], mask: [u8; 4]) {
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte ^= mask[i & 3];
        }
    }

    fn test_pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 37 + 13) & 0xff) as u8).collect()
    }

    #[test]
    fn test_apply_mask() {
        let mask = [0x6d, 0xb6, 0xb2, 0x80];
        let unmasked = [
            0xf3, 0x00, 0x01, 0x02, 0x03, 0x80, 0x81, 0x82, 0xff, 0xfe, 0x00, 0x17, 0x74, 0xf9, 0x12, 0x03,
        ];

        for data_len in 0..=unmasked.len() {
            let unmasked = &unmasked[0..data_len];
            for off in 0..=3 {
                if unmasked.len() < off {
                    continue;
                }
                let mut expected = unmasked.to_vec();
                apply_mask_fallback(&mut expected[off..], mask);

                let mut masked = unmasked.to_vec();
                apply_mask(&mut masked[off..], mask);
                assert_eq!(masked, expected);
            }
        }
    }

    #[test]
    fn exhaustive_apply_mask_and_copy_masked_lengths_and_offsets() {
        let mask = [0x6d, 0xb6, 0xb2, 0x80];
        let src_backing = test_pattern(63 + 257);

        for len in 0..=257 {
            for src_off in 0..=63 {
                let src = &src_backing[src_off..src_off + len];

                let mut expected = src.to_vec();
                apply_mask_fallback(&mut expected, mask);

                let mut in_place_backing = src_backing[..src_off + len].to_vec();
                apply_mask(&mut in_place_backing[src_off..], mask);
                assert_eq!(
                    &in_place_backing[src_off..],
                    expected.as_slice(),
                    "apply_mask len={len} off={src_off}"
                );

                let dst_off = (src_off * 7 + len) & 63;
                let mut dst_backing = vec![MaybeUninit::new(0xAAu8); dst_off + len];
                copy_masked(&mut dst_backing[dst_off..dst_off + len], src, mask);
                let actual: Vec<u8> = dst_backing[dst_off..dst_off + len]
                    .iter()
                    .map(|b| unsafe { b.assume_init() })
                    .collect();
                assert_eq!(
                    actual, expected,
                    "copy_masked len={len} src_off={src_off} dst_off={dst_off}"
                );
            }
        }
    }
}
