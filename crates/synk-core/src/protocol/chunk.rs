//! The bytes of one `TransferChunk`, without an allocation per chunk.
//!
//! A sender reads a file in large blocks and hands out slices of a shared block; a receiver copies
//! each decoded chunk into a buffer taken from a small process-wide pool, which the buffer returns
//! to when it is dropped.

use std::fmt;
use std::ops::{Deref, Range};
use std::sync::{Arc, Mutex, PoisonError};

use super::TRANSFER_CHUNK_BYTES;

/// Buffers kept for reuse: 64 x 16 KiB.
const POOL_LIMIT: usize = 64;

static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// The data of one transfer chunk: a slice of a shared block, or a pooled buffer.
pub struct ChunkData(Repr);

enum Repr {
    Pooled(Vec<u8>),
    Shared {
        block: Arc<Vec<u8>>,
        range: Range<usize>,
    },
}

impl ChunkData {
    /// A copy of `data` in a pooled buffer.
    pub fn copy_from(data: &[u8]) -> Self {
        let mut buf = POOL
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(TRANSFER_CHUNK_BYTES));
        buf.extend_from_slice(data);
        Self(Repr::Pooled(buf))
    }

    /// `block[range]`, sharing the block. Panics if `range` is out of bounds.
    pub fn shared(block: Arc<Vec<u8>>, range: Range<usize>) -> Self {
        assert!(range.start <= range.end && range.end <= block.len());
        Self(Repr::Shared { block, range })
    }
}

impl Deref for ChunkData {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match &self.0 {
            Repr::Pooled(buf) => buf,
            Repr::Shared { block, range } => &block[range.clone()],
        }
    }
}

impl From<Vec<u8>> for ChunkData {
    fn from(data: Vec<u8>) -> Self {
        Self(Repr::Pooled(data))
    }
}

impl Drop for ChunkData {
    fn drop(&mut self) {
        if let Repr::Pooled(buf) = &mut self.0 {
            if buf.capacity() == TRANSFER_CHUNK_BYTES {
                let mut pool = POOL.lock().unwrap_or_else(PoisonError::into_inner);
                if pool.len() < POOL_LIMIT {
                    buf.clear();
                    pool.push(std::mem::take(buf));
                }
            }
        }
    }
}

impl Clone for ChunkData {
    fn clone(&self) -> Self {
        match &self.0 {
            Repr::Pooled(buf) => Self::copy_from(buf),
            Repr::Shared { block, range } => Self::shared(Arc::clone(block), range.clone()),
        }
    }
}

impl PartialEq for ChunkData {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for ChunkData {}

impl fmt::Debug for ChunkData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ChunkData({} bytes)", self.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooled_buffers_come_back_clean_and_shared_slices_do_not_copy() {
        drop(ChunkData::copy_from(&[1, 2, 3]));
        assert_eq!(&*ChunkData::copy_from(&[4, 5]), &[4, 5]);

        let block = Arc::new((0..100u8).collect::<Vec<_>>());
        let slice = ChunkData::shared(Arc::clone(&block), 10..20);
        assert_eq!(slice.as_ptr(), block[10..].as_ptr());
        let cloned = slice.clone();
        assert_eq!(Arc::strong_count(&block), 3);
        drop(slice);
        assert_eq!(cloned, ChunkData::copy_from(&block[10..20]));
        drop(cloned);
        assert_eq!(Arc::strong_count(&block), 1);
    }
}
