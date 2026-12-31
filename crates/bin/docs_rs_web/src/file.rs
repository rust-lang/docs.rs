//! Database based file handler

use super::cache::CachePolicy;
use anyhow::Result;
use axum::{
    body::Body,
    extract::Extension,
    http::StatusCode,
    response::{IntoResponse, Response as AxumResponse},
};
use axum_extra::{
    TypedHeader,
    headers::{ContentLength, ContentType, LastModified},
};
use docs_rs_headers::IfNoneMatch;
use docs_rs_storage::{AsyncStorage, StreamingBlob};
use docs_rs_types::ByteSize;
use std::time::SystemTime;
use tracing::warn;

// https://docs.fastly.com/products/compute-resource-limits#default-limits
// https://www.fastly.com/documentation/guides/full-site-delivery/performance/failure-modes-with-large-objects/
// https://www.fastly.com/documentation/guides/full-site-delivery/caching/segmented-caching/
//
// The limit is 100 MB (not MiB), we stay a little below it as a safeguard.
const FASTLY_CACHE_MAX_OBJECT_SIZE: ByteSize = ByteSize::mb(95);

#[derive(Debug)]
pub(crate) struct StreamingFile(pub(crate) StreamingBlob);

impl StreamingFile {
    /// Gets file from database
    pub(super) async fn from_path(storage: &AsyncStorage, path: &str) -> Result<StreamingFile> {
        Ok(StreamingFile(storage.get_stream(path).await?))
    }

