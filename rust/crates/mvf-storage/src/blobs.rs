//! Content addressed by SHA-256: a blob is visible only after its digest matched.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest as _, Sha256};

/// A validated `sha256:<64 hex>` digest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Digest(String);

impl Digest {
    /// Parses and validates a digest string.
    pub fn parse(s: &str) -> Result<Self, String> {
        let hex = s
            .strip_prefix("sha256:")
            .ok_or_else(|| format!("unsupported digest `{s}` (sha256 only)"))?;
        if hex.len() != 64
            || !hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(format!("invalid sha256 digest `{s}`"));
        }
        Ok(Self(s.to_string()))
    }

    /// Digest of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        let mut h = Sha256::new();
        h.update(bytes);
        Self::finish(h)
    }

    fn finish(h: Sha256) -> Self {
        let mut hex = String::with_capacity(71);
        hex.push_str("sha256:");
        for b in h.finalize().iter() {
            hex.push_str(&format!("{b:02x}"));
        }
        Self(hex)
    }

    /// The 64 hex characters.
    pub fn hex(&self) -> &str {
        &self.0[7..]
    }
}

impl std::fmt::Display for Digest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A directory of blobs, `blobs/sha256/<hex>`.
#[derive(Debug, Clone)]
pub struct Blobs {
    root: PathBuf,
}

/// Feeds `reader` to `out`, returning what was read.
fn copy_hashing(mut reader: impl Read, mut out: impl Write) -> std::io::Result<(Digest, u64)> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    let mut size = 0;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            return Ok((Digest::finish(hasher), size));
        }
        hasher.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
        size += n as u64;
    }
}

impl Blobs {
    /// Opens (creating if needed) a store at `root`.
    pub fn open(root: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(root.join("blobs/sha256"))?;
        fs::create_dir_all(root.join("tmp"))?;
        Ok(Self { root: root.into() })
    }

    /// Path of a blob, whether or not it exists.
    pub fn path(&self, digest: &Digest) -> PathBuf {
        self.root.join("blobs/sha256").join(digest.hex())
    }

    /// Streams `reader` in. The blob appears only when its digest is `expected`.
    pub fn put(&self, expected: &Digest, reader: impl Read) -> Result<u64, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temporary = self.root.join("tmp").join(format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let file = fs::File::create(&temporary)?;
            let (actual, size) = copy_hashing(reader, &file)?;
            file.sync_all()?;
            Ok::<_, std::io::Error>((actual, size))
        })();
        let checked = result
            .map_err(|e| e.to_string())
            .and_then(|(actual, size)| {
                if &actual != expected {
                    return Err(format!(
                        "digest mismatch for {expected}: content hashes to {actual}"
                    ));
                }
                match fs::rename(&temporary, self.path(expected)) {
                    // Someone else stored the same content first.
                    Err(e) if !self.path(expected).is_file() => Err(e.to_string()),
                    _ => Ok(size),
                }
            });
        let _ = fs::remove_file(&temporary);
        checked
    }

    /// Re-hashes a stored blob (detects corruption or tampering).
    pub fn verify(&self, digest: &Digest) -> Result<(), String> {
        let file = fs::File::open(self.path(digest)).map_err(|e| format!("{digest}: {e}"))?;
        let (actual, _) = copy_hashing(file, std::io::sink()).map_err(|e| e.to_string())?;
        if &actual == digest {
            Ok(())
        } else {
            Err(format!(
                "digest mismatch for {digest}: content hashes to {actual}"
            ))
        }
    }
}
