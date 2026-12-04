use crate::{compression::wrap_reader_for_decompression, errors::SizeLimitReached};
use anyhow::Result;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use docs_rs_headers::{ETag, compute_etag};
use docs_rs_types::{ByteSize, CompressionAlgorithm};
use futures_util::{
    StreamExt as _, TryStreamExt as _,
    stream::{self, BoxStream},
};
use mime::Mime;
use std::{fmt, io, path::PathBuf};
use tokio_util::io::{ReaderStream, StreamReader};

/// `ReaderStream` defaults to 4 KiB chunks, which means many tiny body frames for big files.
pub(crate) const READER_STREAM_CAPACITY: usize = 64 * 1024;

/// a content stream that yields the given bytes as a single chunk.
pub(crate) fn bytes_stream(content: impl Into<Bytes>) -> BoxStream<'static, io::Result<Bytes>> {
    stream::once(std::future::ready(Ok(content.into()))).boxed()
}

pub enum StreamUploadSource {
    Bytes(Bytes),
    File(PathBuf),
}

/// Represents a stream blob to be uploaded to storage.
///
/// NOTE: Right now we only support uploads where the size is known in advance.
/// This is how the AWS S3 SDK is mostly built.
///
/// We can add support for streams with unknown size, but this would mean
/// using an intermediate fixed-size buffer and multipart uploads for these cases, which
/// has other downsides.
pub struct StreamUpload {
    pub path: String,
    pub mime: Mime,
    pub source: StreamUploadSource,
    pub compression: Option<CompressionAlgorithm>,
}

impl From<BlobUpload> for StreamUpload {
    fn from(value: BlobUpload) -> Self {
        Self {
            path: value.path,
            mime: value.mime,
            source: StreamUploadSource::Bytes(value.content),
            compression: value.compression,
        }
    }
}

/// represents a blob to be uploaded to storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobUpload {
    pub path: String,
    pub mime: Mime,
    pub content: Bytes,
    pub compression: Option<CompressionAlgorithm>,
}

impl From<Blob> for BlobUpload {
    fn from(value: Blob) -> Self {
        Self {
            path: value.path,
            mime: value.mime,
            content: value.content,
            compression: value.compression,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    pub path: String,
    pub mime: Mime,
    pub date_updated: DateTime<Utc>,
    pub etag: Option<ETag>,
    pub content: Bytes,
    pub compression: Option<CompressionAlgorithm>,
}

impl From<BlobUpload> for Blob {
    fn from(value: BlobUpload) -> Self {
        Self {
            path: value.path,
            mime: value.mime,
            date_updated: Utc::now(),
            etag: compute_etag(&value.content).into(),
            content: value.content,
            compression: value.compression,
        }
    }
}

pub struct StreamingBlob {
    pub path: String,
    pub mime: Mime,
    pub date_updated: DateTime<Utc>,
    pub etag: Option<ETag>,
    pub compression: Option<CompressionAlgorithm>,
    /// The original content length on S3, either of the full object, or the range we fetched.
    ///
    /// For raw streams we will use it to return the content-length to the client.
    /// In case of streaming decompression we don't know the uncompressed length,
    /// so we empty this field.
    pub content_length: Option<usize>,
    pub content: BoxStream<'static, io::Result<Bytes>>,
}

impl fmt::Debug for StreamingBlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingBlob")
            .field("path", &self.path)
            .field("mime", &self.mime)
            .field("date_updated", &self.date_updated)
            .field("etag", &self.etag)
            .field("compression", &self.compression)
            .field("content_length", &self.content_length)
            .finish()
    }
}

impl StreamingBlob {
    /// wrap the content stream in a streaming decompressor according to the
    /// algorithm found in `compression` attribute.
    pub async fn decompress(mut self) -> Result<Self, io::Error> {
        let Some(alg) = self.compression else {
            return Ok(self);
        };

        let decoder = wrap_reader_for_decompression(StreamReader::new(self.content), alg);
        let mut decompressed = ReaderStream::with_capacity(decoder, READER_STREAM_CAPACITY);

        // We fetch the first chunk here to force the compressor to start decompressing.
        // This is because we want a failure here in this method when the data is corrupted,
        // so we can directly act on that, and users don't have any errors when they just
        // stream the data.
        // We put the chunk back in front of the stream, so the user of this StreamingBlob
        // will still be able to stream the whole content.
        //
        // This doesn't work 100% of the time. We might get other i/o error here,
        // or the decompressor might stumble on corrupted data later during streaming.
        //
        // But: the most common error is that the format "magic bytes" at the beginning
        // of the stream are missing, and that's caught here.
        // `None` is fine here, the file might decompress to zero bytes.
        let first_chunk = decompressed.next().await.transpose()?;
        self.content = stream::iter(first_chunk.map(Ok))
            .chain(decompressed)
            .boxed();

        self.compression = None;
        self.content_length = None;
        // not touching the etag, it should represent the original content
        Ok(self)
    }

