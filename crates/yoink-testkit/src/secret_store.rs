//! An in-memory [`SecretStore`] for tests. It is deterministic and
//! reversible by anyone: it provides NO confidentiality and must never be
//! used outside tests.

use yoink_platform::{SecretStore, SecretStoreError};

/// Marks a blob written by [`MemSecretStore`].
const MAGIC: [u8; 4] = *b"YKMS";
/// Bytes before the masked plaintext: the magic, then the checksum.
const HEADER_LEN: usize = 8;
/// Every plaintext byte is XORed with this, so that a test notices if it
/// stores the "protected" bytes where the plaintext was expected.
const MASK: u8 = 0xa5;

/// A fake [`SecretStore`]: a fixed, publicly reversible transform with a
/// checksum, so that tests can exercise the "corrupt file" paths.
///
/// It provides NO confidentiality. The output is the 4-byte magic, the
/// 4-byte little-endian checksum of the plaintext, then the plaintext
/// XORed with a fixed byte.
#[derive(Debug, Default, Clone, Copy)]
pub struct MemSecretStore;

impl SecretStore for MemSecretStore {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, SecretStoreError> {
        let mut out = Vec::with_capacity(HEADER_LEN + plaintext.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&checksum(plaintext).to_le_bytes());
        out.extend(plaintext.iter().map(|b| b ^ MASK));
        Ok(out)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, SecretStoreError> {
        let Some((header, body)) = ciphertext.split_first_chunk::<HEADER_LEN>() else {
            return Err(SecretStoreError::Unprotect(
                "input is too short".to_string(),
            ));
        };
        let (magic, stored) = header.split_at(MAGIC.len());
        if magic != MAGIC {
            return Err(SecretStoreError::Unprotect("wrong magic".to_string()));
        }
        let plaintext: Vec<u8> = body.iter().map(|b| b ^ MASK).collect();
        if stored != checksum(&plaintext).to_le_bytes() {
            return Err(SecretStoreError::Unprotect("checksum mismatch".to_string()));
        }
        Ok(plaintext)
    }
}

/// 32-bit FNV-1a. Not cryptographic; it only has to notice the byte flips
/// and truncations that tests apply.
fn checksum(bytes: &[u8]) -> u32 {
    /// FNV-1a 32-bit offset basis.
    const OFFSET_BASIS: u32 = 0x811c_9dc5;
    /// FNV-1a 32-bit prime.
    const PRIME: u32 = 0x0100_0193;
    bytes.iter().fold(OFFSET_BASIS, |hash, b| {
        (hash ^ u32::from(*b)).wrapping_mul(PRIME)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::sync::Arc;

    const SECRET: &[u8] = b"testkit-secret\x00\x01\xfe\xff-0123456789";

    #[test]
    fn mem_secret_store_roundtrips_and_rejects_tampering() {
        let store = MemSecretStore;
        let ciphertext = store.protect(SECRET).unwrap();
        // Layout: 4-byte magic, 4-byte checksum, then the masked plaintext.
        assert_eq!(ciphertext.len(), SECRET.len() + 8);
        assert_eq!(&ciphertext[..4], b"YKMS");
        assert!(!ciphertext.windows(SECRET.len()).any(|w| w == SECRET));
        assert_eq!(store.unprotect(&ciphertext).unwrap(), SECRET);
        // Deterministic: the same input always gives the same output.
        assert_eq!(store.protect(SECRET).unwrap(), ciphertext);
        assert_ne!(store.protect(b"other").unwrap(), ciphertext);

        // Empty and single-byte secrets round-trip.
        let empty = store.protect(&[]).unwrap();
        assert_eq!(empty.len(), 8);
        assert_eq!(store.unprotect(&empty).unwrap(), Vec::<u8>::new());
        assert_eq!(
            store.unprotect(&store.protect(&[0x5a]).unwrap()).unwrap(),
            [0x5a]
        );

        // Flipping any single byte (magic, checksum or body) is detected.
        for index in 0..ciphertext.len() {
            let mut tampered = ciphertext.clone();
            tampered[index] ^= 0x01;
            assert!(
                matches!(
                    store.unprotect(&tampered),
                    Err(SecretStoreError::Unprotect(_))
                ),
                "flip at byte {index} was accepted"
            );
        }

        // Too short, truncated, extended and foreign inputs are rejected.
        let mut extended = ciphertext.clone();
        extended.push(0);
        for bad in [
            &[][..],
            &ciphertext[..7],
            &ciphertext[..ciphertext.len() - 1],
            &extended[..],
            SECRET,
            &[0u8; 64][..],
        ] {
            assert!(
                matches!(store.unprotect(bad), Err(SecretStoreError::Unprotect(_))),
                "accepted {} bad bytes",
                bad.len()
            );
        }

        // Usable as a shared trait object from another thread.
        let shared: Arc<dyn SecretStore> = Arc::new(MemSecretStore);
        let other = Arc::clone(&shared);
        let from_thread = std::thread::spawn(move || other.protect(SECRET))
            .join()
            .unwrap()
            .unwrap();
        assert_eq!(shared.unprotect(&from_thread).unwrap(), SECRET);
    }
}
