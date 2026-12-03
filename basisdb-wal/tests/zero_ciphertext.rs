//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![allow(clippy::unwrap_used)]

use basisdb_crypto::{ClusterKey, FileCipher, HEADER_LEN};
use basisdb_wal::{RecordKind, Wal, WalOptions};

#[test]
fn written_zero_ciphertext_round_trips_without_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
    let mut wal = Wal::open_encrypted(dir.path(), WalOptions::default(), key.clone()).unwrap();
    let path = dir.path().join("00000000000000000000.wal");
    let raw = fs_err::read(&path).unwrap();
    let cipher = FileCipher::open(&key, &raw[..HEADER_LEN]).unwrap();
    // Matching the keystream produces valid zero ciphertext without changing disk bytes.
    let mut payload = vec![0; 256];
    cipher.apply(32, &mut payload).unwrap();
    assert!(payload.iter().any(|&byte| byte != 0));
    wal.append(RecordKind::new(1).unwrap(), &payload).unwrap();
    wal.sync().unwrap();
    let raw = fs_err::read(&path).unwrap();
    assert_eq!(&raw[HEADER_LEN + 32..HEADER_LEN + 32 + payload.len()], vec![0; 256]);
    let records = wal.records().unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(records[0].record.payload, payload);
    drop(wal);
    let reopened = Wal::open_encrypted(dir.path(), WalOptions::default(), key).unwrap();
    let records = reopened.records().unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(records[0].record.payload, payload);
}

#[test]
fn zero_ciphertext_reads_ignore_buffer_boundaries() {
    use basisdb_crypto::LogFile;
    use std::io::{Read, Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let key = ClusterKey::from_bytes(&[7; 32]).unwrap();
    let mut file = LogFile::create(&path, Some(&key)).unwrap();
    let raw = fs_err::read(&path).unwrap();
    let cipher = FileCipher::open(&key, &raw[..HEADER_LEN]).unwrap();
    let mut expected = vec![0; 1025];
    cipher.apply(0, &mut expected).unwrap();
    assert!(expected.iter().any(|&byte| byte != 0));
    file.write_all(&expected).unwrap();
    file.sync_all().unwrap();
    assert_eq!(&fs_err::read(&path).unwrap()[HEADER_LEN..], vec![0; expected.len()]);
    for size in [1, 16, 31, 32, 511, 512, 513, 1025] {
        let mut actual = vec![0; expected.len()];
        file.seek(SeekFrom::Start(0)).unwrap();
        for part in actual.chunks_mut(size) {
            file.read_exact(part).unwrap();
        }
        assert_eq!(actual, expected);
        for (n, part) in actual.chunks_mut(size).enumerate() {
            part.fill(0);
            file.read_exact_at(part, (n * size) as u64).unwrap();
        }
        assert_eq!(actual, expected);
    }
}
