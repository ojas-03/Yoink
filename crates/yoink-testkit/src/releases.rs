//! Made-up releases of Yoink, and keys to sign them with.
#![allow(clippy::expect_used)]

use std::ops::ControlFlow;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use minisign::{KeyAlgorithm, KeyPair};
use yoink_platform::{GetError, Releases};

/// A key as the owner has one, but without a passphrase.
pub struct FakeKey(KeyPair);

impl Default for FakeKey {
    fn default() -> Self {
        let pair = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519);
        Self(pair.expect("random numbers"))
    }
}

impl FakeKey {
    /// The half that everybody may have, as minisign writes it into a file.
    pub fn public(&self) -> String {
        self.0.pk.to_box().expect("a public key").into_string()
    }

    /// The signature for `program`, which also says `comment`.
    pub fn sign(&self, program: &[u8], comment: &str) -> String {
        let signed = minisign::sign(None, &self.0.sk, program, Some(comment), None);
        signed.expect("a signature").into_string()
    }
}

/// What is there, and what was asked for.
#[derive(Default)]
struct Release {
    signature: Option<String>,
    program: Vec<u8>,
    gone: bool,
    asked: Vec<String>,
}

/// `Arc`-shared, so a clone kept by the test looks at the engine's copy.
#[derive(Clone, Default)]
pub struct FakeReleases(Arc<Mutex<Release>>);

impl FakeReleases {
    fn lock(&self) -> MutexGuard<'_, Release> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The newest release is `program` with this signature from now on.
    pub fn publish(&self, program: &[u8], signature: String) {
        let mut release = self.lock();
        release.program = program.to_vec();
        release.signature = Some(signature);
    }

    /// Nobody can be reached any more.
    pub fn go_offline(&self) {
        self.lock().gone = true;
    }

    /// Everything it was asked for: the version, or "newest", and the file.
    pub fn asked(&self) -> Vec<String> {
        self.lock().asked.clone()
    }
}

impl Releases for FakeReleases {
    fn get(
        &self,
        of: Option<&str>,
        name: &str,
        limit: u64,
        progress: &mut dyn FnMut(u64, Option<u64>) -> ControlFlow<()>,
    ) -> Result<Vec<u8>, GetError> {
        let file = {
            let mut release = self.lock();
            release
                .asked
                .push(format!("{} {name}", of.unwrap_or("newest")));
            if release.gone {
                return Err(GetError::Unreachable);
            }
            if name.ends_with(".minisig") {
                let signature = release.signature.clone();
                signature.ok_or(GetError::Missing)?.into_bytes()
            } else {
                release.program.clone()
            }
        };
        let all = file.len() as u64;
        if all > limit {
            return Err(GetError::TooLarge);
        }
        for so_far in [all / 4, all] {
            if progress(so_far, Some(all)).is_break() {
                return Err(GetError::Unreachable);
            }
        }
        Ok(file)
    }
}
