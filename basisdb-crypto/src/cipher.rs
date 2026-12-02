//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use aes::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use aes_kw::KekAes256;
use zeroize::Zeroizing;

use crate::{ClusterKey, Error};

/// A sector-sized header keeps WAL sector boundaries unchanged.
pub const HEADER_LEN: usize = 512;
const MAGIC: &[u8; 8] = b"BDBCRYPT";
const CHECKSUM: usize = HEADER_LEN - 4;

/// One file's AES-256-CTR key and counter prefix.
///
/// Writes must be append-only. Rewriting an offset requires a new file key.
#[derive(Clone)]
pub struct FileCipher {
    key: Zeroizing<[u8; 32]>,
    iv: [u8; 16],
}

impl std::fmt::Debug for FileCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileCipher([redacted])")
    }
}

impl FileCipher {
    /// Generate an independent file key and its wrapped on-disk header.
    pub fn create(cluster: &ClusterKey) -> Result<(Self, [u8; HEADER_LEN]), Error> {
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(key.as_mut()).map_err(Error::Random)?;
        let mut iv = [0; 16];
        getrandom::fill(&mut iv[..8]).map_err(Error::Random)?;
        let mut header = [0; HEADER_LEN];
        header[..8].copy_from_slice(MAGIC);
        header[16..48].copy_from_slice(&cluster.id());
        let kek = KekAes256::from(*cluster.0);
        kek.wrap(key.as_ref(), &mut header[48..88]).map_err(|_| Error::Corruption)?;
        header[88..104].copy_from_slice(&iv);
        let crc = crc32fast::hash(&header[..CHECKSUM]);
        header[CHECKSUM..].copy_from_slice(&crc.to_le_bytes());
        Ok((Self { key, iv }, header))
    }

    /// Open a header, rejecting damage and unavailable cluster keys.
    pub fn open(cluster: &ClusterKey, header: &[u8]) -> Result<Self, Error> {
        if header.len() != HEADER_LEN
            || &header[..8] != MAGIC
            || header[8..16].iter().chain(&header[104..CHECKSUM]).any(|&b| b != 0)
            || header[CHECKSUM..] != crc32fast::hash(&header[..CHECKSUM]).to_le_bytes()
        {
            return Err(Error::Corruption);
        }
        if header[16..48] != cluster.id() {
            return Err(Error::WrongKey);
        }
        let mut key = Zeroizing::new([0; 32]);
        KekAes256::from(*cluster.0)
            .unwrap(&header[48..88], key.as_mut())
            .map_err(|_| Error::WrongKey)?;
        let mut iv = [0; 16];
        iv.copy_from_slice(&header[88..104]);
        if iv[8..].iter().any(|&b| b != 0) {
            return Err(Error::Corruption);
        }
        Ok(Self { key, iv })
    }

    /// Encrypt or decrypt bytes at a logical byte offset without reading preceding data.
    pub fn apply(&self, offset: u64, bytes: &mut [u8]) -> Result<(), Error> {
        let len = u64::try_from(bytes.len()).map_err(|_| Error::Offset)?;
        offset.checked_add(len).ok_or(Error::Offset)?;
        let mut cipher = ctr::Ctr64BE::<aes::Aes256>::new((&*self.key).into(), (&self.iv).into());
        cipher.try_seek(offset).map_err(|_| Error::Offset)?;
        cipher.try_apply_keystream(bytes).map_err(|_| Error::Offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctr_matches_nist_aes256_vector() {
        let key = hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let cipher = FileCipher {
            key: Zeroizing::new(key.try_into().unwrap()),
            iv: hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff").try_into().unwrap(),
        };
        let mut bytes = hex("6bc1bee22e409f96e93d7e117393172a");
        cipher.apply(0, &mut bytes).unwrap();
        assert_eq!(bytes, hex("601ec313775789a5b7a7f504bbf3d228"));
    }

    #[test]
    fn file_keys_are_independent_and_offsets_round_trip() {
        let cluster = ClusterKey::from_bytes(&[7; 32]).unwrap();
        let (cipher, header) = FileCipher::create(&cluster).unwrap();
        let (_, second) = FileCipher::create(&cluster).unwrap();
        assert_ne!(header, second);
        let opened = FileCipher::open(&cluster, &header).unwrap();
        let original = (0..4099).map(|n| u8::try_from(n % 251).unwrap()).collect::<Vec<_>>();
        let mut encrypted = original.clone();
        cipher.apply(0, &mut encrypted).unwrap();
        for offset in [0, 1, 15, 16, 17, 511, 512, 4098] {
            let mut part = encrypted[offset..].to_vec();
            opened.apply(offset as u64, &mut part).unwrap();
            assert_eq!(part, original[offset..]);
        }
        assert!(matches!(cipher.apply(u64::MAX, &mut [0; 1]), Err(Error::Offset)));
    }

    #[test]
    fn headers_reject_wrong_keys_damage_and_truncation() {
        let cluster = ClusterKey::from_bytes(&[7; 32]).unwrap();
        let (_, header) = FileCipher::create(&cluster).unwrap();
        let wrong = ClusterKey::from_bytes(&[8; 32]).unwrap();
        assert!(matches!(FileCipher::open(&wrong, &header), Err(Error::WrongKey)));
        for index in 0..HEADER_LEN {
            let mut damaged = header;
            damaged[index] ^= 1;
            assert!(matches!(FileCipher::open(&cluster, &damaged), Err(Error::Corruption)));
            assert!(matches!(FileCipher::open(&cluster, &header[..index]), Err(Error::Corruption)));
        }
        let mut forged_id = header;
        forged_id[16..48].copy_from_slice(&wrong.id());
        let crc = crc32fast::hash(&forged_id[..CHECKSUM]);
        forged_id[CHECKSUM..].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(FileCipher::open(&wrong, &forged_id), Err(Error::WrongKey)));
    }

    fn hex(input: &str) -> Vec<u8> {
        (0..input.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&input[i..i + 2], 16).unwrap())
            .collect()
    }
}
