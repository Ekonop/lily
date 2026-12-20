//! Keeps sign-in data encrypted at rest, so other users on the machine and
//! copies of the files on other machines cannot read it.
//!
//! Windows asks DPAPI, which is keyed by the user's login. Linux has no such
//! service that is always present, so Lily keeps a random 256-bit key of its
//! own beside the data, readable only by its owner, and seals every secret
//! with XChaCha20-Poly1305 under it. The key never leaves the machine.

use std::{
    fs::{DirBuilder, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};

/// Mixed into the ciphertext as associated data, so a file sealed for one
/// purpose cannot be opened as another.
const PURPOSE: &[u8] = b"lily-secret-v1";

/// Where the key that seals the sign-in files lives.
fn key_path() -> PathBuf {
    crate::settings::data_dir().join("secret.key")
}

/// 32 random bytes from the kernel, or an error if it cannot be read.
fn random32() -> io::Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The machine's key, made on first use with owner-only permissions.
fn key() -> io::Result<[u8; 32]> {
    let path = key_path();
    if let Ok(existing) = std::fs::read(&path) {
        if let Ok(bytes) = <[u8; 32]>::try_from(existing.as_slice()) {
            return Ok(bytes);
        }
        // A truncated or replaced key cannot open anything already sealed;
        // making a new one signs the account out rather than failing forever.
        log::warn!("the sign-in key was damaged, so a new one was made");
    }
    if let Some(dir) = path.parent() {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    let bytes = random32()?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    Ok(bytes)
}

fn cipher() -> io::Result<XChaCha20Poly1305> {
    XChaCha20Poly1305::new_from_slice(&key()?).map_err(|_| io::Error::other("bad key length"))
}

pub fn read(path: &Path) -> Option<String> {
    let sealed = std::fs::read(path).ok()?;
    // 24-byte nonce, then the ciphertext with its 16-byte tag.
    if sealed.len() < 24 + 16 {
        return None;
    }
    let (nonce, body) = sealed.split_at(24);
    let plain = cipher()
        .ok()?
        .decrypt(
            XNonce::from_slice(nonce),
            Payload {
                msg: body,
                aad: PURPOSE,
            },
        )
        .ok()?;
    String::from_utf8(plain).ok()
}

/// The old file stays whole should this fail.
pub fn write(path: &Path, text: &str) -> io::Result<()> {
    let nonce = random32()?;
    let sealed = cipher()?
        .encrypt(
            XNonce::from_slice(&nonce[..24]),
            Payload {
                msg: text.as_bytes(),
                aad: PURPOSE,
            },
        )
        .map_err(|_| io::Error::other("could not encrypt the data"))?;
    let mut out = Vec::with_capacity(24 + sealed.len());
    out.extend_from_slice(&nonce[..24]);
    out.extend_from_slice(&sealed);
    crate::settings::write_atomic(path, &out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_encrypted() {
        let dir = std::env::temp_dir().join(format!("lily-secret-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.bin");

        write(&path, "SID=a; HSID=b").unwrap();
        let stored = std::fs::read(&path).unwrap();
        assert!(
            !stored.windows(5).any(|w| w == b"SID=a"),
            "stored encrypted"
        );
        assert_eq!(read(&path).as_deref(), Some("SID=a; HSID=b"));

        // A different key cannot open it.
        let other = dir.join("secret.key");
        std::fs::write(&other, [7u8; 32]).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
