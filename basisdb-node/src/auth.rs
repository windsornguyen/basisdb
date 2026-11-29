//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Authentication for the Raft peer transport.

use std::fmt;

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use thiserror::Error;

const KEY_BYTES: usize = 32;
const SIGNATURE_BYTES: usize = 32;

type HmacSha256 = Hmac<Sha256>;

/// Shared 256-bit key for authenticating Raft peer messages.
#[derive(Clone)]
pub struct RaftKey([u8; KEY_BYTES]);

/// A configured Raft key is not exactly 32 hexadecimal bytes.
#[derive(Debug, Error)]
#[error("Raft key must be exactly 64 hexadecimal characters")]
pub struct InvalidRaftKey;

impl RaftKey {
    /// Parse a 64-character hexadecimal key.
    pub fn from_hex(value: &str) -> Result<Self, InvalidRaftKey> {
        decode_hex(value).map(Self).ok_or(InvalidRaftKey)
    }

    /// Start a signature over a body that arrives in pieces.
    pub(crate) fn signer(&self) -> Option<RaftSigner> {
        <HmacSha256 as KeyInit>::new_from_slice(&self.0).ok().map(RaftSigner)
    }

    pub(crate) fn signature(&self, body: &[u8]) -> Option<String> {
        let mut signer = self.signer()?;
        signer.update(body);
        Some(signer.finish())
    }

    pub(crate) fn verify(&self, body: &[u8], signature: &str) -> bool {
        let Some(mut signer) = self.signer() else {
            return false;
        };
        signer.update(body);
        signer.verify(signature)
    }
}

/// An HMAC over a Raft body, fed one piece at a time.
pub(crate) struct RaftSigner(HmacSha256);

impl RaftSigner {
    pub(crate) fn update(&mut self, piece: &[u8]) {
        self.0.update(piece);
    }

    pub(crate) fn finish(self) -> String {
        encode_hex(&self.0.finalize().into_bytes())
    }

    pub(crate) fn verify(self, signature: &str) -> bool {
        let Some(signature) = decode_hex::<SIGNATURE_BYTES>(signature) else {
            return false;
        };
        self.0.verify_slice(&signature).is_ok()
    }
}

impl fmt::Debug for RaftKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RaftKey([REDACTED])")
    }
}

pub(crate) fn decode_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != N * 2 {
        return None;
    }
    let mut decoded = [0; N];
    for (output, pair) in decoded.iter_mut().zip(value.as_bytes().as_chunks::<2>().0) {
        *output = nibble(pair[0])?.checked_mul(16)?.checked_add(nibble(pair[1])?)?;
    }
    Some(decoded)
}

fn nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invariant_signature_binds_key_and_body() {
        let key = RaftKey::from_hex(&"01".repeat(KEY_BYTES)).unwrap();
        let other_key = RaftKey::from_hex(&"02".repeat(KEY_BYTES)).unwrap();
        let signature = key.signature(b"message").unwrap();

        assert!(key.verify(b"message", &signature));
        assert!(!key.verify(b"tampered", &signature));
        assert!(!other_key.verify(b"message", &signature));
    }

    #[test]
    fn malformed_keys_and_signatures_are_rejected() {
        assert!(RaftKey::from_hex("short").is_err());
        assert!(RaftKey::from_hex(&"zz".repeat(KEY_BYTES)).is_err());
        let key = RaftKey::from_hex(&"01".repeat(KEY_BYTES)).unwrap();
        assert!(!key.verify(b"message", "invalid"));
    }
}
