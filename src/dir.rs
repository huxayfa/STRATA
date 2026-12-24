//! Linear directory entry encoding.
//!
//! A directory block is a sequence of variable-length records that exactly
//! covers the 4096-byte block:
//!
//! ```text
//! offset  size  field
//! 0       4     inode number (0 = free record)
//! 4       2     rec_len (total record length, multiple of 4, >= 8)
//! 6       1     name_len (0..=255)
//! 7       1     file_type (0 for free records, 1 file, 2 dir)
//! 8       ...   name bytes
//! ...     ...   zero padding up to rec_len
//! ```
//!
//! Validation is strict: every name byte padding must be zero, so `fsck` can
//! detect corruption inside unused bytes and the writer always zeroes them.

use crate::codec::{get_u16, get_u32, put_u16, put_u32};
use crate::device::Block;
use crate::error::{Error, Result};
use crate::inode::{TYPE_DIR, TYPE_FILE};

/// Directory entry type for regular files.
pub const FT_FILE: u8 = 1;
/// Directory entry type for directories.
pub const FT_DIR: u8 = 2;
/// Maximum name length in bytes.
pub const MAX_NAME_LEN: usize = 255;
/// Size of the fixed entry header.
pub const DIR_HEADER_LEN: usize = 8;
/// Minimum record length (empty name).
pub const DIR_MIN_REC_LEN: usize = 8;

/// Map an inode type to the directory entry type stored for it.
pub fn ftype_from_itype(itype: u16) -> Option<u8> {
    match itype {
        TYPE_FILE => Some(FT_FILE),
        TYPE_DIR => Some(FT_DIR),
        _ => None,
    }
}

/// Round up to a multiple of 4.
pub fn align4(n: usize) -> usize {
    (n + 3) & !3
}

/// Record length needed for a name of `name_len` bytes.
pub fn needed_rec_len(name_len: usize) -> usize {
    align4(DIR_HEADER_LEN + name_len)
}

/// Validate a user-supplied name (not "." or "..", no `/` or NUL, 1..=255 bytes).
pub fn validate_user_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name == b"." || name == b".." {
        return Err(Error::InvalidName);
    }
    if name.len() > MAX_NAME_LEN {
        return Err(Error::NameTooLong);
    }
    if name.contains(&b'/') || name.contains(&0) {
        return Err(Error::InvalidName);
    }
    Ok(())
}

/// A decoded directory record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Inode number; 0 for a free record.
    pub ino: u32,
    pub ftype: u8,
    pub name: String,
    /// Byte offset of the record inside the block.
    pub offset: usize,
    /// Total record length (`rec_len`).
    pub rec_len: usize,
}

/// Strictly parse all records in a directory block.
pub fn parse_dir_block(block: &Block) -> Result<Vec<DirEntry>> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while off < block.len() {
        let bad = |m: &str| Error::Corrupt(format!("directory block offset {off}: {m}"));
        if off + DIR_HEADER_LEN > block.len() {
            return Err(bad("truncated record header"));
        }
        let ino = get_u32(block, off).ok_or_else(|| bad("truncated inode"))?;
        let rec_len = get_u16(block, off + 4).ok_or_else(|| bad("truncated rec_len"))? as usize;
        let name_len = block[off + 6] as usize;
        let ftype = block[off + 7];
        if rec_len < DIR_MIN_REC_LEN || rec_len % 4 != 0 || off + rec_len > block.len() {
            return Err(bad("invalid rec_len"));
        }
        if ino == 0 {
            if name_len != 0 || ftype != 0 {
                return Err(bad("free record has non-zero name_len or type"));
            }
            if block[off + DIR_HEADER_LEN..off + rec_len]
                .iter()
                .any(|&b| b != 0)
            {
                return Err(bad("free record has non-zero payload"));
            }
            out.push(DirEntry {
                ino,
                ftype,
                name: String::new(),
                offset: off,
                rec_len,
            });
        } else {
            if name_len == 0 || name_len > MAX_NAME_LEN {
                return Err(bad("invalid name_len"));
            }
            if needed_rec_len(name_len) > rec_len {
                return Err(bad("record too small for name"));
            }
            if ftype != FT_FILE && ftype != FT_DIR {
                return Err(bad("invalid file type"));
            }
            let name_bytes = &block[off + DIR_HEADER_LEN..off + DIR_HEADER_LEN + name_len];
            if name_bytes.contains(&0) || name_bytes.contains(&b'/') {
                return Err(bad("name contains NUL or slash"));
            }
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| bad("name is not valid UTF-8"))?
                .to_string();
            if block[off + DIR_HEADER_LEN + name_len..off + rec_len]
                .iter()
                .any(|&b| b != 0)
            {
                return Err(bad("non-zero padding after name"));
            }
            out.push(DirEntry {
                ino,
                ftype,
                name,
                offset: off,
                rec_len,
            });
        }
        off += rec_len;
    }
    Ok(out)
}

