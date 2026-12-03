use anyhow::Result;
use docs_rs_storage::{AsyncStorage, rustdoc_archive_path, source_archive_path};
use docs_rs_types::{CompressionAlgorithm, KrateName, ReleaseId, Version};
use docs_rs_utils::{retry_async, spawn_blocking};
use sqlx::Acquire as _;
use std::path::PathBuf;
use tokio::{fs, io};
use tokio_util::io::StreamReader;
use tracing::{info, instrument};

/// Rewrite the bzip2 rustdoc & source archives of a release with deflate,
/// which is much cheaper to decompress on the web servers.
///
/// Archives are overwritten in place, `compression_rels` is updated afterwards,
/// so an interrupted run just repeats the release.
#[instrument(skip_all, fields(rid=%rid, name=%name, version=%version))]
pub async fn repackage_bzip2(
    conn: &mut sqlx::PgConnection,
    storage: &AsyncStorage,
    rid: ReleaseId,
    name: &KrateName,
    version: &Version,
) -> Result<()> {
    info!("repackaging");

    for archive_path in [
        rustdoc_archive_path(name, version),
        source_archive_path(name, version),
    ] {
        repackage_archive(storage, &archive_path).await?;
    }

    let mut transaction = conn.begin().await?;
    sqlx::query!(
        "DELETE FROM compression_rels WHERE release = $1 AND algorithm = $2;",
        rid as _,
        CompressionAlgorithm::Bzip2 as i32,
    )
    .execute(&mut *transaction)
    .await?;
    sqlx::query!(
        "INSERT INTO compression_rels (release, algorithm)
         VALUES ($1, $2)
         ON CONFLICT DO NOTHING;",
        rid as _,
        CompressionAlgorithm::Deflate as i32,
    )
    .execute(&mut *transaction)
    .await?;
    transaction.commit().await?;

    Ok(())
}

#[instrument(skip(storage))]
async fn repackage_archive(storage: &AsyncStorage, archive_path: &str) -> Result<()> {
    // crates without docs only have a source archive.
    if !storage.exists(archive_path).await? {
        info!("archive doesn't exist, skipping");
        return Ok(());
    }

    let tempdir = spawn_blocking(|| tempfile::tempdir().map_err(Into::into)).await?;
    let zip_path = tempdir.path().join("archive.zip");
    let extract_dir = tempdir.path().join("content");

    {
        let stream = storage.get_stream(archive_path).await?;
        let mut file = io::BufWriter::new(fs::File::create(&zip_path).await?);
        io::copy_buf(&mut StreamReader::new(stream.content), &mut file).await?;
        use tokio::io::AsyncWriteExt as _;
        file.flush().await?;
    }

    let extracted = spawn_blocking({
        let zip_path = zip_path.clone();
        let extract_dir = extract_dir.clone();
        move || extract_if_bzip2(zip_path, extract_dir)
    })
    .await?;

    // not needed after extraction, free the disk space early.
    fs::remove_file(&zip_path).await?;

    if !extracted {
        info!("archive has no bzip2 entries, skipping");
        return Ok(());
    }

    info!("uploading deflate archive...");
    retry_async(
        || storage.store_all_in_archive(archive_path, &extract_dir),
        3,
    )
    .await?;

    Ok(())
}

/// Extracts the zip into `target` when any entry uses bzip2, returns whether it did.
fn extract_if_bzip2(zip_path: PathBuf, target: PathBuf) -> Result<bool> {
    let mut archive =
        zip::ZipArchive::new(std::io::BufReader::new(std::fs::File::open(zip_path)?))?;

    let mut has_bzip2 = false;
    for i in 0..archive.len() {
        if archive.by_index_raw(i)?.compression() == zip::CompressionMethod::Bzip2 {
            has_bzip2 = true;
            break;
        }
    }

    if has_bzip2 {
        archive.extract(target)?;
    }
    Ok(has_bzip2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TestEnvironment;
    use docs_rs_types::{
        ByteSize,
        testing::{KRATE, V1},
    };
    use pretty_assertions::assert_eq;
    use std::io::{Cursor, Write as _};

    fn bzip2_zip(files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Bzip2);
        for (path, content) in files {
            zip.start_file(*path, options)?;
            zip.write_all(content)?;
        }
        Ok(zip.finish()?.into_inner())
    }

    async fn rels(conn: &mut sqlx::PgConnection, rid: ReleaseId) -> Result<Vec<i32>> {
        Ok(sqlx::query_scalar!(
            r#"SELECT algorithm as "algorithm!" FROM compression_rels WHERE release = $1 ORDER BY algorithm"#,
            rid as _
        )
        .fetch_all(conn)
        .await?)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_repackage_bzip2() -> Result<()> {
        let env = TestEnvironment::new().await?;

        const HTML_PATH: &str = "some/path.html";
        const HTML_CONTENT: &[u8] = b"<html>content</html>";
        const SOURCE_PATH: &str = "another/source.rs";
        const SOURCE_CONTENT: &[u8] = b"fn main() {}";

        let rid = env
            .fake_release()
            .await
            .name(&KRATE)
            .version(V1)
            .rustdoc_file_with(HTML_PATH, HTML_CONTENT)
            .source_file(SOURCE_PATH, SOURCE_CONTENT)
            .create()
            .await?;

        let storage = env.storage()?;
        let rustdoc_archive = rustdoc_archive_path(&KRATE, &V1);
        let source_archive = source_archive_path(&KRATE, &V1);

        // replace the zips with bzip2 versions. The remote indexes are now stale,
        // repackaging recreates them.
        storage
            .store_one_uncompressed(&rustdoc_archive, bzip2_zip(&[(HTML_PATH, HTML_CONTENT)])?)
            .await?;
        storage
            .store_one_uncompressed(
                &source_archive,
                bzip2_zip(&[(SOURCE_PATH, SOURCE_CONTENT)])?,
            )
            .await?;

        let mut conn = env.async_conn().await?;
        sqlx::query!(
            "UPDATE compression_rels SET algorithm = $2 WHERE release = $1",
            rid as _,
            CompressionAlgorithm::Bzip2 as i32
        )
        .execute(&mut *conn)
        .await?;

        repackage_bzip2(&mut conn, storage, rid, &KRATE, &V1).await?;

        assert_eq!(
            rels(&mut conn, rid).await?,
            vec![CompressionAlgorithm::Deflate as i32]
        );

        for (archive, path, content) in [
            (&rustdoc_archive, HTML_PATH, HTML_CONTENT),
            (&source_archive, SOURCE_PATH, SOURCE_CONTENT),
        ] {
            let zip_content = storage
                .get_stream(archive)
                .await?
                .materialize(ByteSize::MAX)
                .await?
                .content;
            let mut zip = zip::ZipArchive::new(Cursor::new(zip_content))?;
            assert_eq!(
                zip.by_name(path)?.compression(),
                zip::CompressionMethod::Deflated
            );

            assert_eq!(
                storage
                    .stream_from_archive(archive, None, path)
                    .await?
                    .materialize(ByteSize::MAX)
                    .await?
                    .content,
                content
            );
        }

        // second run is a no-op on the archives.
        repackage_bzip2(&mut conn, storage, rid, &KRATE, &V1).await?;

        Ok(())
    }
}
