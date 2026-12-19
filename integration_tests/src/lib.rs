//! Helpers shared by the integration tests in `tests/`.

use anyhow::{Context as _, Result, bail};
use docs_rs_context::Context;
use docs_rs_web::{Config, run_web_server};
use reqwest::Url;
use std::{sync::Arc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    time,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

/// starts a test webserver.
///
/// Graceful shutdown is not needed, the test runtime will clean up after
/// the test is finished.
pub async fn start_web_server(config: Arc<Config>, context: Arc<Context>) -> Result<Url> {
    let socket_addr = {
        // find free local random port.
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("error binding socket for web server")?;

        listener.local_addr()?
    };

    tokio::spawn(async move {
        run_web_server(Some(socket_addr), config, context, CancellationToken::new())
            .await
            .expect("error starting web server")
    });

    const WAIT_DURATION: Duration = Duration::from_millis(10);
    const WAIT_ATTEMPTS: usize = 20;

    for _attempt in 0..WAIT_ATTEMPTS {
        if TcpStream::connect(socket_addr).await.is_ok() {
            return Ok(Url::parse(&format!("http://{}/", socket_addr))?);
        }
        debug!("waiting for webserver to start...");
        time::sleep(WAIT_DURATION).await;
    }

    bail!(
        "test web server failed to start after {}s",
        (WAIT_DURATION * WAIT_ATTEMPTS as u32).as_secs()
    );
}
