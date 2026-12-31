use std::convert::TryInto;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::Error;
use futures::future::poll_fn;
use futures::TryStreamExt;
use http::{Method, Request, Response, StatusCode};
use hyper::server::conn::Http;
use hyper::service::Service;
use hyper::Body;
use tokio::select;
use tokio::sync::oneshot::{channel, Receiver, Sender};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tracing::instrument;

use crate::cmd::interactive::stdio::StdStream;
use crate::proxy::config::Config;
use crate::proxy::exec::{Proxy, ReloadStatus};
use crate::raw_config::RawConfig;

#[derive(Debug)]
pub struct ConfigServer {
    proxy: Arc<Mutex<Proxy>>,
    task: Option<JoinHandle<Result<(), Error>>>,
    rx: Option<Receiver<()>>,
    sender: Option<Sender<()>>,
    cancel: watch::Sender<bool>,
}

impl ConfigServer {
    pub fn new(proxy: Proxy) -> Self {
        let (sender, rx) = channel();
        let (cancel, _) = watch::channel(false);
        Self {
            proxy: Arc::new(Mutex::new(proxy)),
            task: None,
            rx: Some(rx),
            sender: Some(sender),
            cancel,
        }
    }

    pub fn serve_interactive(&mut self) {
        let mut rx = self.rx.take().unwrap();
        let mut service = ConfigService {
            proxy: self.proxy.clone(),
            cancel: self.cancel.subscribe(),
        };
        self.task = Some(tokio::spawn(async move {
            let rx_mut = &mut rx;
            let mut stream = StdStream::new();
            loop {
                let mut conn = Http::new()
                    .http1_half_close(true)
                    .serve_connection(&mut stream, &mut service);
                let result = select! {
                    _ = &mut *rx_mut => {
                        tracing::trace!("catch signal in config server.");
                        return Ok(());
                    },
                    ret = poll_fn(|cx| conn.poll_without_shutdown(cx)) => ret,
                };
                if let Some(parts) = conn.try_into_parts() {
                    if result.is_ok() {
                        parts.io.prepend(parts.read_buf);
                    }
                }
                if let Err(error) = result {
                    tracing::error!("{}", error);
                }
                if stream.is_exhausted() {
                    return Ok(());
                }
            }
        }));
    }

    pub async fn wait(&mut self) -> anyhow::Result<()> {
        let result = match self.task.as_mut() {
            Some(task) => task.await,
            None => return Ok(()),
        };
        self.task.take();
        result?
    }

    pub async fn stop(mut self) -> anyhow::Result<()> {
        // Cancel incomplete requests and any pending startup wait before stopping the proxy.
        let _ = self.cancel.send(true);
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(());
        }
        let result = self.wait().await;
        self.proxy.lock().await.stop().await?;
        result
    }
}

pub struct ConfigService {
    proxy: Arc<Mutex<Proxy>>,
    cancel: watch::Receiver<bool>,
}

enum ApplyError {
    InvalidConfig(Error),
    ReloadFailed(Error),
}

async fn apply_config(
    proxy: Arc<Mutex<Proxy>>,
    cancel: watch::Receiver<bool>,
    raw_config: RawConfig,
) -> Result<ReloadStatus, ApplyError> {
    let mut proxy = proxy.lock().await;
    if *cancel.borrow() {
        return Ok(ReloadStatus::Cancelled);
    }
    let config: Config = raw_config.try_into().map_err(ApplyError::InvalidConfig)?;
    proxy
        .reload_with_cancel(config.proxy_config, cancel)
        .await
        .map_err(ApplyError::ReloadFailed)
}

impl ConfigService {
    async fn read_raw_config(request: Request<Body>) -> anyhow::Result<RawConfig> {
        let request_data: Vec<u8> = request
            .into_body()
            .try_fold(vec![], |mut data, seg| {
                data.extend(seg);
                futures::future::ok(data)
            })
            .await?;

        Ok(serde_json::from_slice(&request_data)?)
    }

    #[instrument(skip(cancel))]
    async fn handle(
        proxy: Arc<Mutex<Proxy>>,
        cancel: watch::Receiver<bool>,
        request: Request<Body>,
    ) -> anyhow::Result<Response<Body>> {
        if request.method() != Method::PUT {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .body(Body::empty())?);
        }

