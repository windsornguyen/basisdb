//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![allow(clippy::unwrap_used)]

use basisdb_crypto::{ClusterKey, HEADER_LEN};
use basisdb_wal::{RecordKind, Wal, WalError, WalOptions};
use std::io::{Read, Seek, SeekFrom, Write};

fn key() -> ClusterKey {
    ClusterKey::from_bytes(&[7; 32]).unwrap()
}

#[test]
fn recovery_never_reuses_an_encrypted_tail() {
    let dir = tempfile::tempdir().unwrap();
    let options = WalOptions::default();
    let kind = RecordKind::new(1).unwrap();
    let mut wal = Wal::open_encrypted(dir.path(), options.clone(), key()).unwrap();
    let first = wal.append(kind, [17; 2000]).unwrap();
    wal.sync().unwrap();
    let tail = wal.append(kind, [18; 2000]).unwrap();
    drop(wal);
    let path = dir.path().join(format!("{:020}.wal", tail.segment_id));
    let file = fs_err::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_len(HEADER_LEN as u64 + tail.offset + 100).unwrap();
    drop(file);
    let before = fs_err::read(&path).unwrap();
    let mut wal = Wal::open_encrypted(dir.path(), options.clone(), key()).unwrap();
    let next = wal.append(kind, [19; 2000]).unwrap();
    assert!(next.segment_id > tail.segment_id);
    wal.sync().unwrap();
    let records = wal.records().unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].lsn, first);
    assert_eq!(records[1].record.payload, [19; 2000]);
    let sealed = fs_err::read(&path).unwrap();
    assert_eq!(sealed, before[..HEADER_LEN + usize::try_from(tail.offset).unwrap()]);
    assert!(!sealed.windows(32).any(|bytes| bytes == [17; 32]));
    drop(wal);
    assert!(Wal::open(dir.path(), options.clone()).is_err());
    assert!(
        Wal::open_encrypted(dir.path(), options, ClusterKey::from_bytes(&[8; 32]).unwrap())
            .is_err()
    );
}

#[test]
fn synced_ciphertext_damage_is_not_recovered_as_a_torn_write() {
    let dir = tempfile::tempdir().unwrap();
    let mut wal = Wal::open_encrypted(dir.path(), WalOptions::default(), key()).unwrap();
    let lsn = wal.append(RecordKind::new(1).unwrap(), [17; 2000]).unwrap();
    wal.sync().unwrap();
    drop(wal);
    let path = dir.path().join(format!("{:020}.wal", lsn.segment_id));
    let mut file = fs_err::OpenOptions::new().read(true).write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(HEADER_LEN as u64 + 40)).unwrap();
    let mut byte = [0];
    file.read_exact(&mut byte).unwrap();
    byte[0] ^= 1;
    file.seek(SeekFrom::Current(-1)).unwrap();
    file.write_all(&byte).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(matches!(
        Wal::open_encrypted(dir.path(), WalOptions::default(), key()),
        Err(WalError::CorruptRecord { .. })
    ));
}

#[test]
fn capacity_counts_encryption_headers() {
    let dir = tempfile::tempdir().unwrap();
    let options =
        WalOptions { segment_size: 64, max_size: HEADER_LEN as u64 + 64, sync_on_append: true };
    let mut wal = Wal::open_encrypted(dir.path(), options.clone(), key()).unwrap();
    wal.append(RecordKind::new(1).unwrap(), [17; 32]).unwrap();
    drop(wal);
    let mut wal = Wal::open_encrypted(dir.path(), options, key()).unwrap();
    assert!(matches!(wal.append(RecordKind::new(1).unwrap(), []), Err(WalError::WalFull { .. })));
    assert_eq!(wal.records().unwrap().count(), 1);
}
