use std::convert::TryInto;
use std::path::PathBuf;

use tokio::signal::unix::SignalKind;
use tokio::sync::oneshot::channel;

use crate::proxy::http::server::HttpServer;
use crate::signal::Signals;

pub mod bootstrap;
pub mod handler;
pub mod proxy;
pub mod raw_config;
pub mod signal;

pub async fn proxy_main(path: PathBuf) -> anyhow::Result<()> {
    tracing::info!("Proxy get uds path {:?}", path);
    let mut signals = Signals::from_kinds(&[SignalKind::interrupt(), SignalKind::terminate()])?;
    let (raw_config, completion) = bootstrap::receive(&path).await?;
    let mut server = match raw_config.try_into().and_then(HttpServer::bind) {
        Ok(server) => server,
        Err(error) => {
            if let Err(report_error) = completion.failed(&error).await {
                return Err(error.context(format!("report startup failure: {report_error:#}")));
            }
            return Err(error);
        }
    };
    completion.ready().await?;
    let (sender, rx) = channel();
    let serving = server.serve(rx);
    tokio::pin!(serving);
    tokio::select! {
        result = &mut serving => result,
        result = signals.wait() => {
            let _ = sender.send(());
            result?;
            serving.await
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    use super::*;
    use crate::bootstrap::BootstrapServer;
    use crate::raw_config::{RawConfig, TLSRawConfig};

    #[tokio::test]
    async fn missing_bootstrap_socket_returns_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let error = proxy_main(dir.path().join("missing.sock"))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::NotFound
        );
    }

    fn invalid_tls_config() -> RawConfig {
        RawConfig {
            tls: Some(TLSRawConfig::default()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn config_conversion_failure_reaches_both_processes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.sock");
        let server = BootstrapServer::bind(path.clone(), &invalid_tls_config()).unwrap();
        let (controller, proxy) =
            tokio::join!(server.wait_ready(Duration::from_secs(2)), proxy_main(path));
        assert_eq!(proxy.unwrap_err().to_string(), "empty cert");
        assert_eq!(
            controller.unwrap_err().to_string(),
            "proxy startup failed: empty cert"
        );
    }

    async fn startup_after_controller_disconnect(config: &[u8]) -> anyhow::Error {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bootstrap.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (_, proxy) = tokio::join!(
            async {
                let (mut stream, _) = listener.accept().await.unwrap();
                stream.write_all(config).await.unwrap();
                // Close both halves before the proxy reads EOF and attempts a reply.
            },
            proxy_main(path)
        );
        proxy.unwrap_err()
    }

    #[tokio::test]
    async fn malformed_config_returns_json_error() {
        let error = startup_after_controller_disconnect(b"{").await;
        assert!(error.is::<serde_json::Error>());
    }

    #[tokio::test]
    async fn failed_reply_preserves_config_error() {
        let config = serde_json::to_vec(&invalid_tls_config()).unwrap();
        let error = startup_after_controller_disconnect(&config).await;
        assert!(error.to_string().starts_with("report startup failure:"));
        assert_eq!(error.root_cause().to_string(), "empty cert");
    }
}