fn write_record(block: &mut Block, off: usize, rec_len: usize, ino: u32, ftype: u8, name: &[u8]) {
    block[off..off + rec_len].fill(0);
    put_u32(block, off, ino);
    put_u16(block, off + 4, rec_len as u16);
    block[off + 6] = name.len() as u8;
    block[off + 7] = ftype;
    block[off + DIR_HEADER_LEN..off + DIR_HEADER_LEN + name.len()].copy_from_slice(name);
}

/// Write a free record covering `rec_len` bytes at `off`.
fn write_free_record(block: &mut Block, off: usize, rec_len: usize) {
    block[off..off + rec_len].fill(0);
    put_u32(block, off, 0);
    put_u16(block, off + 4, rec_len as u16);
}

/// Build the initial block of a new directory containing `.` and `..`.
pub fn build_initial_dir_block(self_ino: u32, parent_ino: u32) -> Block {
    let mut block = [0u8; crate::device::BLOCK_SIZE];
    let len = block.len();
    write_record(&mut block, 0, 12, self_ino, FT_DIR, b".");
    write_record(&mut block, 12, len - 12, parent_ino, FT_DIR, b"..");
    block
}

/// Find a named entry in a parsed block list.
pub fn find_entry<'a>(entries: &'a [DirEntry], name: &str) -> Option<&'a DirEntry> {
    entries.iter().find(|e| e.ino != 0 && e.name == name)
}

/// Result of inserting an entry into a directory block.
#[derive(Debug, PartialEq, Eq)]
pub enum InsertResult {
    /// Inserted into the block; the block must be written back.
    Inserted,
    /// No room in this block.
    NoSpace,
}

/// Insert an entry into a directory block if there is room.
///
/// The block must already be a valid directory block (parsed by
/// [`parse_dir_block`]). Space is taken from a free record or from the slack
/// of an existing record. Returns [`Error::Exists`] if the name is present.
pub fn insert_entry_in_block(
    block: &mut Block,
    name: &str,
    ino: u32,
    ftype: u8,
) -> Result<InsertResult> {
    if validate_user_name(name.as_bytes()).is_err() {
        return Err(Error::InvalidName);
    }
    let needed = needed_rec_len(name.len());
    // First pass: reject duplicates.
    let mut off = 0usize;
    while off < block.len() {
        let rec_len = get_u16(block, off + 4)
            .ok_or_else(|| Error::Corrupt("directory block truncated".into()))?
            as usize;
        let e_ino = get_u32(block, off).unwrap_or(0);
        let nlen = block[off + 6] as usize;
        if rec_len < DIR_MIN_REC_LEN || rec_len % 4 != 0 || off + rec_len > block.len() {
            return Err(Error::Corrupt("invalid directory rec_len".into()));
        }
        if e_ino != 0 && nlen == name.len() && &block[off + 8..off + 8 + nlen] == name.as_bytes() {
            return Err(Error::Exists);
        }
        off += rec_len;
    }
    // Second pass: find room.
    let mut off = 0usize;
    while off < block.len() {
        let rec_len = get_u16(block, off + 4)
            .ok_or_else(|| Error::Corrupt("directory block truncated".into()))?
            as usize;
        let e_ino = get_u32(block, off).unwrap_or(0);
        if e_ino == 0 {
            if rec_len >= needed {
                let leftover = rec_len - needed;
                if leftover >= DIR_MIN_REC_LEN {
                    write_record(block, off, needed, ino, ftype, name.as_bytes());
                    write_free_record(block, off + needed, leftover);
                } else {
                    write_record(block, off, rec_len, ino, ftype, name.as_bytes());
                }
                return Ok(InsertResult::Inserted);
            }
        } else {
            let name_len = block[off + 6] as usize;
            let actual = needed_rec_len(name_len);
            if rec_len >= actual + needed {
                // Shrink existing record to its actual size.
                let new_rec = get_u16(block, off + 4).unwrap_or(0) as usize;
                debug_assert_eq!(new_rec, rec_len);
                put_u16(block, off + 4, actual as u16);
                let slot = rec_len - actual;
                let leftover = slot - needed;
                if leftover >= DIR_MIN_REC_LEN {
                    write_record(block, off + actual, needed, ino, ftype, name.as_bytes());
                    write_free_record(block, off + actual + needed, leftover);
                } else {
                    write_record(block, off + actual, slot, ino, ftype, name.as_bytes());
                }
                return Ok(InsertResult::Inserted);
            }
        }
        off += rec_len;
    }
    Ok(InsertResult::NoSpace)
}