    /// consume the inner stream and materialize the full blob into memory.
    pub async fn materialize(mut self, max_size: ByteSize) -> Result<Blob> {
        let max_size = max_size.as_u64() as usize;

        // collecting the chunks is free, they are reference counted views.
        let mut chunks: Vec<Bytes> = Vec::new();
        let mut total = 0;
        while let Some(chunk) = self.content.try_next().await? {
            total += chunk.len();
            if total > max_size {
                return Err(io::Error::other(SizeLimitReached).into());
            }
            chunks.push(chunk);
        }

        let content = match chunks.len() {
            0 | 1 => chunks.pop().unwrap_or_default(),
            // one exact-size allocation & copy
            _ => Bytes::from(chunks.concat()),
        };

        Ok(Blob {
            path: self.path,
            mime: self.mime,
            date_updated: self.date_updated,
            etag: self.etag, // downloading doesn't change the etag
            content,
            compression: self.compression,
        })
    }
}

impl From<Blob> for StreamingBlob {
    fn from(value: Blob) -> Self {
        Self {
            path: value.path,
            mime: value.mime,
            date_updated: value.date_updated,
            etag: value.etag,
            compression: value.compression,
            content_length: Some(value.content.len()),
            content: bytes_stream(value.content),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::compress_async;
    use docs_rs_headers::compute_etag;
    use std::io::Cursor;

    const ZSTD_EOF_BYTES: [u8; 3] = [0x01, 0x00, 0x00];

    fn streaming_blob(
        content: impl Into<Vec<u8>>,
        alg: Option<CompressionAlgorithm>,
    ) -> StreamingBlob {
        let content = content.into();
        StreamingBlob {
            path: "some_path.db".into(),
            mime: mime::APPLICATION_OCTET_STREAM,
            date_updated: Utc::now(),
            compression: alg,
            etag: Some(compute_etag(&content)),
            content_length: Some(content.len()),
            content: bytes_stream(content),
        }
    }

    #[tokio::test]
    async fn test_materialize_multiple_chunks() -> Result<()> {
        let multi_chunk = || {
            let mut blob = streaming_blob(b"Hello, world!".to_vec(), None);
            blob.content =
                stream::iter(["Hello", ", ", "world!"].map(|s| Ok(Bytes::from(s)))).boxed();
            blob
        };

        let blob = multi_chunk().materialize(ByteSize::b(13)).await?;
        assert_eq!(blob.content, &b"Hello, world!"[..]);

        // the limit applies to the sum of all chunks
        let err = multi_chunk()
            .materialize(ByteSize::b(12))
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<io::Error>()
                .and_then(|err| err.get_ref())
                .is_some_and(|err| err.is::<SizeLimitReached>()),
            "{err:?}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_streaming_blob_uncompressed() -> Result<()> {
        const CONTENT: &[u8] = b"Hello, world!";

        // without decompression
        {
            let stream = streaming_blob(CONTENT, None);
            assert_eq!(stream.content_length, Some(CONTENT.len()));
            let blob = stream.materialize(ByteSize::MAX).await?;
            assert_eq!(blob.content, CONTENT);
            assert!(blob.compression.is_none());
        }

        // with decompression, does nothing
        {
            let stream = streaming_blob(CONTENT, None).decompress().await?;
            // no compression, content length stays valid
            assert_eq!(stream.content_length, Some(CONTENT.len()));
            let blob = stream.materialize(ByteSize::MAX).await?;
            assert_eq!(blob.content, CONTENT);
            assert!(blob.compression.is_none());
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_streaming_broken_zstd_blob() -> Result<()> {
        const NOT_ZSTD: &[u8] = b"Hello, world!";
        let alg = CompressionAlgorithm::Zstd;

        // without decompression
        // Doesn't fail because we don't call `.decompress`
        {
            let stream = streaming_blob(NOT_ZSTD, Some(alg));
            assert_eq!(stream.content_length, Some(NOT_ZSTD.len()));
            let blob = stream.materialize(ByteSize::MAX).await?;
            assert_eq!(blob.content, NOT_ZSTD);
            assert_eq!(blob.compression, Some(alg));
        }

        // with decompression
        // should fail in the `.decompress` call,
        // not later when materializing / streaming.
        {
            let err = streaming_blob(NOT_ZSTD, Some(alg))
                .decompress()
                .await
                .unwrap_err();

            assert_eq!(err.kind(), io::ErrorKind::Other);

            assert_eq!(
                err.to_string(),
                "Unknown frame descriptor",
                "unexpected error: {}",
                err
            );
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_streaming_blob_zstd() -> Result<()> {
        const CONTENT: &[u8] = b"Hello, world!";
        let mut compressed_content = Vec::new();
        let alg = CompressionAlgorithm::Zstd;
        compress_async(
            &mut Cursor::new(CONTENT.to_vec()),
            &mut compressed_content,
            alg,
        )
        .await?;

        // without decompression
        {
            let stream = streaming_blob(compressed_content.clone(), Some(alg));
            assert_eq!(stream.content_length, Some(compressed_content.len()));
            let blob = stream.materialize(ByteSize::MAX).await?;
            assert_eq!(blob.content, compressed_content);
            assert_eq!(blob.content.last_chunk::<3>().unwrap(), &ZSTD_EOF_BYTES);
            assert_eq!(blob.compression, Some(alg));
        }

        // with decompression
        {
            let stream = streaming_blob(compressed_content.clone(), Some(alg))
                .decompress()
                .await?;
            // content length becomes unknown with decompression
            assert!(stream.content_length.is_none());
            let blob = stream.materialize(ByteSize::MAX).await?;
            assert_eq!(blob.content, CONTENT);
            assert!(blob.compression.is_none());
        }

        Ok(())
    }
}
