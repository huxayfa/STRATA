//! CRC32C (Castagnoli), table-driven, no dependencies.
//!
//! STRATA uses CRC32C for structural integrity of metadata blocks and journal
//! records. A checksum detects accidental corruption (bit flips, torn writes,
//! truncation). It is **not** an authenticator: anyone who can modify the image
//! can recompute a valid checksum. See `docs/threat-model.md`.

const POLY: u32 = 0x82F6_3B78;

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                POLY ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = make_table();

/// Compute CRC32C over `data` (initial value 0, final XOR).
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

/// Continue a CRC32C computation. `crc32c_update(0, data) == crc32c(data)` and
/// `crc32c_update(crc32c(a), b) == crc32c(a ++ b)`.
pub fn crc32c_update(prev: u32, data: &[u8]) -> u32 {
    let mut crc = !prev;
    for &byte in data {
        crc = TABLE[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_check_vector() {
        // RFC 3720 / iSCSI check value for "123456789" is 0xE3069283.
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn empty_and_zero_blocks() {
        assert_eq!(crc32c(b""), 0);
        let zeros = [0u8; 32];
        assert_eq!(crc32c(&zeros), 0x8A91_36AA);
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
        let one = crc32c(&data);
        let mut c = 0;
        for chunk in data.chunks(37) {
            c = crc32c_update(c, chunk);
        }
        assert_eq!(c, one);
    }

    #[test]
    fn single_bit_flips_are_detected() {
        let data: Vec<u8> = (0..512u32).map(|i| (i * 7 + 3) as u8).collect();
        let base = crc32c(&data);
        for i in 0..data.len() {
            let mut d = data.clone();
            d[i] ^= 1 << (i % 8);
            assert_ne!(crc32c(&d), base);
        }
    }
}
