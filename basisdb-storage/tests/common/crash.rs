//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! An object store that crashes: after a set number of writes, every later
//! write fails without effect, as if the process died at that write point.
//! A multipart upload counts once, at completion, where its object appears.

use std::fmt;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures_util::stream::{BoxStream, StreamExt, TryStreamExt};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    PutMultipartOptions, PutOptions, PutPayload, PutResult, Result, UploadPart,
};

/// Writes left before the crash, or none for no crash.
#[derive(Debug, Default)]
pub struct Gate(Mutex<Option<u64>>);

impl Gate {
    fn admit(&self) -> Result<()> {
        let mut budget = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match budget.as_mut() {
            None => Ok(()),
            Some(0) => Err(object_store::Error::Generic {
                store: "crash",
                source: "the process crashed before this write".into(),
            }),
            Some(left) => {
                *left -= 1;
                Ok(())
            }
        }
    }
}

#[derive(Debug)]
pub struct CrashStore {
    inner: Arc<dyn ObjectStore>,
    gate: Arc<Gate>,
}

impl CrashStore {
    pub fn new(inner: Arc<dyn ObjectStore>) -> CrashStore {
        CrashStore { inner, gate: Arc::default() }
    }

    /// Allow `writes` more writes, then crash.
    pub fn arm(&self, writes: u64) {
        *self.gate.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(writes);
    }

    pub fn disarm(&self) {
        *self.gate.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    pub fn inner(&self) -> &Arc<dyn ObjectStore> {
        &self.inner
    }
}

impl fmt::Display for CrashStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CrashStore({})", self.inner)
    }
}

#[derive(Debug)]
struct CrashUpload {
    inner: Box<dyn MultipartUpload>,
    gate: Arc<Gate>,
}

#[async_trait]
impl MultipartUpload for CrashUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        self.inner.put_part(data)
    }

    async fn complete(&mut self) -> Result<PutResult> {
        self.gate.admit()?;
        self.inner.complete().await
    }

    async fn abort(&mut self) -> Result<()> {
        self.inner.abort().await
    }
}

#[async_trait]
impl ObjectStore for CrashStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        self.gate.admit()?;
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        let inner = self.inner.put_multipart_opts(location, opts).await?;
        Ok(Box::new(CrashUpload { inner, gate: self.gate.clone() }))
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        let gate = self.gate.clone();
        let gated = locations.and_then(move |path| {
            let admitted = gate.admit().map(|()| path);
            async move { admitted }
        });
        self.inner.delete_stream(gated.boxed())
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.gate.admit()?;
        self.inner.copy_opts(from, to, options).await
    }
}
