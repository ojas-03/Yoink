//! [`SecretStore`] backed by the Windows data protection API (DPAPI) in
//! current-user scope (spec 3.6, 3.9). The OS derives the key from the
//! signed-in user's credentials, so a different user cannot decrypt the
//! result.
//!
//! DPAPI allocates its output with `LocalAlloc`; [`LocalBlob`] owns that
//! memory and frees it on drop, so no raw pointer leaves this module.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;
use yoink_platform::{SecretStore, SecretStoreError};

/// Encrypts secrets with DPAPI for the current Windows user. No UI is ever
/// shown, and no description or extra entropy is attached.
///
/// Output is randomised: protecting the same bytes twice gives different
/// blobs, and both decrypt.
///
/// An empty plaintext is supported. Observed on Windows 11 (build 26300):
/// `CryptProtectData` accepts zero bytes and returns a normal blob, and
/// `CryptUnprotectData` turns that blob back into zero bytes, so
/// `protect(&[])` followed by `unprotect` gives an empty vector.
#[derive(Debug, Default, Clone, Copy)]
pub struct DpapiSecretStore;

impl SecretStore for DpapiSecretStore {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, SecretStoreError> {
        let input = input_blob(plaintext).ok_or_else(|| SecretStoreError::Protect(too_long()))?;
        let mut output = LocalBlob::empty();
        // SAFETY: `input` describes `plaintext`, which stays borrowed and
        // unmodified for the whole call; DPAPI only reads it. `output`
        // points to a zeroed blob that outlives the call; on success the OS
        // stores a `LocalAlloc` buffer in it, which `LocalBlob` frees. The
        // description is a null string and the optional pointers are null,
        // all of which the API allows.
        unsafe {
            CryptProtectData(
                &input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                output.as_out_ptr(),
            )
        }
        .map_err(|error| SecretStoreError::Protect(os_error("CryptProtectData", &error)))?;
        Ok(output.to_vec())
    }

    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, SecretStoreError> {
        let input =
            input_blob(ciphertext).ok_or_else(|| SecretStoreError::Unprotect(too_long()))?;
        let mut output = LocalBlob::empty();
        // SAFETY: as in `protect`: `input` describes `ciphertext`, which
        // stays borrowed and unmodified for the whole call, and `output`
        // points to a zeroed blob that outlives the call and whose buffer
        // `LocalBlob` frees. Passing `None` for the description means the
        // OS allocates no description string.
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                output.as_out_ptr(),
            )
        }
        .map_err(|error| SecretStoreError::Unprotect(os_error("CryptUnprotectData", &error)))?;
        Ok(output.to_vec())
    }
}

/// An output blob filled in by DPAPI. Owns the `LocalAlloc` buffer the OS
/// stores in it: wipes and frees that buffer on drop.
struct LocalBlob(CRYPT_INTEGER_BLOB);

impl LocalBlob {
    /// A blob with no buffer, ready to be passed as an output parameter.
    fn empty() -> Self {
        Self(CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        })
    }

    /// Pointer for the `pdataout` parameter, valid while `self` is
    /// borrowed.
    fn as_out_ptr(&mut self) -> *mut CRYPT_INTEGER_BLOB {
        &mut self.0
    }

    /// Copies the buffer out. A null or zero-length buffer gives an empty
    /// vector.
    fn to_vec(&self) -> Vec<u8> {
        if self.0.pbData.is_null() || self.0.cbData == 0 {
            return Vec::new();
        }
        // SAFETY: the blob was filled in by a successful DPAPI call, so
        // `pbData` points to `cbData` initialised bytes that stay allocated
        // until `self` drops; nothing else reads or writes them meanwhile.
        // `u32` always fits in `usize` on Windows targets.
        unsafe { std::slice::from_raw_parts(self.0.pbData, self.0.cbData as usize) }.to_vec()
    }
}

impl Drop for LocalBlob {
    fn drop(&mut self) {
        if self.0.pbData.is_null() {
            return;
        }
        // SAFETY: a non-null `pbData` was allocated by DPAPI with
        // `LocalAlloc`, holds `cbData` writable bytes and is owned
        // exclusively by this wrapper. It is zeroed so a decrypted secret
        // does not linger on the heap, then freed exactly once and never
        // used again.
        unsafe {
            std::ptr::write_bytes(self.0.pbData, 0, self.0.cbData as usize);
            let _ = LocalFree(Some(HLOCAL(self.0.pbData.cast())));
        }
    }
}

/// Describes `bytes` as a DPAPI input blob, or `None` if it is too long.
/// The blob borrows `bytes` and must not outlive it.
fn input_blob(bytes: &[u8]) -> Option<CRYPT_INTEGER_BLOB> {
    Some(CRYPT_INTEGER_BLOB {
        cbData: blob_len(bytes.len())?,
        // The field is `*mut` for output blobs; DPAPI never writes
        // through an input blob.
        pbData: bytes.as_ptr().cast_mut(),
    })
}

/// The blob length field for `len` bytes; DPAPI lengths are 32-bit.
fn blob_len(len: usize) -> Option<u32> {
    u32::try_from(len).ok()
}

