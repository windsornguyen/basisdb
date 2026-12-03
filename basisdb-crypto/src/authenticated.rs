//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use aes_gcm::{Aes256Gcm, KeyInit, aead::AeadInPlace};
use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::{ClusterKey, Error, HEADER_LEN};

/// Authentication bytes appended to every encrypted unit.
pub const TAG_LEN: usize = 16;
const MAGIC: &[u8; 8] = b"BDBCRYPT";
const SUITE: &[u8; 8] = b"AESGCM\0\0";

/// A fresh file key with authenticated identity and domain-separated unit nonces.
#[derive(Clone)]
pub struct AuthenticatedCipher {
    key: Zeroizing<[u8; 32]>,
    id: [u8; 16],
}

impl std::fmt::Debug for AuthenticatedCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthenticatedCipher([redacted])")
    }
}

impl AuthenticatedCipher {
    /// Generate a file key and authenticate every byte of its sector-sized header.
    pub fn create(cluster: &ClusterKey) -> Result<(Self, [u8; HEADER_LEN]), Error> {
        let mut header = [0; HEADER_LEN];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(SUITE);
        header[16..48].copy_from_slice(&cluster.id());
        getrandom::fill(&mut header[48..96]).map_err(Error::Random)?;
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(key.as_mut()).map_err(Error::Random)?;
        let mut wrapped = Zeroizing::new(key.to_vec());
        let wrap = Self::wrap_key(cluster, &header[48..80])?;
        // The random 256-bit salt makes this wrapping key unique to this header.
        Aes256Gcm::new((&*wrap).into())
            .encrypt_in_place((&[0; 12]).into(), &header, &mut *wrapped)
            .map_err(|_| Error::Corruption)?;
        header[96..144].copy_from_slice(&wrapped);
        let id = header[80..96].try_into().map_err(|_| Error::Corruption)?;
        Ok((Self { key, id }, header))
    }

    /// Reject unauthenticated headers, including the previous CTR representation.
    pub fn open(cluster: &ClusterKey, header: &[u8]) -> Result<Self, Error> {
        let mut aad: [u8; HEADER_LEN] = header.try_into().map_err(|_| Error::Corruption)?;
        if &aad[..8] != MAGIC || &aad[8..16] != SUITE {
            return Err(Error::Corruption);
        }
        if aad[16..48] != cluster.id() {
            return Err(Error::WrongKey);
        }
        let mut wrapped = Zeroizing::new(aad[96..144].to_vec());
        aad[96..144].fill(0);
        let wrap = Self::wrap_key(cluster, &aad[48..80])?;
        Aes256Gcm::new((&*wrap).into())
            .decrypt_in_place((&[0; 12]).into(), &aad, &mut *wrapped)
            .map_err(|_| Error::Corruption)?;
        let key = Zeroizing::new(wrapped.as_slice().try_into().map_err(|_| Error::Corruption)?);
        let id = aad[80..96].try_into().map_err(|_| Error::Corruption)?;
        Ok(Self { key, id })
    }

    /// Identity authenticated by the wrapped key and every encrypted unit.
    pub fn id(&self) -> [u8; 16] {
        self.id
    }

    /// Seal one unit exactly once for this file key, domain and sequence number.
    pub fn seal(
        &self,
        domain: u32,
        sequence: u64,
        aad: &[u8],
        bytes: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let (nonce, context) = self.context(domain, sequence, aad);
        Aes256Gcm::new((&*self.key).into())
            .encrypt_in_place((&nonce).into(), &context, bytes)
            .map_err(|_| Error::Offset)
    }

    /// Authenticate before exposing plaintext, clearing the buffer on failure.
    pub fn unseal(
        &self,
        domain: u32,
        sequence: u64,
        aad: &[u8],
        bytes: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let (nonce, context) = self.context(domain, sequence, aad);
        if Aes256Gcm::new((&*self.key).into())
            .decrypt_in_place((&nonce).into(), &context, bytes)
            .is_err()
        {
            bytes.fill(0);
            bytes.clear();
            return Err(Error::Corruption);
        }
        Ok(())
    }

    fn context(&self, domain: u32, sequence: u64, aad: &[u8]) -> ([u8; 12], Vec<u8>) {
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&domain.to_be_bytes());
        nonce[4..].copy_from_slice(&sequence.to_be_bytes());
        let mut context = self.id.to_vec();
        context.extend_from_slice(aad);
        (nonce, context)
    }

    fn wrap_key(cluster: &ClusterKey, salt: &[u8]) -> Result<Zeroizing<[u8; 32]>, Error> {
        let mut key = Zeroizing::new([0; 32]);
        Hkdf::<Sha256>::new(Some(salt), cluster.0.as_ref())
            .expand(b"basisdb file wrapping\0", key.as_mut())
            .map_err(|_| Error::Corruption)?;
        Ok(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_authenticate_every_byte() {
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        let (cipher, header) = AuthenticatedCipher::create(&key).unwrap();
        assert_eq!(AuthenticatedCipher::open(&key, &header).unwrap().id(), cipher.id());
        assert_ne!(AuthenticatedCipher::create(&key).unwrap().0.id(), cipher.id());
        let mut old = header;
        old[8..16].fill(0);
        assert!(AuthenticatedCipher::open(&key, &old).is_err());
        for at in 0..HEADER_LEN {
            let mut damaged = header;
            damaged[at] ^= 1;
            assert!(AuthenticatedCipher::open(&key, &damaged).is_err());
        }
        assert!(
            AuthenticatedCipher::open(&ClusterKey::from_bytes(&[8; 32]).unwrap(), &header).is_err()
        );
    }

    #[test]
    fn units_reject_damage_wrong_position_context_and_file() {
        let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
        let (cipher, _) = AuthenticatedCipher::create(&key).unwrap();
        let (other, _) = AuthenticatedCipher::create(&key).unwrap();
        let mut sealed = b"payload".to_vec();
        cipher.seal(1, 3, b"header", &mut sealed).unwrap();
        for at in 0..sealed.len() {
            let mut bytes = sealed.clone();
            bytes[at] ^= 1;
            assert!(cipher.unseal(1, 3, b"header", &mut bytes).is_err());
            assert_eq!(bytes, [] as [u8; 0]);
        }
        for (file, domain, sequence, aad) in [
            (&cipher, 2, 3, b"header".as_slice()),
            (&cipher, 1, 4, b"header".as_slice()),
            (&cipher, 1, 3, b"changed".as_slice()),
            (&other, 1, 3, b"header".as_slice()),
        ] {
            assert!(file.unseal(domain, sequence, aad, &mut sealed.clone()).is_err());
        }
        cipher.unseal(1, 3, b"header", &mut sealed).unwrap();
        assert_eq!(sealed, b"payload");
    }
}