/// Remove the named entry from a directory block. Returns `Ok(true)` if the
/// entry was present and removed, `Ok(false)` if the name was not found.
/// `"."` and `".."` can never be removed through this function.
pub fn remove_entry_from_block(block: &mut Block, name: &str) -> Result<bool> {
    if name == "." || name == ".." || validate_user_name(name.as_bytes()).is_err() {
        return Err(Error::InvalidName);
    }
    let entries = parse_dir_block(block)?;
    let Some(target) = entries.iter().find(|e| e.ino != 0 && e.name == name) else {
        return Ok(false);
    };
    let start = target.offset;
    let len = target.rec_len;
    if start == 0 {
        // If the following record is also free, coalesce into one free record.
        let next = entries.iter().find(|e| e.offset == start + len);
        match next {
            Some(n) if n.ino == 0 => write_free_record(block, 0, len + n.rec_len),
            _ => write_free_record(block, 0, len),
        }
    } else {
        // Merge into the previous record by growing its rec_len over this one.
        let prev = entries
            .iter()
            .rev()
            .find(|e| e.offset + e.rec_len == start)
            .ok_or_else(|| Error::Corrupt("directory records do not tile the block".into()))?;
        let new_len = prev.rec_len + len;
        put_u16(block, prev.offset + 4, new_len as u16);
        block[start..start + len].fill(0);
    }
    Ok(true)
}

