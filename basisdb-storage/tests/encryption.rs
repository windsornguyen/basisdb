//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//
#![allow(clippy::unwrap_used)]

use async_trait::async_trait;
use basisdb_crypto::ClusterKey;
use basisdb_storage::encryption::EncryptedStore;
use futures_util::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Debug)]
struct Metered {
    inner: object_store::memory::InMemory,
    bytes: AtomicU64,
}

impl std::fmt::Display for Metered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Metered")
    }
}

#[async_trait]
impl ObjectStore for Metered {
    async fn put_opts(&self, p: &Path, data: PutPayload, opts: PutOptions) -> Result<PutResult> {
        self.inner.put_opts(p, data, opts).await
    }
    async fn put_multipart_opts(
        &self,
        p: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(p, opts).await
    }
    async fn get_opts(&self, p: &Path, opts: GetOptions) -> Result<GetResult> {
        let head = opts.head;
        let result = self.inner.get_opts(p, opts).await?;
        if !head {
            self.bytes.fetch_add(result.range.end - result.range.start, Ordering::Relaxed);
        }
        Ok(result)
    }
    fn delete_stream(
        &self,
        p: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(p)
    }
    fn list(&self, p: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(p)
    }
    async fn list_with_delimiter(&self, p: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(p).await
    }
    async fn copy_opts(&self, a: &Path, b: &Path, opts: CopyOptions) -> Result<()> {
        self.inner.copy_opts(a, b, opts).await
    }
}

#[tokio::test]
async fn small_reads_fetch_one_frame_and_cache_only_the_current_file_header() {
    let raw = Arc::new(Metered {
        inner: object_store::memory::InMemory::new(),
        bytes: AtomicU64::new(0),
    });
    let store = EncryptedStore::new(raw.clone(), ClusterKey::from_bytes(&[7; 32]).unwrap());
    let path = Path::from("large-file");
    store.put(&path, vec![17; 4 << 20].into()).await.unwrap();
    assert_eq!(store.get_range(&path, 5000..5016).await.unwrap(), vec![17; 16]);
    assert_eq!(raw.bytes.swap(0, Ordering::Relaxed), 512 + 16 + 4100);
    assert_eq!(store.get_range(&path, 5000..5016).await.unwrap(), vec![17; 16]);
    assert_eq!(raw.bytes.swap(0, Ordering::Relaxed), 4100);
    store.put(&path, vec![18; 4 << 20].into()).await.unwrap();
    assert_eq!(store.get_range(&path, 5000..5016).await.unwrap(), vec![18; 16]);
    assert_eq!(raw.bytes.load(Ordering::Relaxed), 512 + 16 + 4100);
}
