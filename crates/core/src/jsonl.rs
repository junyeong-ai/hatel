//! Reading the JSON Lines files agents append their sessions to: which file a read position was
//! measured in, and the complete lines past it.

use std::io::BufRead;
use std::path::Path;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// One file, told from another put at its path later: a position measured in the one says nothing
/// about the other. Its inode, which a file created after this one is deleted can take over, counts
/// beside its creation time. Windows exposes no inode, and can give a file created at a path just
/// vacated the creation time of the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileId {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    /// `None` where the file system records none.
    created: Option<SystemTime>,
}

impl FileId {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            created: metadata.created().ok(),
        }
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
