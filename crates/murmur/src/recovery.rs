//! Opt-in recovery of finalized text. The persisted format holds no audio or target.
use crate::{
    core::CompletionEffect,
    local_delivery::{CopyBoard, CopyFailure, copy_transcript},
};
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, Generate, KeyInit, Payload},
};
use serde::{Deserialize, Serialize};
use std::io;

pub const RETENTION_SECONDS: u64 = 7 * 24 * 60 * 60;
const MAX_ENTRIES: usize = 20;
const MAX_TRANSCRIPT_BYTES: usize = 8 * 1024;
const FORMAT: &[u8] = b"Murmur history v1\0";

/// Missing data means history is off. Replacement must be atomic.
pub trait Storage {
    fn read(&self) -> io::Result<Option<Vec<u8>>>;
    fn replace(&mut self, bytes: Option<&[u8]>) -> io::Result<()>;
}

#[derive(Serialize, Deserialize)]
struct Entry {
    time: u64,
    text: String,
}

pub struct History<S> {
    storage: S,
    cipher: XChaCha20Poly1305,
}

impl<S: Storage> History<S> {
    pub fn new(storage: S, key: [u8; 32]) -> Self {
        Self {
            storage,
            cipher: XChaCha20Poly1305::new((&key).into()),
        }
    }

    pub fn into_storage(self) -> S {
        self.storage
    }

    pub fn enable(&mut self, now: u64) -> io::Result<()> {
        if self.load(now)?.is_none() {
            self.save(&[])?;
        }
        Ok(())
    }

    pub fn disable(&mut self) -> io::Result<()> {
        self.storage.replace(None)
    }

    pub fn entries(&mut self, now: u64) -> io::Result<Vec<String>> {
        Ok(self
            .load(now)?
            .unwrap_or_default()
            .into_iter()
            .rev()
            .map(|entry| entry.text)
            .collect())
    }

    pub fn record(&mut self, now: u64, effect: Option<&CompletionEffect>) -> io::Result<()> {
        let Some(CompletionEffect::Transcript(text)) = effect else {
            return Ok(());
        };
        let Some(mut entries) = self.load(now)? else {
            return Ok(());
        };
        if text.trim().is_empty() || text.len() > MAX_TRANSCRIPT_BYTES {
            return Ok(());
        }
        if entries.len() >= MAX_ENTRIES {
            entries.drain(..entries.len() - MAX_ENTRIES + 1);
        }
        entries.push(Entry {
            time: now,
            text: text.clone(),
        });
        self.save(&entries)
    }

    fn load(&mut self, now: u64) -> io::Result<Option<Vec<Entry>>> {
        let Some(blob) = self.storage.read()? else {
            return Ok(None);
        };
        let bytes = blob.strip_prefix(FORMAT).ok_or_else(invalid)?;
        let (nonce, ciphertext) = bytes.split_first_chunk::<24>().ok_or_else(invalid)?;
        let data = self
            .cipher
            .decrypt(
                &XNonce::from(*nonce),
                Payload {
                    msg: ciphertext,
                    aad: FORMAT,
                },
            )
            .map_err(|_| invalid())?;
        let mut entries: Vec<Entry> = serde_json::from_slice(&data).map_err(|_| invalid())?;
        let count = entries.len();
        entries.retain(|entry| now.saturating_sub(entry.time) < RETENTION_SECONDS);
        if count != entries.len() {
            self.save(&entries)?;
        }
        Ok(Some(entries))
    }

    fn save(&mut self, entries: &[Entry]) -> io::Result<()> {
        let nonce = <[u8; 24]>::try_generate()
            .map_err(|_| io::Error::other("History randomness unavailable"))?;
        let data = serde_json::to_vec(entries).map_err(|_| invalid())?;
        let ciphertext = self
            .cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &data,
                    aad: FORMAT,
                },
            )
            .map_err(|_| invalid())?;
        let mut blob = FORMAT.to_vec();
        blob.extend_from_slice(&nonce);
        blob.extend_from_slice(&ciphertext);
        self.storage.replace(Some(&blob))
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Cannot unlock dictation history",
    )
}

/// Retry only the chosen clipboard write. No delivery target enters this path.
pub fn copy_selected(
    board: &mut impl CopyBoard,
    pending_restore: bool,
    transcripts: &[impl AsRef<str>],
    selected: Option<usize>,
) -> Result<(), CopyFailure> {
    if let Some(text) = selected.and_then(|index| transcripts.get(index)) {
        copy_transcript(board, pending_restore, text.as_ref())?;
    }
    Ok(())
}
