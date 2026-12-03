//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

use std::sync::Arc;

use async_trait::async_trait;
use basisdb_crypto::{
    AuthenticatedCipher, ClusterKey, Encoder, FRAME, HEADER_LEN, TAG_LEN, TRAILER,
};
use futures_util::{
    StreamExt, TryStreamExt,
    stream::{self, BoxStream},
};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};

use super::{EncryptedObject, EncryptedUpload, error};

/// Encrypt every object while preserving conditional writes, copies, and logical ranges.
#[derive(Debug)]
pub struct EncryptedStore {
    inner: Arc<dyn ObjectStore>,
    key: ClusterKey,
    headers: quick_cache::sync::Cache<Path, Arc<EncryptedObject>>,
}

impl EncryptedStore {
    /// Wrap a cluster's backing object store.
    pub fn new(inner: Arc<dyn ObjectStore>, key: ClusterKey) -> Self {
        Self { inner, key, headers: quick_cache::sync::Cache::new(1024) }
    }
}

impl std::fmt::Display for EncryptedStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EncryptedStore({})", self.inner)
    }
}

fn logical_meta(mut meta: ObjectMeta) -> Result<ObjectMeta> {
    let body = meta
        .size
        .checked_sub(HEADER_LEN as u64 + TRAILER)
        .ok_or_else(|| error(basisdb_crypto::Error::Corruption))?;
    let len = body
        .checked_sub(body.div_ceil(FRAME + TAG_LEN as u64) * TAG_LEN as u64)
        .ok_or_else(|| error(basisdb_crypto::Error::Corruption))?;
    if (basisdb_crypto::Layout { len }).physical_len().map_err(error)? != meta.size {
        return Err(error(basisdb_crypto::Error::Corruption));
    }
    meta.size = len;
    Ok(meta)
}

#[async_trait]
impl ObjectStore for EncryptedStore {
    async fn put_opts(
        &self,
        path: &Path,
        payload: PutPayload,
        options: PutOptions,
    ) -> Result<PutResult> {
        let (cipher, header) = AuthenticatedCipher::create(&self.key).map_err(error)?;
        let mut encoder = Encoder::new(cipher);
        let mut raw = header.to_vec();
        for bytes in payload {
            raw.extend(encoder.push(&bytes).map_err(error)?);
        }
        raw.extend(encoder.finish().map_err(error)?);
        self.inner.put_opts(path, raw.into(), options).await
    }

    async fn put_multipart_opts(
        &self,
        path: &Path,
        options: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        Ok(Box::new(EncryptedUpload::create(&*self.inner, &self.key, path, options).await?))
    }

    async fn get_opts(&self, path: &Path, options: GetOptions) -> Result<GetResult> {
        let mut head_options = options.clone();
        head_options.head = true;
        head_options.range = None;
        let head = self.inner.get_opts(path, head_options).await?;
        let mut meta = head.meta.clone();
        let attributes = head.attributes.clone();
        let extensions = head.extensions.clone();
        let file =
            if let Some(file) = self.headers.get(path).filter(|file| file.matches(&head.meta)) {
                file
            } else {
                let file = Arc::new(
                    EncryptedObject::from_head(
                        self.inner.clone(),
                        &self.key,
                        path,
                        options.clone(),
                        head,
                    )
                    .await?,
                );
                self.headers.insert(path.clone(), file.clone());
                file
            };
        meta.size = file.metadata().size;
        let range = options.range.as_ref().map_or_else(
            || Ok(0..file.metadata().size),
            |range| {
                range.as_range(file.metadata().size).map_err(|source| {
                    object_store::Error::Generic { store: "encrypted", source: Box::new(source) }
                })
            },
        )?;
        let requested = if options.head { range.end..range.end } else { range.clone() };
        let payload = stream::try_unfold(
            (file, requested, options),
            |(file, mut remaining, options)| async move {
                if remaining.is_empty() {
                    return Ok(None);
                }
                let end = remaining.start.saturating_add(1 << 20).min(remaining.end);
                let bytes = file.read_with_options(remaining.start..end, options.clone()).await?;
                remaining.start = end;
                Ok(Some((bytes, (file, remaining, options))))
            },
        )
        .boxed();
        Ok(GetResult {
            payload: GetResultPayload::Stream(payload),
            meta,
            range,
            attributes,
            extensions,
        })
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix).and_then(|meta| async { logical_meta(meta) }).boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        let mut result = self.inner.list_with_delimiter(prefix).await?;
        result.objects = result.objects.into_iter().map(logical_meta).collect::<Result<_>>()?;
        Ok(result)
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use object_store::{ObjectStoreExt, PutMode, UpdateVersion, memory::InMemory};

    #[tokio::test]
    async fn conditional_writes_keep_versions_and_hide_plaintext() {
        let raw: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let store = EncryptedStore::new(raw.clone(), ClusterKey::from_bytes(&[2; 32]).unwrap());
        let path = Path::from("file");
        let plain = vec![17; 20_000];
        let created =
            store.put_opts(&path, plain.clone().into(), PutMode::Create.into()).await.unwrap();
        assert!(store.put_opts(&path, vec![1].into(), PutMode::Create.into()).await.is_err());
        assert_eq!(store.head(&path).await.unwrap().size, plain.len() as u64);
        let listed = store.list(None).try_collect::<Vec<_>>().await.unwrap();
        assert_eq!(listed[0].size, plain.len() as u64);
        assert_eq!(store.get_range(&path, 4095..8193).await.unwrap(), plain[4095..8193]);
        assert_eq!(store.get(&path).await.unwrap().bytes().await.unwrap(), plain);
        let pinned = EncryptedObject::open(raw.clone(), &store.key, &path, GetOptions::default())
            .await
            .unwrap();
        let mode =
            PutMode::Update(UpdateVersion { e_tag: created.e_tag, version: created.version });
        store.put_opts(&path, vec![18; 5].into(), mode.into()).await.unwrap();
        assert!(pinned.read(0..1).await.is_err());
        let contents = raw.get(&path).await.unwrap().bytes().await.unwrap();
        assert!(!contents.windows(5).any(|bytes| bytes == [18; 5]));
        store.copy(&path, &Path::from("copy")).await.unwrap();
        assert_eq!(
            store.get(&Path::from("copy")).await.unwrap().bytes().await.unwrap(),
            vec![18; 5]
        );
        let wrong = EncryptedStore::new(raw, ClusterKey::from_bytes(&[3; 32]).unwrap());
        assert!(wrong.get(&path).await.is_err());
    }
}