/// Write a contiguous zeroed block as a directory block containing only the
/// entry `(name, ino, ftype)` with the rest as a free record.
pub fn single_entry_block(name: &str, ino: u32, ftype: u8) -> Result<Block> {
    validate_user_name(name.as_bytes())?;
    let mut block = [0u8; crate::device::BLOCK_SIZE];
    let needed = needed_rec_len(name.len());
    write_record(&mut block, 0, needed, ino, ftype, name.as_bytes());
    let len = block.len();
    if needed < len {
        write_free_record(&mut block, needed, len - needed);
    }
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::BLOCK_SIZE;

    #[test]
    fn initial_dir_block_parses() {
        let b = build_initial_dir_block(1, 1);
        let e = parse_dir_block(&b).unwrap();
        assert_eq!(e.len(), 2);
        assert_eq!(e[0].name, ".");
        assert_eq!(e[0].ino, 1);
        assert_eq!(e[0].rec_len, 12);
        assert_eq!(e[1].name, "..");
        assert_eq!(e[1].rec_len, BLOCK_SIZE - 12);
        assert!(find_entry(&e, ".").is_some());
        assert!(find_entry(&e, "missing").is_none());
    }

    #[test]
    fn names_validation() {
        assert!(validate_user_name(b"abc").is_ok());
        assert!(validate_user_name(&[b'x'; 255]).is_ok());
        assert_eq!(validate_user_name(&[b'x'; 256]), Err(Error::NameTooLong));
        assert_eq!(validate_user_name(b""), Err(Error::InvalidName));
        assert_eq!(validate_user_name(b"."), Err(Error::InvalidName));
        assert_eq!(validate_user_name(b".."), Err(Error::InvalidName));
        assert_eq!(validate_user_name(b"a/b"), Err(Error::InvalidName));
        assert_eq!(validate_user_name(b"a\0b"), Err(Error::InvalidName));
    }

    #[test]
    fn insert_find_remove_cycle() {
        let mut b = build_initial_dir_block(1, 1);
        assert_eq!(
            insert_entry_in_block(&mut b, "a", 2, FT_FILE).unwrap(),
            InsertResult::Inserted
        );
        assert_eq!(
            insert_entry_in_block(&mut b, "a", 3, FT_FILE),
            Err(Error::Exists)
        );
        assert_eq!(
            insert_entry_in_block(&mut b, ".", 3, FT_FILE),
            Err(Error::InvalidName)
        );
        let e = parse_dir_block(&b).unwrap();
        assert_eq!(find_entry(&e, "a").unwrap().ino, 2);
        // Remove the middle entry: merged into ".".
        let mut b2 = b;
        assert!(remove_entry_from_block(&mut b2, "a").unwrap());
        assert!(!remove_entry_from_block(&mut b2, "a").unwrap());
        let e2 = parse_dir_block(&b2).unwrap();
        assert_eq!(e2.len(), 3);
        // "a" followed "..", so removing it grows ".." over "a"'s record; the
        // free tail record after the old insertion point remains separate.
        assert_eq!(e2[0].name, ".");
        assert_eq!(e2[0].rec_len, 12);
        assert_eq!(e2[1].name, "..");
        assert_eq!(e2[1].rec_len, 24);
        assert_eq!(e2[2].ino, 0);
        assert_eq!(e2[2].rec_len, BLOCK_SIZE - 36);
        // Insert again into merged space; name fits.
        assert_eq!(
            insert_entry_in_block(&mut b2, "b", 9, FT_DIR).unwrap(),
            InsertResult::Inserted
        );
        let e3 = parse_dir_block(&b2).unwrap();
        assert_eq!(find_entry(&e3, "b").unwrap().ino, 9);
        assert_eq!(find_entry(&e3, "b").unwrap().ftype, FT_DIR);
    }

    #[test]
    fn remove_first_entry_creates_free_record() {
        let mut b = single_entry_block("first", 5, FT_FILE).unwrap();
        assert!(remove_entry_from_block(&mut b, "first").unwrap());
        let e = parse_dir_block(&b).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].ino, 0);
        assert_eq!(e[0].rec_len, BLOCK_SIZE);
        assert_eq!(
            insert_entry_from_full_free(&mut b, "second", 6),
            Ok(InsertResult::Inserted)
        );
        let e = parse_dir_block(&b).unwrap();
        assert_eq!(find_entry(&e, "second").unwrap().ino, 6);
    }

    fn insert_entry_from_full_free(b: &mut Block, name: &str, ino: u32) -> Result<InsertResult> {
        insert_entry_in_block(b, name, ino, FT_FILE)
    }

    #[test]
    fn block_fills_and_reports_no_space() {
        let mut b = build_initial_dir_block(1, 1);
        let mut inserted = 0;
        for i in 0..600 {
            let name = format!("file-{i:04}");
            match insert_entry_in_block(&mut b, &name, 100 + i, FT_FILE).unwrap() {
                InsertResult::Inserted => inserted += 1,
                InsertResult::NoSpace => break,
            }
        }
        assert!(inserted > 100 && inserted < 400, "inserted {inserted}");
        let e = parse_dir_block(&b).unwrap();
        assert_eq!(e.iter().filter(|x| x.ino != 0).count(), inserted + 2);
        // Deleting many entries and re-inserting must keep the block valid.
        for i in 0..inserted {
            let name = format!("file-{i:04}");
            assert!(remove_entry_from_block(&mut b, &name).unwrap());
        }
        let _ = parse_dir_block(&b).unwrap();
        assert_eq!(
            insert_entry_in_block(&mut b, "zzz", 7, FT_FILE).unwrap(),
            InsertResult::Inserted
        );
        let _ = parse_dir_block(&b).unwrap();
    }

    #[test]
    fn corrupted_dir_blocks_are_rejected() {
        let good = build_initial_dir_block(1, 1);
        // Bad rec_len.
        let mut b = good;
        put_u16(&mut b, 4, 2);
        assert!(parse_dir_block(&b).is_err());
        // rec_len past end.
        let mut b = good;
        put_u16(&mut b, 4, 5000);
        assert!(parse_dir_block(&b).is_err());
        // Nonzero padding.
        let mut b = good;
        b[200] = 1;
        assert!(parse_dir_block(&b).is_err());
        // Name contains slash.
        let mut b = good;
        b[8] = b'/';
        assert!(parse_dir_block(&b).is_err());
        // name_len exceeds record.
        let mut b = good;
        b[6] = 200;
        assert!(parse_dir_block(&b).is_err());
        // Invalid type.
        let mut b = good;
        b[7] = 9;
        assert!(parse_dir_block(&b).is_err());
        // Free record with junk.
        let mut b = [0u8; BLOCK_SIZE];
        put_u16(&mut b, 4, 4096);
        b[20] = 7;
        assert!(parse_dir_block(&b).is_err());
        // Free record with bogus name length.
        let mut b = [0u8; BLOCK_SIZE];
        put_u16(&mut b, 4, 4096);
        b[6] = 1;
        assert!(parse_dir_block(&b).is_err());
    }
}
