//! Encryption of small secrets at rest (spec 3.6, 3.9). The device's
//! private key is stored through [`SecretStore`]; the Windows
//! implementation lives in `yoink-platform-windows`, a fake for tests in
//! `yoink-testkit`.

/// Why a [`SecretStore`] operation failed. The message carries an OS error
/// code or a short description only, never any part of the secret.
#[derive(Debug, thiserror::Error)]
pub enum SecretStoreError {
    /// The plaintext could not be encrypted.
    #[error("protecting the secret failed: {0}")]
    Protect(String),

    /// The ciphertext could not be decrypted.
    #[error("unprotecting the secret failed (corrupted data or a different user): {0}")]
    Unprotect(String),
}

/// Encrypts small secrets at rest for the current OS user.
pub trait SecretStore: Send + Sync + 'static {
    /// Encrypts `plaintext`. The result is opaque and only meaningful to
    /// [`SecretStore::unprotect`] on the same store for the same user.
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, SecretStoreError>;

    /// Decrypts bytes produced by [`SecretStore::protect`]. Fails if they
    /// were altered or were protected for a different user.
    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, SecretStoreError>;
}
