//! Streaming age encryption for archived recordings. No key files or plaintext staging.
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::sync::Arc;

use age::{Decryptor, Encryptor, stream, x25519};
use bech32::ToBase32;
use zeroize::Zeroizing;

/// A library's media identity. Deliberately neither printable nor serializable.
#[derive(Clone)]
pub struct MediaKey(Arc<x25519::Identity>);

/// Seekable input for the Ogg reader, including pre-encryption archives.
pub trait MediaRead: Read + Seek + Send {}
impl<T: Read + Seek + Send> MediaRead for T {}

impl MediaKey {
    /// Derive from the same master that Recovery Key enrollment wraps.
    /// The HKDF label and age identity encoding are persistent format choices.
    pub fn derive(master: &[u8; 32]) -> Self {
        let mut secret = Zeroizing::new([0u8; 32]);
        hkdf::Hkdf::<sha2::Sha256>::new(None, master)
            .expand(b"media", &mut *secret)
            .expect("32 bytes is a valid HKDF-SHA256 output length");
        // age accepts an identity via its Bech32 representation.
        let encoded = Zeroizing::new(
            bech32::encode(
                "age-secret-key-",
                secret.to_base32(),
                bech32::Variant::Bech32,
            )
            .expect("valid age identity prefix"),
        );
        Self(Arc::new(
            encoded.parse().expect("valid 32-byte age identity"),
        ))
    }

    /// Call finish on the returned writer before syncing or publishing.
    pub fn encrypt<W: Write>(&self, output: W) -> io::Result<stream::StreamWriter<W>> {
        let recipient = self.0.to_public();
        Encryptor::with_recipients(std::iter::once(&recipient as &dyn age::Recipient))
            .map_err(io::Error::other)?
            .wrap_output(output)
    }

    /// Authentication errors propagate through the final read.
    pub fn decrypt<R: Read>(&self, input: R) -> io::Result<stream::StreamReader<R>> {
        Decryptor::new(input)
            .map_err(io::Error::other)?
            .decrypt(std::iter::once(self.0.as_ref() as &dyn age::Identity))
            .map_err(io::Error::other)
    }

    /// Legacy tracks have no age suffix. Never fall back on decryption failure.
    pub fn open(&self, path: &Path) -> io::Result<Box<dyn MediaRead>> {
        let file = File::open(path)?;
        if path.extension().is_some_and(|ext| ext == "age") {
            Ok(Box::new(self.decrypt(file)?))
        } else {
            Ok(Box::new(file))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Existing encrypted recordings open only while this derivation is stable.
    /// If a dependency update changes the recipient, fix the code, not the value.
    #[test]
    fn derived_recipient_is_a_persistent_format() {
        let key = MediaKey::derive(&[7; 32]);
        assert_eq!(
            key.0.to_public().to_string(),
            "age1cvd4m050cdqx3n9peal9qtunrqda9n85phfl750ur2ha7sr9930qu9l46y"
        );
    }
}
