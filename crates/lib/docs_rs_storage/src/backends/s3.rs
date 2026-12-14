use crate::{
    Config,
    backends::StorageBackendMethods,
    blob::{StreamUpload, StreamUploadSource, StreamingBlob},
    crc32_for_path,
    errors::PathNotFoundError,
    metrics::StorageMetrics,
    types::FileRange,
    utils::crc32::crc32_for_path_range,
};
use anyhow::{Context as _, Error, bail};
use async_stream::try_stream;
use aws_config::BehaviorVersion;
use aws_sdk_s3::{
    Client,
    config::{Region, retry::RetryConfig},
    error::{ProvideErrorMetadata, SdkError},
    primitives::{ByteStream, Length},
    types::{
        ChecksumAlgorithm, CompletedMultipartUpload, CompletedPart, Delete, EncodingType,
        ObjectIdentifier,
    },
};
use aws_smithy_types_convert::date_time::DateTimeExt;
use base64::{Engine as _, engine::general_purpose::STANDARD as b64};
use docs_rs_headers::{ETag, compute_etag};
use docs_rs_types::CompressionAlgorithm;
use docs_rs_utils::{retry_backoff, spawn_blocking};
use futures_util::stream::{self, BoxStream, StreamExt, TryStreamExt};
use jiff::Timestamp;
use mime::Mime;
use percent_encoding::percent_decode_str;
use std::{io, path::Path};
use tokio::{fs, time};
use tracing::{error, warn};

// S3 error codes that indicate a transient failure for an individual object
// inside a batch `DeleteObjects` response. The HTTP request itself succeeds
// (200), so the SDK's retry layer never sees these — we have to retry them
// ourselves. See:
// https://docs.aws.amazon.com/AmazonS3/latest/API/ErrorResponses.html
static RETRYABLE_DELETE_OBJECT_ERROR_CODES: [&str; 5] = [
    "InternalError",
    "OperationAborted",
    "RequestTimeout",
    "ServiceUnavailable",
    "SlowDown",
];

// error codes to check for when trying to determine if an error is
// a "NOT FOUND" error.
// Definition taken from the S3 rust SDK,
// and validated by manually testing with actual S3.
static NOT_FOUND_ERROR_CODES: [&str; 5] = [
    // from sentry errors
    "KeyTooLongError",
    // https://github.com/awslabs/aws-sdk-rust/blob/6155192dbd003af7bc5d4c1419bf17794302f8c3/sdk/s3/src/protocol_serde/shape_get_object.rs#L201-L251
    "NoSuchKey",
    // https://github.com/awslabs/aws-sdk-rust/blob/6155192dbd003af7bc5d4c1419bf17794302f8c3/sdk/s3/src/protocol_serde/shape_head_object.rs#L1-L39"
    "NotFound",
    // https://github.com/awslabs/aws-sdk-rust/blob/6155192dbd003af7bc5d4c1419bf17794302f8c3/sdk/mediastoredata/src/protocol_serde/shape_get_object.rs#L47-L128
    "ObjectNotFoundException",
    // from testing long keys with minio
    "XMinioInvalidObjectName",
];

const S3_UPLOAD_BUFFER_SIZE: usize = 1024 * 1024; // 1 MiB
// AWS recommends multipart uploads for > 100 MiB.
// normal uploads only work up to 5 GiB.
const S3_MULTIPART_UPLOAD_THRESHOLD: u64 = 100 * 1024 * 1024; // 100 MiB
const S3_MULTIPART_PART_SIZE: u64 = S3_MULTIPART_UPLOAD_THRESHOLD; // 100 MiB
const S3_DELETE_OBJECTS_LIMIT: usize = 1000;

trait S3ResultExt<T> {
    fn convert_errors(self) -> anyhow::Result<T>;
}

impl<T, E> S3ResultExt<T> for Result<T, SdkError<E>>
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    fn convert_errors(self) -> anyhow::Result<T> {
        match self {
            Ok(result) => Ok(result),
            Err(err) => {
                if let Some(err_code) = err.code()
                    && NOT_FOUND_ERROR_CODES.contains(&err_code)
                {
                    return Err(PathNotFoundError.into());
                }

                if let SdkError::ServiceError(err) = &err
                    && err.raw().status().as_u16() == http::StatusCode::NOT_FOUND.as_u16()
                {
                    return Err(PathNotFoundError.into());
                }

                Err(err.into())
            }
        }
    }
}