        let raw_config = match Self::read_raw_config(request).await {
            Err(e) => {
                return Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(e.to_string().into())?);
            }
            Ok(c) => c,
        };

        // Run conversion and reload on a detached task so a dropped HTTP/2 stream
        // (RST_STREAM) cannot skip rollback or leave partial network changes behind.
        let (tx, rx) = channel();
        tokio::spawn(async move {
            let outcome = apply_config(proxy, cancel, raw_config).await;
            if let Err(ApplyError::ReloadFailed(ref error)) = outcome {
                tracing::error!("proxy reload failed: {error:#}");
            }
            let _ = tx.send(outcome);
        });

        match rx.await {
            Ok(Ok(ReloadStatus::Started)) => Ok(Response::builder()
                .status(StatusCode::OK)
                .body(Body::empty())?),
            Ok(Ok(ReloadStatus::Cancelled)) => Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body("server shutting down".into())?),
            Ok(Err(ApplyError::InvalidConfig(error))) => Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .body(error.to_string().into())?),
            Ok(Err(ApplyError::ReloadFailed(error))) => Ok(Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(format!("{error:#}").into())?),
            Err(_) => Ok(Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body("reload task terminated unexpectedly".into())?),
        }
    }
}

impl Service<Request<Body>> for ConfigService {
    type Response = Response<Body>;
    type Error = anyhow::Error;
    #[allow(clippy::type_complexity)]
    type Future =
        Pin<Box<dyn 'static + Send + Future<Output = Result<Self::Response, Self::Error>>>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    #[inline]
    fn call(&mut self, request: Request<Body>) -> Self::Future {
        Box::pin(Self::handle(
            self.proxy.clone(),
            self.cancel.clone(),
            request,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn test_service(proxy: Arc<Mutex<Proxy>>) -> (ConfigService, watch::Sender<bool>) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        (
            ConfigService {
                proxy,
                cancel: cancel_rx,
            },
            cancel_tx,
        )
    }

    #[tokio::test]
    async fn service_checks_method_and_body_before_reloading() {
        let (mut service, _cancel) = test_service(Arc::new(Mutex::new(Proxy::new(0).await)));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(service.poll_ready(&mut cx), Poll::Ready(Ok(()))));
        for (method, body, status) in [
            (Method::GET, "", StatusCode::METHOD_NOT_ALLOWED),
            (Method::PUT, "{", StatusCode::BAD_REQUEST),
            (
                Method::PUT,
                r#"{"proxy_ports":[]}"#,
                StatusCode::BAD_REQUEST,
            ),
            (Method::PUT, "{}", StatusCode::OK),
        ] {
            let request = Request::builder()
                .method(method)
                .body(Body::from(body))
                .unwrap();
            assert_eq!(service.call(request).await.unwrap().status(), status);
        }
    }

    #[tokio::test]
    async fn wait_before_serving_is_a_noop() {
        let mut server = ConfigServer::new(Proxy::new(0).await);
        server.wait().await.unwrap();
    }

    #[tokio::test]
    async fn incomplete_put_does_not_hold_proxy_lock() {
        let proxy = Arc::new(Mutex::new(Proxy::new(0).await));
        let (mut service, _cancel) = test_service(proxy.clone());
        let (_sender, body) = Body::channel();
        let mut request = service.call(Request::put("/").body(body).unwrap());
        assert!(futures::poll!(&mut request).is_pending());
        assert!(proxy.try_lock().is_ok());
    }

    #[tokio::test]
    async fn config_conversion_waits_for_proxy_lock_and_completes_after_request_drop() {
        let proxy = Arc::new(Mutex::new(Proxy::new(0).await));
        let (mut service, _cancel) = test_service(proxy.clone());
        let guard = proxy.clone().lock_owned().await;

        let mut invalid = service.call(
            Request::put("/")
                .body(Body::from(r#"{"proxy_ports":[]}"#))
                .unwrap(),
        );
        // Drive past body read so the apply task is spawned and blocked on proxy.lock().
        assert!(futures::poll!(&mut invalid).is_pending());
        tokio::task::yield_now().await;
        assert!(futures::poll!(&mut invalid).is_pending());

        // Drop a second queued request (simulating HTTP/2 RST_STREAM) while locked;
        // once unlocked, both tasks run serialized without panicking or leaking the lock.
        let mut dropped = service.call(Request::put("/").body(Body::from("{}")).unwrap());
        assert!(futures::poll!(&mut dropped).is_pending());
        tokio::task::yield_now().await;
        drop(dropped);

        drop(guard);
        let response = tokio::time::timeout(Duration::from_secs(2), invalid)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // Acquiring the lock confirms the dropped request's spawned task also finished cleanly.
        tokio::time::timeout(Duration::from_secs(2), proxy.lock())
            .await
            .unwrap();
    }
}
