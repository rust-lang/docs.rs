//! Full requests against a real HTTP server on localhost, read by an HTTP client:
//! * a big rustdoc zip download: raw from storage, with `Content-Length`.
//! * a typically sized rustdoc static asset: decompressed while streaming, so no length,
//!   and chunked encoding.

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use docs_rs_storage::rustdoc_archive_path;
use docs_rs_types::testing::{FOO, V1};
use docs_rs_web::{Config, RUSTDOC_STATIC_STORAGE_PREFIX, bench::web_app};
use std::time::Duration;
use tokio::{net::TcpListener, runtime};

type TestEnvironment = docs_rs_context::testing::TestEnvironment<Config>;

const ARCHIVE_SIZE: usize = 128 * 1024 * 1024;
const STATIC_ASSET_SIZE: usize = 512 * 1024;

/// text with a realistic compression ratio, a byte pattern would make zstd unrealistically fast.
fn content(size: usize) -> Vec<u8> {
    include_bytes!("../../../../Cargo.lock")
        .iter()
        .copied()
        .cycle()
        .take(size)
        .collect()
}

/// returns the size of the response body.
async fn download(client: &reqwest::Client, url: &str) -> usize {
    let mut response = client.get(url).send().await.unwrap();
    assert!(response.status().is_success(), "{}", response.status());

    let mut size = 0;
    while let Some(chunk) = response.chunk().await.unwrap() {
        size += chunk.len();
    }
    size
}

fn download_bench(c: &mut Criterion) {
    // silence logs, the test environment keeps an already set subscriber
    tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::default()).unwrap();

    let runtime = runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    let (_env, base_url) = runtime.block_on(async {
        let env = TestEnvironment::new().await.unwrap();
        env.fake_release()
            .await
            .name(FOO)
            .version(V1)
            .create()
            .await
            .unwrap();

        let storage = env.context().storage().unwrap();
        // replace the generated archive with a big one; the download handler streams it raw.
        storage
            .store_one_uncompressed(rustdoc_archive_path(&FOO, &V1), content(ARCHIVE_SIZE))
            .await
            .unwrap();
        // stored compressed, so it's served decompressed, without a known length.
        storage
            .store_one(
                format!("{RUSTDOC_STATIC_STORAGE_PREFIX}asset.js"),
                content(STATIC_ASSET_SIZE),
            )
            .await
            .unwrap();

        let app = web_app(env.config().clone(), env.context().clone())
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, tower::make::Shared::new(app))
                .await
                .unwrap()
        });

        (env, format!("http://{addr}"))
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let cases = [
        (
            "zip_content_length",
            format!("{base_url}/crate/{FOO}/{V1}/download"),
            ARCHIVE_SIZE,
        ),
        (
            "static_chunked",
            format!("{base_url}/-/rustdoc.static/asset.js"),
            STATIC_ASSET_SIZE,
        ),
    ];

    let mut group = c.benchmark_group("download");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(15));
    for (name, url, size) in &cases {
        assert_eq!(runtime.block_on(download(&client, url)), *size, "{name}");

        group.throughput(Throughput::Bytes(*size as u64));
        group.bench_function(*name, |b| {
            b.to_async(&runtime).iter(|| download(&client, url));
        });
    }
    group.finish();
}

criterion_group!(benches, download_bench);
criterion_main!(benches);
