use std::cell::RefCell;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::Context;

/// Reusable per-thread read buffer cap (256 KiB). Large enough to saturate
/// sequential disk I/O and BLAKE3 SIMD tree hashing without allocating and
/// zero-filling a fresh 1 MiB `Vec` on every file.
pub const DEFAULT_HASH_BUFFER_SIZE: usize = 256 * 1024;

thread_local! {
    static HASH_READ_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Stream a file through BLAKE3 using a caller-provided read buffer.
pub fn hash_file_with_buf(path: &Path, buf: &mut [u8]) -> anyhow::Result<String> {
    assert!(!buf.is_empty(), "hash buffer must not be empty");
    let mut file =
        File::open(path).with_context(|| format!("open file for hashing: {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    loop {
        let read = file
            .read(buf)
            .with_context(|| format!("read file for hashing: {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Stream a file through BLAKE3 reusing a thread-local buffer (up to 256 KiB),
/// mirroring `app/fingerprint.py:hash_file`. Returns the hex digest.
pub fn hash_file(path: &Path, chunk_size: usize) -> anyhow::Result<String> {
    let read_len = chunk_size.clamp(1, DEFAULT_HASH_BUFFER_SIZE);
    HASH_READ_BUF.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if guard.len() < read_len {
                guard.resize(read_len, 0);
            }
            hash_file_with_buf(path, &mut guard[..read_len])
        } else {
            let mut fallback = vec![0u8; read_len];
            hash_file_with_buf(path, &mut fallback)
        }
    })
}