/// Error text for an input that does not fit in a DPAPI blob.
fn too_long() -> String {
    "input is longer than the 4 GiB DPAPI limit".to_string()
}

/// Error text for a failed DPAPI call: the call name and its `HRESULT`.
/// Never includes any input or output bytes.
fn os_error(call: &str, error: &windows::core::Error) -> String {
    format!("{call} failed with HRESULT 0x{:08X}", error.code().0)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::sync::Arc;

    /// A recognisable 40-byte secret including NUL and high bytes.
    const SECRET: &[u8] = b"yoink-test-secret\x00\x01\xfe\xff-0123456789abcdefgh";

    /// Whether `needle` occurs anywhere inside `haystack`.
    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn dpapi_roundtrips_secret_bytes() {
        let store = DpapiSecretStore;
        let ciphertext = store.protect(SECRET).unwrap();
        assert_ne!(ciphertext, SECRET);
        assert!(ciphertext.len() > SECRET.len());
        assert!(!contains(&ciphertext, SECRET));
        // Not even a short run of the plaintext survives.
        assert!(!contains(&ciphertext, &SECRET[..8]));
        assert_eq!(store.unprotect(&ciphertext).unwrap(), SECRET);

        // A single byte and a 64 KiB buffer of every byte value round-trip.
        assert_eq!(store.unprotect(&store.protect(&[0]).unwrap()).unwrap(), [0]);
        let large: Vec<u8> = (0..65_536u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(
            store.unprotect(&store.protect(&large).unwrap()).unwrap(),
            large
        );

        // Usable as a shared trait object from another thread.
        let shared: Arc<dyn SecretStore> = Arc::new(DpapiSecretStore);
        let other = Arc::clone(&shared);
        let from_thread = std::thread::spawn(move || other.protect(SECRET))
            .join()
            .unwrap();
        assert_eq!(shared.unprotect(&from_thread.unwrap()).unwrap(), SECRET);
    }

    #[test]
    fn dpapi_rejects_corrupted_ciphertext() {
        let store = DpapiSecretStore;
        let ciphertext = store.protect(SECRET).unwrap();

        // The middle and the end of the blob are authenticated. (DPAPI does
        // not check the 16-byte provider id at offset 4, so a flip there
        // still decrypts to the right plaintext.)
        let mut flipped = ciphertext.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x01;
        assert!(matches!(
            store.unprotect(&flipped),
            Err(SecretStoreError::Unprotect(_))
        ));

        let mut last_flipped = ciphertext.clone();
        let last = last_flipped.len() - 1;
        last_flipped[last] ^= 0x80;
        assert!(matches!(
            store.unprotect(&last_flipped),
            Err(SecretStoreError::Unprotect(_))
        ));

        // Truncated, far too short, empty and plain garbage inputs.
        for bad in [
            &ciphertext[..ciphertext.len() - 1],
            &ciphertext[..8],
            &[][..],
            &[0xa5; 300][..],
            SECRET,
        ] {
            assert!(
                matches!(store.unprotect(bad), Err(SecretStoreError::Unprotect(_))),
                "accepted {} corrupt bytes",
                bad.len()
            );
        }

        // The error names the OS call and code, never the input.
        let message = store.unprotect(&[0xa5; 300]).unwrap_err().to_string();
        assert!(message.contains("CryptUnprotectData"), "{message}");
        assert!(message.contains("0x"), "{message}");

        // The untouched ciphertext still decrypts.
        assert_eq!(store.unprotect(&ciphertext).unwrap(), SECRET);
    }

    #[test]
    fn dpapi_handles_empty_input_without_panicking() {
        let store = DpapiSecretStore;
        // Observed on Windows 11 (build 26300): protecting zero bytes
        // gives a 230-byte blob that decrypts back to zero bytes. A clean
        // error from either call would also be acceptable; a panic, or
        // any non-empty plaintext, would not.
        if let Ok(ciphertext) = store.protect(&[]) {
            assert!(!ciphertext.is_empty());
            let plaintext = store.unprotect(&ciphertext);
            assert!(
                matches!(plaintext.as_deref(), Ok([]) | Err(_)),
                "empty input decrypted to {} bytes",
                plaintext.map(|p| p.len()).unwrap_or(0)
            );
        }
    }

    #[test]
    fn dpapi_ciphertexts_differ_between_calls_but_both_decrypt() {
        let store = DpapiSecretStore;
        let first = store.protect(SECRET).unwrap();
        let second = store.protect(SECRET).unwrap();
        assert_ne!(first, second);
        assert_eq!(store.unprotect(&first).unwrap(), SECRET);
        assert_eq!(store.unprotect(&second).unwrap(), SECRET);
    }

    #[test]
    fn blob_len_rejects_lengths_that_do_not_fit_in_u32() {
        assert_eq!(blob_len(0), Some(0));
        assert_eq!(blob_len(u32::MAX as usize), Some(u32::MAX));
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(blob_len(u32::MAX as usize + 1), None);
            assert_eq!(blob_len(usize::MAX), None);
        }
    }
}
