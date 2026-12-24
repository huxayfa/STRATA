//! Error type shared by every STRATA subsystem.

use std::fmt;

/// Result alias used throughout the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// Every failure mode the library reports. On-disk corruption is always reported
/// as an error; the library never panics on malformed input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Underlying device or host I/O failure.
    Io(String),
    /// Structurally invalid metadata found on disk (checksum, magic, field range).
    Corrupt(String),
    /// Superblock magic/checksum/fields are invalid.
    InvalidSuperblock(String),
    /// On-disk format version is not supported by this build.
    UnsupportedVersion(u32),
    /// A block address or byte range is outside the valid range.
    OutOfRange(String),
    /// No free data blocks remain.
    NoSpace,
    /// No free inodes remain.
    NoInodes,
    /// No such file or directory (or block pointer is a hole).
    NotFound,
    /// Target name already exists.
    Exists,
    /// Directory is not empty (rmdir) or is not a directory.
    NotEmpty,
    /// A path component is not a directory.
    NotDir,
    /// Target is a directory where a regular file is required.
    IsDir,
    /// Name is empty, `"."`/`".."` where not allowed, or contains `/` or NUL.
    InvalidName,
    /// Name is longer than 255 bytes.
    NameTooLong,
    /// File would exceed the maximum addressable size.
    FileTooLarge,
    /// Transaction metadata does not fit in the journal.
    JournalFull { needed: usize, capacity: usize },
    /// Journal superblock or record is corrupt in a way recovery cannot ignore.
    JournalCorrupt(String),
    /// A feature or operation is not implemented in v1.
    Unsupported(&'static str),
    /// A committed transaction could not be checkpointed (device error after
    /// the commit point). The change is durable in the journal and will be
    /// completed by recovery on the next mount.
    CommittedNotCheckpointed(String),
    /// A caller-supplied argument (workload name, option, path form) is invalid.
    InvalidArgument(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(m) => write!(f, "I/O error: {m}"),
            Error::Corrupt(m) => write!(f, "corrupt metadata: {m}"),
            Error::InvalidSuperblock(m) => write!(f, "invalid superblock: {m}"),
            Error::UnsupportedVersion(v) => write!(f, "unsupported format version {v}"),
            Error::OutOfRange(m) => write!(f, "out of range: {m}"),
            Error::NoSpace => write!(f, "no space left on device"),
            Error::NoInodes => write!(f, "no free inodes"),
            Error::NotFound => write!(f, "not found"),
            Error::Exists => write!(f, "already exists"),
            Error::NotEmpty => write!(f, "directory not empty"),
            Error::NotDir => write!(f, "not a directory"),
            Error::IsDir => write!(f, "is a directory"),
            Error::InvalidName => write!(f, "invalid name"),
            Error::NameTooLong => write!(f, "name too long"),
            Error::FileTooLarge => write!(f, "file too large"),
            Error::JournalFull { needed, capacity } => {
                write!(
                    f,
                    "journal too small: transaction needs {needed} blocks, capacity {capacity}"
                )
            }
            Error::JournalCorrupt(m) => write!(f, "corrupt journal: {m}"),
            Error::Unsupported(m) => write!(f, "unsupported: {m}"),
            Error::CommittedNotCheckpointed(m) => {
                write!(f, "transaction committed but not checkpointed: {m}")
            }
            Error::InvalidArgument(m) => write!(f, "invalid argument: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_and_source() {
        let e = Error::JournalFull {
            needed: 10,
            capacity: 8,
        };
        assert!(e.to_string().contains("needs 10 blocks"));
        let io: Error = std::io::Error::other("boom").into();
        assert!(io.to_string().contains("boom"));
        // Error implements std::error::Error
        let dyn_err: &dyn std::error::Error = &Error::NotFound;
        assert_eq!(dyn_err.to_string(), "not found");
    }
}