pub(crate) struct S3Backend {
    client: Client,
    bucket: String,
    otel_metrics: StorageMetrics,
    network_parallelism: usize,
    max_retries: u32,
    #[cfg(any(test, feature = "testing"))]
    temporary: bool,
}

impl S3Backend {
    pub(crate) async fn new(config: &Config, otel_metrics: StorageMetrics) -> Result<Self, Error> {
        let shared_config = aws_config::load_defaults(BehaviorVersion::latest()).await;
        let mut config_builder = aws_sdk_s3::config::Builder::from(&shared_config)
            .retry_config(RetryConfig::standard().with_max_attempts(config.aws_sdk_max_retries))
            .region(Region::new(config.s3_region.clone()));

        if let Some(ref endpoint) = config.s3_endpoint {
            config_builder = config_builder.force_path_style(true).endpoint_url(endpoint);
        }

        let client = Client::from_conf(config_builder.build());

        #[cfg(any(test, feature = "testing"))]
        {
            // Create the temporary S3 bucket during tests.
            if config.s3_bucket_is_temporary {
                client
                    .create_bucket()
                    .bucket(&config.s3_bucket)
                    .send()
                    .await?;
            }
        }

        Ok(Self {
            client,
            otel_metrics,
            bucket: config.s3_bucket.clone(),
            network_parallelism: config.network_parallelism,
            max_retries: config.aws_sdk_max_retries,
            #[cfg(any(test, feature = "testing"))]
            temporary: config.s3_bucket_is_temporary,
        })
    }

    #[cfg(any(test, feature = "testing"))]
    pub(crate) async fn cleanup_after_test(&self) -> Result<(), Error> {
        assert!(
            self.temporary,
            "cleanup_after_test called on non-temporary S3 backend"
        );

        self.delete_prefix("").await?;
        self.client
            .delete_bucket()
            .bucket(&self.bucket)
            .send()
            .await?;

        Ok(())
    }

    /// upload a stream to S3, in a single `put_object` API call.
    ///
    /// Works only for files up to 5 GiB.
    async fn upload_stream_single(
        &self,
        path: &str,
        mime: &Mime,
        source: &StreamUploadSource,
        compression: Option<CompressionAlgorithm>,
        content_length: u64,
        checksum_crc32: Option<&str>,
    ) -> Result<(), Error> {
        let body = match source {
            StreamUploadSource::Bytes(bytes) => ByteStream::from(bytes.clone()),
            StreamUploadSource::File(path) => {
                // NOTE:
                // reading the upload-data from a local path is
                // "retryable" in the AWS SDK sense.
                // ".file" (file pointer) is not retryable.
                ByteStream::read_from()
                    .path(path)
                    .buffer_size(S3_UPLOAD_BUFFER_SIZE)
                    .length(Length::Exact(content_length))
                    .build()
                    .await?
            }
        };

        let mut request = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(path)
            .body(body)
            .content_length(content_length as i64)
            .content_type(mime.to_string())
            .set_content_encoding(compression.map(|alg| alg.to_string()));

        // NOTE: when you try to stream-upload a local file, the AWS SDK by default
        // uses a "middleware" to calculate the checksum for the content, to compare it after
        // uploading.
        // This piece is broken right now, but only when using S3 directly. On minio, all is
        // fine.
        // I don't want to disable checksums so we're sure the files are uploaded correctly.
        // So the only alternative (outside of trying to fix the SDK) is to calculate the
        // checksum ourselves. This is a little annoying because this means we have to read the
        // whole file before upload. But since I don't want to load all files into memory before
        // upload, this is the only option.
        if let Some(checksum_crc32) = checksum_crc32 {
            request = request
                .checksum_algorithm(ChecksumAlgorithm::Crc32)
                .checksum_crc32(checksum_crc32);
        }

        request.send().await?;

        self.otel_metrics.uploaded_files.add(1, &[]);

        Ok(())
    }

