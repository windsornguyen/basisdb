//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::ops::Range;
use std::sync::Arc;

use basisdb_crypto::{AuthenticatedCipher, ClusterKey, HEADER_LEN, Layout, TRAILER};
use bytes::Bytes;
use object_store::path::Path;
use object_store::{GetOptions, GetRange, ObjectMeta, ObjectStore, Result};

use super::error;

/// An immutable encrypted object pinned to the version observed when opened.
#[derive(Debug)]
pub struct EncryptedObject {
    store: Arc<dyn ObjectStore>,
    options: GetOptions,
    cipher: AuthenticatedCipher,
    layout: Layout,
    meta: ObjectMeta,
}

impl EncryptedObject {
    /// Open a file header and trailer without fetching its contents.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        key: &ClusterKey,
        path: &Path,
        mut options: GetOptions,
    ) -> Result<Self> {
        options.head = true;
        options.range = None;
        let head = store.get_opts(path, options.clone()).await?;
        Self::from_head(store, key, path, options, head).await
    }

    pub(crate) async fn from_head(
        store: Arc<dyn ObjectStore>,
        key: &ClusterKey,
        path: &Path,
        mut options: GetOptions,
        head: object_store::GetResult,
    ) -> Result<Self> {
        let physical = head.meta.size;
        if physical < HEADER_LEN as u64 + TRAILER {
            return Err(error(basisdb_crypto::Error::Corruption));
        }
        options.head = false;
        options.if_match.clone_from(&head.meta.e_tag);
        options.version.clone_from(&head.meta.version);
        let fetch = |range: Range<u64>| {
            let mut options = options.clone();
            options.range = Some(GetRange::Bounded(range));
            let store = store.clone();
            async move { store.get_opts(path, options).await?.bytes().await }
        };
        let header = fetch(0..HEADER_LEN as u64).await?;
        let cipher = AuthenticatedCipher::open(key, &header).map_err(error)?;
        let trailer = fetch(physical - TRAILER..physical).await?;
        let layout = Layout::open(&cipher, physical, &trailer).map_err(error)?;
        let mut meta = head.meta;
        meta.size = layout.len;
        Ok(Self { store, options, cipher, layout, meta })
    }

    /// Metadata expressed in plaintext bytes, retaining the backing object's version.
    pub fn metadata(&self) -> &ObjectMeta {
        &self.meta
    }

    pub(crate) fn matches(&self, meta: &ObjectMeta) -> bool {
        (meta.e_tag.is_some() || meta.version.is_some())
            && meta.e_tag == self.meta.e_tag
            && meta.version == self.meta.version
            && self.layout.physical_len().is_ok_and(|len| len == meta.size)
    }

    /// Fetch and verify only the encrypted frames intersecting `range`.
    pub async fn read(&self, range: Range<u64>) -> Result<Bytes> {
        self.read_with_options(range, self.options.clone()).await
    }

    pub(crate) async fn read_with_options(
        &self,
        range: Range<u64>,
        mut options: GetOptions,
    ) -> Result<Bytes> {
        let physical = self.layout.range(&range).map_err(error)?;
        if range.is_empty() {
            return Ok(Bytes::new());
        }
        options.head = false;
        options.if_match.clone_from(&self.meta.e_tag);
        options.version.clone_from(&self.meta.version);
        options.range = Some(GetRange::Bounded(physical));
        let raw = self.store.get_opts(&self.meta.location, options).await?.bytes().await?;
        self.layout.decode(&self.cipher, range, &raw).map(Bytes::from).map_err(error)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use basisdb_crypto::Encoder;
    use object_store::{ObjectStoreExt, memory::InMemory};

    #[tokio::test]
    async fn ranges_and_copies_keep_logical_offsets() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let key = ClusterKey::from_bytes(&[3; 32]).unwrap();
        let (cipher, header) = AuthenticatedCipher::create(&key).unwrap();
        let plain = vec![17; 100_000];
        let mut encoder = Encoder::new(cipher);
        let mut raw = header.to_vec();
        raw.extend(encoder.push(&plain).unwrap());
        raw.extend(encoder.finish().unwrap());
        let path = Path::from("source");
        store.put(&path, raw.into()).await.unwrap();
        store.copy(&path, &Path::from("copy")).await.unwrap();
        for path in [path, Path::from("copy")] {
            let file = EncryptedObject::open(store.clone(), &key, &path, GetOptions::default())
                .await
                .unwrap();
            assert_eq!(file.metadata().size, 100_000);
            assert_eq!(file.read(4095..8193).await.unwrap(), plain[4095..8193]);
            assert!(file.read(0..100_001).await.is_err());
            assert!(file.read(17..17).await.unwrap().is_empty());
        }
    }
}
