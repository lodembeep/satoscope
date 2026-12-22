//! CRC32C, the one checksum of everything the storage engine writes.

/// CRC32C (Castagnoli), reflected.
const TABLE: [u32; 256] = table();

const fn table() -> [u32; 256] {
    let mut table = [0; 256];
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
        table[index] = crc;
        index += 1;
        byte += 1;
    }

    table
}

/// The CRC32C of `bytes`, continuing from `crc`, the CRC32C of what came
/// before them. Start with 0.
#[must_use]
pub fn crc32c(crc: u32, bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!crc, |crc, &byte| {
        (crc >> 8) ^ TABLE[usize::from(byte ^ crc.to_le_bytes()[0])]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_value_whole_or_in_pieces() {
        assert_eq!(crc32c(0, b"123456789"), 0xe306_9283);
        assert_eq!(crc32c(crc32c(0, b"1234"), b"56789"), 0xe306_9283);
        assert_eq!(crc32c(0, b""), 0);
    }
}