    /// upload a stream to S3, as multipart upload.
    ///
    /// Better for bigger files because we can split the file into parts,
    /// and then upload & retry them separately.
    ///
    /// Not so good for small files, because we have more API calls.
    async fn upload_file_multipart(
        &self,
        path: &str,
        mime: &Mime,
        local_path: &Path,
        compression: Option<CompressionAlgorithm>,
        content_length: u64,
    ) -> Result<(), Error> {
        let upload_id = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(path)
            .content_type(mime.to_string())
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .set_content_encoding(compression.map(|alg| alg.to_string()))
            .send()
            .await?
            .upload_id
            .context("S3 did not return an upload ID")?;

        let result = async {
            let parts = self
                .upload_file_multipart_parts(path, local_path, &upload_id, content_length)
                .await?;

            let completed_upload = CompletedMultipartUpload::builder()
                .set_parts(Some(parts))
                .build();

            self.client
                .complete_multipart_upload()
                .bucket(&self.bucket)
                .key(path)
                .upload_id(&upload_id)
                .multipart_upload(completed_upload)
                .send()
                .await?;

            Ok::<_, Error>(())
        }
        .await;

        match result {
            Ok(()) => {
                self.otel_metrics.uploaded_files.add(1, &[]);
                Ok(())
            }
            Err(err) => {
                if let Err(abort_err) = self
                    .client
                    .abort_multipart_upload()
                    .bucket(&self.bucket)
                    .key(path)
                    .upload_id(&upload_id)
                    .send()
                    .await
                {
                    error!(
                        ?abort_err,
                        %path,
                        upload_id,
                        "failed to abort multipart upload after upload error"
                    );
                }

                Err(err)
            }
        }
    }

    async fn upload_file_multipart_parts(
        &self,
        path: &str,
        local_path: &Path,
        upload_id: &str,
        content_length: u64,
    ) -> Result<Vec<CompletedPart>, Error> {
        let part_count = content_length.div_ceil(S3_MULTIPART_PART_SIZE);
        let mut parts = stream::iter(0..part_count)
            .map(|part_index| {
                self.upload_file_multipart_part(
                    path,
                    local_path,
                    upload_id,
                    part_index,
                    content_length,
                )
            })
            .buffer_unordered(self.network_parallelism)
            .try_collect::<Vec<_>>()
            .await?;

        parts.sort_by_key(|part| part.part_number.unwrap_or_default());

        Ok(parts)
    }

    async fn upload_file_multipart_part(
        &self,
        path: &str,
        local_path: &Path,
        upload_id: &str,
        part_index: u64,
        content_length: u64,
    ) -> Result<CompletedPart, Error> {
        let offset = part_index * S3_MULTIPART_PART_SIZE;
        let part_length = (content_length - offset).min(S3_MULTIPART_PART_SIZE);
        let part_number = (part_index + 1) as i32;
        let checksum_crc32 = spawn_blocking({
            let local_path = local_path.to_path_buf();
            move || Ok(b64.encode(crc32_for_path_range(local_path, offset, part_length)?))
        })
        .await?;

        let body = ByteStream::read_from()
            .path(local_path)
            .buffer_size(S3_UPLOAD_BUFFER_SIZE)
            .offset(offset)
            .length(Length::Exact(part_length))
            .build()
            .await?;

        let output = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(path)
            .upload_id(upload_id)
            .part_number(part_number)
            .body(body)
            .content_length(part_length as i64)
            .checksum_algorithm(ChecksumAlgorithm::Crc32)
            .checksum_crc32(&checksum_crc32)
            .send()
            .await?;

        Ok(CompletedPart::builder()
            .part_number(part_number)
            .set_e_tag(output.e_tag)
            .checksum_crc32(&checksum_crc32)
            .build())
    }
}

/// S3 looks up `.` / `..` segments literally, but answers keys whose `..` climbs above
/// the bucket root with a bare `400 Bad Request` instead of `NoSuchKey`.
/// Our keys never contain these segments.
fn has_dot_segments(path: &str) -> bool {
    path.split('/').any(|s| matches!(s, "." | ".."))
}

impl StorageBackendMethods for S3Backend {
    async fn exists(&self, path: &str) -> Result<bool, Error> {
        if has_dot_segments(path) {
            return Ok(false);
        }

        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(path)
            .send()
            .await
            .convert_errors()
        {
            Ok(_) => Ok(true),
            Err(err) if err.is::<PathNotFoundError>() => Ok(false),
            Err(other) => Err(other),
        }
    }

