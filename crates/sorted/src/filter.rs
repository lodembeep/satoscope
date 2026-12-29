//! A Bloom filter over the entries of one file: its keys, or for `threads`
//! its addresses. What the filter does not have is never in the file. All the bits of a key are in one 64 byte block, so a check
//! touches one cache line.

/// Bits of filter for each key.
pub(crate) const BITS_PER_KEY: u64 = 14;
/// Bits set for each key.
const PROBES: u32 = 8;
const BLOCK: usize = 64;

/// The finalizer of splitmix64.
fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

/// The hash of a key's bytes. Files depend on it, so it never changes.
pub(crate) fn hash(key: &[u8]) -> u64 {
    key.chunks(8).fold(0x9e37_79b9_7f4a_7c15, |hash, chunk| {
        let mut word = [0; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        mix(hash ^ u64::from_le_bytes(word))
    })
}

/// Byte and mask of each bit of `hash` in a filter of `length` bytes.
fn bits(hash: u64, length: usize) -> impl Iterator<Item = (usize, u8)> {
    let blocks = (length / BLOCK) as u64;
    let block = usize::try_from(((hash >> 32) * blocks) >> 32).unwrap_or(0) * BLOCK;
    let second = mix(hash);
    let start = second & 511;
    let step = (second >> 32) | 1;
    (0..u64::from(PROBES)).map(move |probe| {
        let bit = (start + probe * step) % 512;
        (
            block + usize::from(bit.to_le_bytes()[0] / 8) + usize::from(bit >= 256) * 32,
            1 << (bit % 8),
        )
    })
}

/// Bytes of the filter of `keys` keys.
pub(crate) fn size(keys: u64) -> u64 {
    (keys * BITS_PER_KEY).div_ceil(8 * BLOCK as u64).max(1) * BLOCK as u64
}

/// The filter of `count` entries, with room kept for a checksum after it.
pub(crate) fn build(count: u64, hashes: impl Iterator<Item = u64>) -> Vec<u8> {
    let length = usize::try_from(size(count)).unwrap_or(usize::MAX);
    let mut filter = Vec::with_capacity(length.saturating_add(size_of::<u32>()));
    filter.resize(length, 0);
    for hash in hashes {
        for (byte, mask) in bits(hash, length) {
            filter[byte] |= mask;
        }
    }
    filter
}

/// Whether the key of `hash` may be in the file.
pub(crate) fn may_hold(filter: &[u8], hash: u64) -> bool {
    bits(hash, filter.len()).all(|(byte, mask)| filter[byte] & mask != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_key_is_missed_and_few_others_pass() {
        // Keys that differ in few bytes, as ids and output numbers do.
        let key = |number: u32| {
            let mut key = [7; 36];
            key[32..].copy_from_slice(&number.to_be_bytes());
            hash(&key)
        };
        for count in [1, 1000, 100_000] {
            let filter = build(u64::from(count), (0..count).map(key));
            assert!((0..count).all(|n| may_hold(&filter, key(n))));
            let passed = (count..count + 100_000)
                .filter(|&n| may_hold(&filter, key(n)))
                .count();
            assert!(passed < 600, "{passed} of 100000 passed with {count} keys");
        }
    }
}
