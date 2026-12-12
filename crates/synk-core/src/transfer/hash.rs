//! Piece hashes. A file is cut into 4 MiB pieces; each piece's BLAKE3 chaining value (CV) is
//! computed as its bytes stream past, and the CVs merge into the file's standard BLAKE3 hash, so
//! nothing is read twice. A file of one piece or less has no CVs: its hash is computed directly.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use blake3::hazmat::{
    left_subtree_len, merge_subtrees_non_root, merge_subtrees_root, HasherExt, Mode,
};

use super::Source;

/// Bytes per piece: a power of two, as the BLAKE3 merge needs.
pub const PIECE_BYTES: u64 = 4 << 20;

/// Threads one prefix re-hash uses: past this it is bound by the disk, and each holds a 4 MiB
/// buffer.
const MAX_HASH_THREADS: usize = 4;

/// A piece's BLAKE3 chaining value.
pub type Cv = [u8; 32];

/// Pieces in a file of `size` bytes (an empty file is one empty piece).
pub const fn piece_count(size: u64) -> u64 {
    if size == 0 {
        1
    } else {
        size.div_ceil(PIECE_BYTES)
    }
}

/// The bytes of piece `index` of a `size`-byte file.
const fn piece_len(size: u64, index: u64) -> u64 {
    let start = index * PIECE_BYTES;
    let end = start + PIECE_BYTES;
    if end < size {
        PIECE_BYTES
    } else {
        size - start
    }
}

/// Only files of more than one piece can resume: a single piece has no chaining value.
pub(crate) const fn resumable(size: u64) -> bool {
    size > PIECE_BYTES
}

fn hasher_for(size: u64, index: u64) -> blake3::Hasher {
    let mut hasher = blake3::Hasher::new();
    if resumable(size) {
        hasher.set_input_offset(index * PIECE_BYTES);
    }
    hasher
}

/// Hashes a file in order from a piece boundary, recording each finished piece's CV.
pub(crate) struct PieceHasher {
    size: u64,
    /// The piece being hashed.
    index: u64,
    /// Bytes of that piece hashed so far.
    filled: u64,
    hasher: blake3::Hasher,
    cvs: Vec<Cv>,
}

impl PieceHasher {
    /// Start after `prefix`, the CVs of the pieces already hashed (empty: from the start).
    pub(crate) fn new(size: u64, prefix: Vec<Cv>) -> Self {
        let index = prefix.len() as u64;
        Self {
            size,
            index,
            filled: 0,
            hasher: hasher_for(size, index),
            cvs: prefix,
        }
    }

    /// Hash the next bytes, keeping the CV of each piece they finish. The caller never passes
    /// bytes past the end of the file; if it did, they are ignored (and a debug build panics)
    /// rather than looping or wrapping.
    pub(crate) fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let to_end = self.size.saturating_sub(self.index * PIECE_BYTES);
            let room = to_end.min(PIECE_BYTES).saturating_sub(self.filled);
            debug_assert!(room > 0, "bytes past the end of the file");
            if room == 0 {
                return;
            }
            let take = data.len().min(usize::try_from(room).unwrap_or(usize::MAX));
            self.hasher.update(&data[..take]);
            self.filled += take as u64;
            data = &data[take..];
            if self.filled == piece_len(self.size, self.index) && resumable(self.size) {
                self.cvs.push(self.hasher.finalize_non_root());
                self.index += 1;
                self.filled = 0;
                self.hasher = hasher_for(self.size, self.index);
            }
        }
    }

    /// The whole file's BLAKE3 hash; call once every byte has been hashed.
    pub(crate) fn finish(&self) -> [u8; 32] {
        if resumable(self.size) {
            root_from_cvs(&self.cvs, self.size)
        } else {
            *self.hasher.finalize().as_bytes()
        }
    }
}

/// The BLAKE3 hash of a `size`-byte file (more than one piece) from its pieces' CVs.
pub(crate) fn root_from_cvs(cvs: &[Cv], size: u64) -> [u8; 32] {
    fn subtree(cvs: &[Cv], offset: u64, len: u64) -> Cv {
        if len <= PIECE_BYTES {
            return cvs[usize::try_from(offset / PIECE_BYTES).unwrap_or(usize::MAX)];
        }
        let left = left_subtree_len(len);
        merge_subtrees_non_root(
            &subtree(cvs, offset, left),
            &subtree(cvs, offset + left, len - left),
            Mode::Hash,
        )
    }
    let left = left_subtree_len(size);
    *merge_subtrees_root(
        &subtree(cvs, 0, left),
        &subtree(cvs, left, size - left),
        Mode::Hash,
    )
    .as_bytes()
}