    async fn get_stream(
        &self,
        path: &str,
        range: Option<FileRange>,
    ) -> Result<StreamingBlob, Error> {
        if has_dot_segments(path) {
            return Err(PathNotFoundError.into());
        }

        let res = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(path)
            .set_range(
                range
                    .as_ref()
                    .map(|r| format!("bytes={}-{}", r.start(), r.end())),
            )
            .send()
            .await
            .convert_errors()?;

        let date_updated = res
            .last_modified
            // This is a bug from AWS, it should always have a modified date of when it was created if nothing else.
            // Workaround it by passing now as the modification time, since the exact time doesn't really matter.
            .and_then(|dt| dt.to_jiff().ok())
            .unwrap_or_else(Timestamp::now);

        let compression = res.content_encoding.as_ref().and_then(|s| s.parse().ok());

        let etag = if let Some(s3_etag) = res.e_tag
            && !s3_etag.is_empty()
        {
            if let Some(range) = range {
                // we can generate a unique etag for a range of the remote object too,
                // by just concatenating the original etag with the range start and end.
                //
                // About edge cases:
                // When the etag of the full archive changes after a rebuild,
                // all derived etags for files inside the archive will also change.
                //
                // This could lead to _changed_ ETags, where the single file inside the archive
                // is actually the same.
                //
                // AWS implementation (an minio) is to just use an MD5 hash of the file as
                // ETag
                Some(compute_etag(format!(
                    "{}-{}-{}",
                    s3_etag,
                    range.start(),
                    range.end()
                )))
            } else {
                match s3_etag.parse::<ETag>() {
                    Ok(etag) => Some(etag),
                    Err(err) => {
                        error!(?err, s3_etag, "Failed to parse ETag from S3");
                        None
                    }
                }
            }
        } else {
            None
        };

        Ok(StreamingBlob {
            path: path.into(),
            mime: res
                .content_type
                .as_ref()
                .unwrap()
                .parse()
                .unwrap_or(mime::APPLICATION_OCTET_STREAM),
            date_updated,
            etag,
            content_length: res.content_length.and_then(|length| length.try_into().ok()),
            content: stream::unfold(res.body, |mut body| async move {
                body.next()
                    .await
                    .map(|chunk| (chunk.map_err(io::Error::other), body))
            })
            .boxed(),
            compression,
        })
    }

    async fn upload_stream(&self, upload: StreamUpload) -> Result<(), Error> {
        let StreamUpload {
            path,
            mime,
            source,
            compression,
        } = upload;

        match &source {
            StreamUploadSource::Bytes(bytes) => {
                self.upload_stream_single(
                    &path,
                    &mime,
                    &source,
                    compression,
                    bytes.len() as u64,
                    None,
                )
                .await
            }
            StreamUploadSource::File(local_path) => {
                let content_length = fs::metadata(local_path).await?.len();

                if content_length > S3_MULTIPART_UPLOAD_THRESHOLD {
                    self.upload_file_multipart(
                        &path,
                        &mime,
                        local_path,
                        compression,
                        content_length,
                    )
                    .await
                } else {
                    let local_path = local_path.clone();
                    let checksum_crc32 =
                        spawn_blocking(move || Ok(b64.encode(crc32_for_path(local_path)?)))
                            .await?
                            .to_string();

                    self.upload_stream_single(
                        &path,
                        &mime,
                        &source,
                        compression,
                        content_length,
                        Some(&checksum_crc32),
                    )
                    .await
                }
            }
        }
    }

    async fn list_prefix<'a>(&'a self, prefix: &'a str) -> BoxStream<'a, Result<String, Error>> {
        Box::pin(try_stream! {
            let mut continuation_token = None;
            loop {
                let list = self
                    .client
                    .list_objects_v2()
                    .bucket(&self.bucket)
                    .prefix(prefix)
                    // Without URL encoding, object keys containing characters
                    // forbidden by XML 1.0 cannot be represented faithfully in
                    // the ListObjects response.
                    .encoding_type(EncodingType::Url)
                    .set_continuation_token(continuation_token)
                    .send()
                    .await?;

                if let Some(contents) = list.contents {
                    for obj in contents {
                        if let Some(key) = obj.key() {
                            yield percent_decode_str(key)
                                .decode_utf8()
                                .with_context(|| format!("S3 returned a non-UTF-8 object key: {key:?}"))?
                                .into_owned();
                        }
                    }
                }

                continuation_token = list.next_continuation_token;
                if continuation_token.is_none() {
                    break;
                }
            }
        })
    }

    async fn delete_prefix(&self, prefix: &str) -> Result<(), Error> {
        let stream = self.list_prefix(prefix).await;
        stream
            .chunks(S3_DELETE_OBJECTS_LIMIT)
            .map(|batch| batch.into_iter().collect::<Result<Vec<_>, Error>>())
            .try_for_each(|batch| self.delete_batch_with_retry(batch))
            .await
    }
}

