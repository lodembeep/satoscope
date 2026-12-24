//! CRC32C, the one checksum of everything the storage engine writes.

/// CRC32C (Castagnoli), reflected. `TABLES[n][byte]` is the sum of `byte`
/// followed by `n` zero bytes, so that 8 bytes go in one step.
const TABLES: [[u32; 256]; 8] = tables();

const fn tables() -> [[u32; 256]; 8] {
    let mut tables = [[0; 256]; 8];
    let mut index = 0;
    let mut byte: u32 = 0;

    while index < 256 {
        let mut crc = byte;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0x82f6_3b78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        tables[0][index] = crc;
        index += 1;
        byte += 1;
    }

    let mut zeros = 1;
    while zeros < 8 {
        let mut index = 0;
        while index < 256 {
            let crc = tables[zeros - 1][index];
            tables[zeros][index] = (crc >> 8) ^ tables[0][(crc & 0xff) as usize];
            index += 1;
        }
        zeros += 1;
    }

    tables
}

fn part(zeros: usize, byte: u8) -> u32 {
    TABLES[zeros][usize::from(byte)]
}

/// The CRC32C of `bytes`, continuing from `crc`, the CRC32C of what came
/// before them. Start with 0.
#[must_use]
pub fn crc32c(crc: u32, bytes: &[u8]) -> u32 {
    let (steps, tail) = bytes.as_chunks::<8>();
    let mut crc = !crc;

    for &[b0, b1, b2, b3, b4, b5, b6, b7] in steps {
        let [c0, c1, c2, c3] = (crc ^ u32::from_le_bytes([b0, b1, b2, b3])).to_le_bytes();
        crc = part(7, c0)
            ^ part(6, c1)
            ^ part(5, c2)
            ^ part(4, c3)
            ^ part(3, b4)
            ^ part(2, b5)
            ^ part(1, b6)
            ^ part(0, b7);
    }

    !tail.iter().fold(crc, |crc, &byte| {
        (crc >> 8) ^ part(0, byte ^ crc.to_le_bytes()[0])
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// One byte a step, bit by bit, with no table.
    fn by_bits(crc: u32, bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!crc, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0x82f6_3b78 * (crc & 1));
            }
            crc
        })
    }

    #[test]
    fn known_value_whole_or_in_pieces() {
        assert_eq!(crc32c(0, b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(crc32c(0, b"1234"), b"56789"), 0xe306_9283);
        assert_eq!(crc32c(0, b""), 0);
    }

    proptest! {
        #[test]
        fn eight_bytes_a_step_gives_what_one_bit_a_step_gives(
            bytes in prop::collection::vec(any::<u8>(), 0..600),
            from in 0..16_usize,
            crc in any::<u32>(),
        ) {
            let bytes = &bytes[from.min(bytes.len())..];
            prop_assert_eq!(crc32c(crc, bytes), by_bits(crc, bytes));
        }
    }
}