/// What a receiver answers about the pieces it holds: one hash over their CVs.
pub(crate) fn prefix_fingerprint(cvs: &[Cv]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key("Synk 2026-12 transfer v3 resume prefix");
    hasher.update(&(cvs.len() as u64).to_le_bytes());
    for cv in cvs {
        hasher.update(cv);
    }
    *hasher.finalize().as_bytes()
}

/// Fill `buf` from `source` at `offset`; a short source is an `UnexpectedEof` error.
pub(crate) fn read_exact_at(
    source: &dyn Source,
    mut offset: u64,
    mut buf: &mut [u8],
) -> io::Result<()> {
    while !buf.is_empty() {
        match source.read_at(offset, buf) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                offset += n as u64;
                buf = &mut buf[n..];
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// The CVs of the first `pieces` pieces of a `size`-byte `source`, hashed on several threads at
/// once (at most 4, each reading its pieces with positioned reads). Blocking. Once `stop` is set,
/// each thread ends before its next piece and the result is an `Interrupted` error.
pub(crate) fn hash_prefix(
    source: &dyn Source,
    size: u64,
    pieces: u64,
    stop: &AtomicBool,
) -> io::Result<Vec<Cv>> {
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MAX_HASH_THREADS)
        .min(usize::try_from(pieces).unwrap_or(usize::MAX))
        .max(1);
    let next = AtomicU64::new(0);
    let found = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> io::Result<()> {
                    let mut buf = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= pieces {
                            return Ok(());
                        }
                        if stop.load(Ordering::Acquire) {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "the re-hash was abandoned",
                            ));
                        }
                        buf.resize(usize::try_from(piece_len(size, index)).unwrap_or(0), 0);
                        read_exact_at(source, index * PIECE_BYTES, &mut buf)?;
                        let mut hasher = hasher_for(size, index);
                        hasher.update(&buf);
                        let cv = hasher.finalize_non_root();
                        found
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push((index, cv));
                    }
                })
            })
            .collect();
        workers.into_iter().try_for_each(|worker| {
            worker
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("hash thread panicked")))
        })
    })?;
    let mut found = found
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    found.sort_unstable_by_key(|(index, _)| *index);
    Ok(found.into_iter().map(|(_, cv)| cv).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(len: usize) -> Vec<u8> {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    /// A1: the root merged from streamed piece CVs is the standard BLAKE3 hash.
    #[test]
    fn the_merged_root_is_the_blake3_hash_of_the_whole_file() {
        const P: usize = 4 << 20;
        for len in [0, 1, P - 1, P, P + 1, 3 * P + 17, 2 * P] {
            let bytes = data(len);
            let mut hasher = PieceHasher::new(len as u64, Vec::new());
            for chunk in bytes.chunks(16_320) {
                hasher.update(chunk);
            }
            assert_eq!(
                hasher.finish(),
                *blake3::hash(&bytes).as_bytes(),
                "len {len}"
            );
            let expected = if len > P { len.div_ceil(P) } else { 0 };
            assert_eq!(hasher.cvs.len(), expected, "len {len}");

            // The same CVs from the parallel prefix hash, and a resumed hasher agrees.
            if len > P {
                let count = len.div_ceil(P) as u64;
                let cvs = hash_prefix(&bytes, len as u64, count, &AtomicBool::new(false)).unwrap();
                assert_eq!(cvs, hasher.cvs);
                let mut resumed = PieceHasher::new(len as u64, cvs[..1].to_vec());
                resumed.update(&bytes[P..]);
                assert_eq!(resumed.finish(), *blake3::hash(&bytes).as_bytes());
            }
        }
    }

    #[test]
    fn bytes_past_the_end_never_hang_the_hasher() {
        for (size, prefix) in [(5u64, 0usize), (PIECE_BYTES + 3, 0), (2 * PIECE_BYTES, 1)] {
            let mut hasher = PieceHasher::new(size, vec![[0; 32]; prefix]);
            let all = vec![1u8; usize::try_from(size).unwrap() + 100];
            let start = prefix * usize::try_from(PIECE_BYTES).unwrap();
            // Either ignored (release) or a debug assertion: it returns, it never loops.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                hasher.update(&all[start..]);
            }));
        }
    }

    #[test]
    fn the_fingerprint_depends_on_every_cv_and_their_number() {
        let a = [[1u8; 32], [2; 32]];
        assert_ne!(prefix_fingerprint(&a), prefix_fingerprint(&a[..1]));
        assert_ne!(
            prefix_fingerprint(&a),
            prefix_fingerprint(&[[1; 32], [3; 32]])
        );
        assert_eq!(prefix_fingerprint(&a), prefix_fingerprint(&a.clone()));
    }

    #[test]
    fn a_short_source_is_an_error_not_a_wrong_hash() {
        let bytes = data(9 << 20);
        let err = hash_prefix(
            &bytes[..5 << 20].to_vec(),
            9 << 20,
            2,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
