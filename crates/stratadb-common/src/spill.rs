//! Temporary storage for query state that does not fit its memory limit
//! (ADR-0066).
//!
//! The executor sees only these two traits: blocks of bytes go in, an
//! address comes back, and the same bytes come out. Files, checksums,
//! encryption and limits are the implementation's
//! (`stratadb_storage::spill`), so the query layer stays free of file formats
//! (STRATA-ARCH-01-003).

use std::sync::Arc;

use crate::Result;

/// Creates one query's temporary files, within that query's limit.
pub trait SpillStore: Send + Sync + std::fmt::Debug {
    /// A new, empty file. It is removed when the last handle is dropped,
    /// however the query ends.
    fn create(&self) -> Result<Arc<dyn SpillFile>>;
}

/// A temporary file of blocks. Several threads may append at once.
pub trait SpillFile: Send + Sync + std::fmt::Debug {
    /// Store `block` and return where it is. Fails, storing nothing, when a
    /// spill limit or the disk reserve would be crossed.
    fn append(&self, block: &[u8]) -> Result<BlockAddr>;

    /// The block stored at `at`, checked: damage is an error, never other
    /// bytes.
    fn read(&self, at: BlockAddr) -> Result<Vec<u8>>;
}

/// Where a block is in its [`SpillFile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockAddr {
    pub offset: u64,
    /// Length of the block as given to [`SpillFile::append`].
    pub len: u32,
}
