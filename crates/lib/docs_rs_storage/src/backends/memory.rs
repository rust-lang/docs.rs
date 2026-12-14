use crate::{
    Blob,
    backends::StorageBackendMethods,
    blob::{StreamUpload, StreamUploadSource, StreamingBlob},
    errors::PathNotFoundError,
    metrics::StorageMetrics,
    types::FileRange,
};
use anyhow::{Result, bail};
use dashmap::DashMap;
use docs_rs_headers::compute_etag;
use futures_util::stream::{self, BoxStream, StreamExt as _};
use itertools::Itertools as _;
use jiff::Timestamp;
use tokio::fs;

pub(crate) type UploadRejectionPredicate = fn(&str) -> bool;

/// We stream stored objects in pieces of this size, like S3, where bodies arrive in pieces
/// (TLS records are at most 16 KiB) and not as one big chunk.
/// This way benchmarks and tests that stream from storage behave more like production.
const STREAM_CHUNK_SIZE: usize = 16 * 1024;

pub(crate) struct MemoryBackend {
    otel_metrics: StorageMetrics,
    objects: DashMap<String, Blob>,
    pub(crate) rejected_uploads: std::sync::RwLock<Option<UploadRejectionPredicate>>,
}

impl MemoryBackend {
    pub(crate) fn new(otel_metrics: StorageMetrics) -> Self {
        Self {
            otel_metrics,
            objects: DashMap::new(),
            rejected_uploads: Default::default(),
        }
    }
}

impl StorageBackendMethods for MemoryBackend {
    async fn exists(&self, path: &str) -> Result<bool> {
        Ok(self.objects.contains_key(path))
    }

    async fn get_stream(&self, path: &str, range: Option<FileRange>) -> Result<StreamingBlob> {
        let mut blob = self.objects.get(path).ok_or(PathNotFoundError)?.clone();
        debug_assert!(blob.etag.is_some());

        if let Some(r) = range {
            let (start, end) = (*r.start() as usize, *r.end() as usize);
            if start > end || end >= blob.content.len() {
                bail!("invalid range");
            }
            blob.content = blob.content.slice(start..=end);
            blob.etag = Some(compute_etag(&blob.content));
        }

        let content = blob.content.clone();
        let mut stream: StreamingBlob = blob.into();
        stream.content = stream::iter((0..content.len()).step_by(STREAM_CHUNK_SIZE).map(
            move |start| Ok(content.slice(start..(start + STREAM_CHUNK_SIZE).min(content.len()))),
        ))
        .boxed();
        Ok(stream)
    }

    async fn upload_stream(&self, upload: StreamUpload) -> Result<()> {
        let StreamUpload {
            path,
            mime,
            source,
            compression,
        } = upload;

        if self
            .rejected_uploads
            .read()
            .unwrap()
            .is_some_and(|reject| reject(&path))
        {
            bail!("injected upload failure: {path}");
        }

        let content = match source {
            StreamUploadSource::Bytes(content) => content,
            StreamUploadSource::File(path) => fs::read(&path).await?.into(),
        };

        let blob = Blob {
            path,
            mime,
            date_updated: Timestamp::now(),
            etag: Some(compute_etag(&content)),
            content,
            compression,
        };

        self.otel_metrics.uploaded_files.add(1, &[]);
        self.objects.insert(blob.path.clone(), blob);
        Ok(())
    }

    async fn list_prefix<'a>(&'a self, prefix: &'a str) -> BoxStream<'a, Result<String>> {
        Box::pin(stream::iter(
            self.objects
                .iter()
                .filter_map(move |entry| {
                    let key = entry.key();
                    if key.starts_with(prefix) {
                        Some(key.clone())
                    } else {
                        None
                    }
                })
                .sorted_unstable()
                .map(Ok),
        ))
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<()> {
        self.objects.retain(|key, _| !key.starts_with(prefix));
        Ok(())
    }
}