    pub fn into_response(
        self,
        if_none_match: Option<&IfNoneMatch>,
        mut cache_policy: CachePolicy,
    ) -> AxumResponse {
        // by default Fastly can only cache objects up to 100 MB.
        // Since we're streaming the response via chunked encoding, fastly itself doesn't know
        // the object size until the streamed data size is > 100 MB. In this case fastly just
        // cuts the connection.
        // To avoid issues with caching large files, we disable CDN caching for files that are too
        // big.
        //
        // See:
        //   https://docs.fastly.com/products/compute-resource-limits#default-limits
        //   https://www.fastly.com/documentation/guides/full-site-delivery/performance/failure-modes-with-large-objects/
        //   https://www.fastly.com/documentation/guides/full-site-delivery/caching/segmented-caching/
        //
        // For now I use the `NoStoreMustRevalidate` policy, the important cache-control statement
        // is only the `no-store` part.
        //
        // Future optimization could be:
        // * only forbid fastly to store, and browsers still could.
        // * implement segmented caching for large files somehow.
        //
        // With this logic this error is only raised when we return the raw stream to the user,
        // so for zip-archives & rustdoc-json files, which are also the cases where we did hit these
        // fastly limits.
        // Streams we decompress (rustdoc content, assets) would lead to errors in fastly if the
        // decompressed file is >100 MB.
        if self
            .0
            .content_length
            .map(|cl| cl > FASTLY_CACHE_MAX_OBJECT_SIZE.as_usize())
            .unwrap_or(false)
            && !matches!(cache_policy, CachePolicy::NoStoreMustRevalidate)
        {
            warn!(
                storage_path = self.0.path,
                content_length = self.0.content_length,
                "Disabling CDN caching for large file"
            );
            cache_policy = CachePolicy::NoStoreMustRevalidate;
        }

        let last_modified = LastModified::from(
            SystemTime::try_from(self.0.date_updated).expect("timestamp fits in SystemTime"),
        );

        if let Some(if_none_match) = if_none_match
            && let Some(ref etag) = self.0.etag
            && !if_none_match.precondition_passes(etag)
        {
            (
                StatusCode::NOT_MODIFIED,
                // it's generally recommended to repeat caching headers on 304 responses
                TypedHeader(etag.clone()),
                TypedHeader(last_modified),
                Extension(cache_policy),
            )
                .into_response()
        } else {
            (
                StatusCode::OK,
                TypedHeader(ContentType::from(self.0.mime)),
                self.0
                    .content_length
                    .map(|cl| TypedHeader(ContentLength(cl as u64))),
                TypedHeader(last_modified),
                self.0.etag.map(TypedHeader),
                Extension(cache_policy),
                Body::from_stream(self.0.content),
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::STATIC_ASSET_CACHE_POLICY;
    use axum_extra::headers::{ETag, HeaderMapExt as _};
    use docs_rs_headers::compute_etag;
    use docs_rs_storage::Blob;
    use docs_rs_types::CompressionAlgorithm;
    use http::header::{CACHE_CONTROL, CONTENT_LENGTH, ETAG, LAST_MODIFIED};
    use jiff::Timestamp;

    const CONTENT: &[u8] = b"Hello, world!";

    fn streaming_blob(
        content: impl Into<Vec<u8>>,
        alg: Option<CompressionAlgorithm>,
    ) -> StreamingBlob {
        let content = content.into();
        Blob {
            path: "some_path.db".into(),
            mime: mime::APPLICATION_OCTET_STREAM,
            date_updated: Timestamp::now(),
            compression: alg,
            etag: Some(compute_etag(&content)),
            content: content.into(),
        }
        .into()
    }

    #[test]
    fn test_big_file_stream_drops_cache_policy() {
        let mut stream = streaming_blob(CONTENT, None);
        stream.content_length = Some(FASTLY_CACHE_MAX_OBJECT_SIZE.as_usize() + 1);

        let response =
            StreamingFile(stream).into_response(None, CachePolicy::ForeverInCdnAndBrowser);
        // even though we passed a cache policy in `into_response`, it should be overridden to
        // `NoCaching` due to the large size of the file.
        let cache = response
            .extensions()
            .get::<CachePolicy>()
            .expect("missing cache response extension");
        assert!(matches!(cache, CachePolicy::NoStoreMustRevalidate));
    }

    #[tokio::test]
    async fn test_stream_into_response() -> Result<()> {
        let now = Timestamp::now();

        let etag: ETag = {
            // first request normal
            let mut stream = StreamingFile(streaming_blob(CONTENT, None));
            stream.0.date_updated = now;
            let resp = stream.into_response(None, STATIC_ASSET_CACHE_POLICY);
            assert!(resp.status().is_success());
            assert!(resp.headers().get(CACHE_CONTROL).is_none());
            assert_eq!(
                resp.headers()
                    .get(CONTENT_LENGTH)
                    .unwrap()
                    .to_str()
                    .unwrap(),
                CONTENT.len().to_string()
            );
            let cache = resp
                .extensions()
                .get::<CachePolicy>()
                .expect("missing cache response extension");
            assert!(matches!(cache, CachePolicy::ForeverInCdnAndBrowser));
            assert_eq!(
                resp.headers().get(LAST_MODIFIED).unwrap(),
                &now.strftime("%a, %d %b %Y %T GMT").to_string(),
            );

            resp.headers().typed_get().unwrap()
        };

        let if_none_match = IfNoneMatch::from(etag);

        {
            // cached request
            let stream = StreamingFile(streaming_blob(CONTENT, None));
            let resp = stream.into_response(Some(&if_none_match), STATIC_ASSET_CACHE_POLICY);
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED);

            // cache related headers are repeated on the not-modified response
            assert!(resp.headers().get(CACHE_CONTROL).is_none());
            let cache = resp
                .extensions()
                .get::<CachePolicy>()
                .expect("missing cache response extension");
            assert!(matches!(cache, CachePolicy::ForeverInCdnAndBrowser));
            assert!(resp.headers().get(LAST_MODIFIED).is_some());
            assert!(resp.headers().get(ETAG).is_some());
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_stream_into_response_without_content_length() -> Result<()> {
        let mut stream = streaming_blob(CONTENT, None);
        stream.content_length = None;

        let stream_file = StreamingFile(stream);
        let resp = stream_file.into_response(None, STATIC_ASSET_CACHE_POLICY);
        assert!(resp.status().is_success());
        assert!(resp.headers().get(CACHE_CONTROL).is_none());
        assert!(resp.headers().get(CONTENT_LENGTH).is_none());
        let cache = resp
            .extensions()
            .get::<CachePolicy>()
            .expect("missing cache response extension");
        assert!(matches!(cache, CachePolicy::ForeverInCdnAndBrowser));
        assert!(resp.headers().get(LAST_MODIFIED).is_some());

        Ok(())
    }
}
