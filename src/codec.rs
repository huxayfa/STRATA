//! Little-endian encoding helpers for on-disk structures.
//!
//! All parsers operate on fixed-size in-memory blocks, but these helpers are
//! written so that an out-of-bounds offset returns `None` instead of panicking,
//! which keeps hostile-image handling straightforward.

/// Read a little-endian `u16` at `off`, or `None` if out of bounds.
pub fn get_u16(buf: &[u8], off: usize) -> Option<u16> {
    let end = off.checked_add(2)?;
    let bytes: [u8; 2] = buf.get(off..end)?.try_into().ok()?;
    Some(u16::from_le_bytes(bytes))
}

/// Read a little-endian `u32` at `off`, or `None` if out of bounds.
pub fn get_u32(buf: &[u8], off: usize) -> Option<u32> {
    let end = off.checked_add(4)?;
    let bytes: [u8; 4] = buf.get(off..end)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

/// Read a little-endian `u64` at `off`, or `None` if out of bounds.
pub fn get_u64(buf: &[u8], off: usize) -> Option<u64> {
    let end = off.checked_add(8)?;
    let bytes: [u8; 8] = buf.get(off..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

/// Write a little-endian `u16` at `off`.
pub fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

/// Write a little-endian `u32` at `off`.
pub fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// Write a little-endian `u64` at `off`.
pub fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// True if every byte in `buf[from..to]` is zero.
pub fn is_zero_range(buf: &[u8], from: usize, to: usize) -> bool {
    match buf.get(from..to) {
        Some(slice) => slice.iter().all(|&b| b == 0),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_bounds() {
        let mut buf = [0u8; 16];
        put_u16(&mut buf, 0, 0x1234);
        put_u32(&mut buf, 2, 0xDEAD_BEEF);
        put_u64(&mut buf, 8, 0x0102_0304_0506_0708);
        assert_eq!(get_u16(&buf, 0), Some(0x1234));
        assert_eq!(get_u32(&buf, 2), Some(0xDEAD_BEEF));
        assert_eq!(get_u64(&buf, 8), Some(0x0102_0304_0506_0708));
        assert_eq!(get_u16(&buf, 15), None);
        assert_eq!(get_u32(&buf, 14), None);
        assert_eq!(get_u64(&buf, 9), None);
        assert_eq!(get_u64(&buf, usize::MAX), None);
        assert_eq!(get_u32(&buf, usize::MAX - 1), None);
    }

    #[test]
    fn zero_range() {
        let buf = [0u8; 8];
        assert!(is_zero_range(&buf, 0, 8));
        assert!(!is_zero_range(&buf, 0, 9));
        assert!(!is_zero_range(&buf, 5, 2));
    }
}