impl S3Backend {
    async fn delete_batch_with_retry(&self, keys: Vec<String>) -> Result<(), Error> {
        let (mut remaining, xml_incompatible_keys): (Vec<_>, Vec<_>) =
            keys.into_iter().partition(|key| is_xml_1_0_compatible(key));

        // DeleteObjects puts keys in an XML 1.0 request body. S3 object keys can
        // contain characters which XML 1.0 cannot represent (for example ESC),
        // causing the whole request to fail with MalformedXML. Delete those keys
        // individually instead, since DeleteObject encodes the key in the URI.
        for key in xml_incompatible_keys {
            self.client
                .delete_object()
                .bucket(&self.bucket)
                .key(&key)
                .send()
                .await
                .with_context(|| format!("failed to delete file from s3: {key:?}"))?;
        }

        if remaining.is_empty() {
            return Ok(());
        }

        for attempt in 1.. {
            // Request-level failures are retried by the AWS SDK. We only retry
            // per-object failures returned in a successful `DeleteObjects`
            // response below, since the SDK cannot see those as errors.
            let resp = self
                .client
                .delete_objects()
                .bucket(&self.bucket)
                .delete(Self::delete_request(&remaining)?)
                .send()
                .await
                .with_context(|| format!("failed to delete files from s3: {remaining:?}"))?;

            let Some(errs) = resp.errors.filter(|e| !e.is_empty()) else {
                return Ok(());
            };

            if attempt > self.max_retries {
                bail!(
                    "errors deleting from s3 failed after {} retries: {:?}",
                    self.max_retries,
                    errs
                );
            }

            let mut retry_keys = Vec::with_capacity(errs.len());
            for aws_sdk_s3::types::Error {
                key, code, message, ..
            } in errs
            {
                let retryable = code
                    .as_deref()
                    .is_some_and(|c| RETRYABLE_DELETE_OBJECT_ERROR_CODES.contains(&c));
                match (retryable, key) {
                    (true, Some(key)) => retry_keys.push(key),
                    (_, key) => {
                        // `delete_prefix` is not best-effort: once any key has a
                        // non-retryable delete error, the prefix delete failed.
                        bail!(
                            "error deleting file {:?} from s3: code={:?}, message={:?}",
                            key,
                            code,
                            message
                        );
                    }
                }
            }

            let backoff = retry_backoff(attempt);
            warn!(
                attempt,
                retry_count = retry_keys.len(),
                ?backoff,
                "retrying s3 delete_objects for transient errors",
            );
            time::sleep(backoff).await;
            remaining = retry_keys;
        }

        unreachable!("unbounded retry loop should return or fail internally")
    }

    fn delete_request(keys: &[String]) -> Result<Delete, Error> {
        let objects: Vec<_> = keys
            .iter()
            .map(|key| {
                ObjectIdentifier::builder()
                    .key(key.clone())
                    .build()
                    .expect("can never fail, the keys come from list_prefix")
            })
            .collect();

        Delete::builder()
            .set_objects(Some(objects))
            .build()
            .context("could not build delete request")
    }
}

/// Whether a string can be represented as character data in an XML 1.0 document.
fn is_xml_1_0_compatible(value: &str) -> bool {
    value
        .chars()
        .all(|c| matches!(c, '\u{9}' | '\u{a}' | '\u{d}' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}'))
}

#[cfg(test)]
mod tests {
    use super::{has_dot_segments, is_xml_1_0_compatible};
    use test_case::test_case;

    #[test_case("../secret", true)]
    #[test_case("/rustdoc-static/../../sources/libc/0.2.150.zip", true)]
    #[test_case("build-logs/1/./x.txt", true)]
    #[test_case("build-logs/1/..", true)]
    #[test_case("/rustdoc-static/main.js", false)]
    #[test_case("build-logs/1/..log", false)]
    #[test_case("rustdoc/foo/1.0.0..zip", false)]
    #[test_case("sources/foo/%2e%2e/bar", false)]
    fn dot_segments(path: &str, expected: bool) {
        assert_eq!(has_dot_segments(path), expected);
    }

    #[test]
    fn detects_xml_1_0_incompatible_characters() {
        assert!(is_xml_1_0_compatible("sources/crate/1.0.0/lib.rs"));
        assert!(is_xml_1_0_compatible("tabs\tand\nnewlines\r"));
        assert!(is_xml_1_0_compatible("unicode-é-🦀"));
        assert!(!is_xml_1_0_compatible("null-\0"));
        assert!(!is_xml_1_0_compatible("escape-\u{1b}"));
    }
}
