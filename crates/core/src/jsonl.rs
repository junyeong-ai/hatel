//! Reading the JSON Lines files agents append their sessions to: which file a read position was
//! measured in, and the complete lines past it.

use std::io::BufRead;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// The file a position was measured in, so a file replaced under the same path is read from its
/// start instead of from an offset into different content. Where the platform names no file
/// identity (outside Unix), only a file shorter than its position is read again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileId {
    device: u64,
    inode: u64,
}

impl FileId {
    #[cfg(unix)]
    pub fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(not(unix))]
    pub fn of(_: &std::fs::Metadata) -> Option<Self> {
        None
    }
}

/// Hand each complete line of `reader`, which starts at byte `offset` of the file at `path`, to
/// `line` with the offset after it, and return the offset after the last one. A line without its
/// newline is still being written, so the next read starts there.
pub fn complete_lines(
    path: &Path,
    mut reader: impl BufRead,
    mut offset: u64,
    mut line: impl FnMut(&[u8], u64) -> crate::Result<()>,
) -> crate::Result<u64> {
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let length = reader
            .read_until(b'\n', &mut buffer)
            .map_err(|e| crate::Error::Io(format!("{}: {e}", path.display())))?;
        if buffer.last() != Some(&b'\n') {
            return Ok(offset);
        }
        offset += length as u64;
        line(&buffer, offset)?;
    }
}
