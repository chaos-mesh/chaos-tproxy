use std::convert::TryInto;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::Error;
use futures::future::poll_fn;
use futures::TryStreamExt;
use http::{Method, Request, Response, StatusCode};
use hyper::server::conn::{Connection, Http};
use hyper::service::Service;
use hyper::Body;
use tokio::select;
use tokio::sync::oneshot::{channel, Receiver, Sender};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::instrument;

use crate::cmd::interactive::stdio::StdStream;
use crate::proxy::config::Config;
use crate::proxy::exec::Proxy;
use crate::raw_config::RawConfig;

#[derive(Debug)]
pub struct ConfigServer {
    proxy: Arc<Mutex<Proxy>>,
    task: Option<JoinHandle<Result<(), Error>>>,
    rx: Option<Receiver<()>>,
    sender: Option<Sender<()>>,
}

impl ConfigServer {
    pub fn new(proxy: Proxy) -> Self {
        let (sender, rx) = channel();
        Self {
            proxy: Arc::new(Mutex::new(proxy)),
            task: None,
            rx: Some(rx),
            sender: Some(sender),
        }
    }

    pub fn serve_interactive(&mut self) {
        let mut rx = self.rx.take().unwrap();
        let mut service = ConfigService(self.proxy.clone());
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
                        Connection::graceful_shutdown(Pin::new(&mut conn));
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
        // Cancel incomplete requests before stopping the proxy, even if stdin stays open.
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(());
        }
        let result = self.wait().await;
        self.proxy.lock().await.stop().await?;
        result
    }
}

pub struct ConfigService(Arc<Mutex<Proxy>>);

impl ConfigService {
    async fn read_config(request: Request<Body>) -> anyhow::Result<Config> {
        let request_data: Vec<u8> = request
            .into_body()
            .try_fold(vec![], |mut data, seg| {
                data.extend(seg);
                futures::future::ok(data)
            })
            .await?;

        let raw_config: RawConfig = serde_json::from_slice(&request_data)?;
        raw_config.try_into()
    }

    #[instrument]
    async fn handle(
        proxy: Arc<Mutex<Proxy>>,
        request: Request<Body>,
    ) -> anyhow::Result<Response<Body>> {
        if request.method() != Method::PUT {
            return Ok(Response::builder()
                .status(StatusCode::METHOD_NOT_ALLOWED)
                .body(Body::empty())?);
        }

        let config = match Self::read_config(request).await {
            Err(e) => {
                return Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(e.to_string().into())?);
            }
            Ok(c) => c,
        };

        if let Err(error) = proxy.lock().await.reload(config.proxy_config).await {
            tracing::error!("proxy reload failed: {error:#}");
            return Ok(Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .body(format!("{error:#}").into())?);
        }

        Ok(Response::builder()
            .status(StatusCode::OK)
            .body(Body::empty())?)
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
        Box::pin(Self::handle(self.0.clone(), request))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn service_checks_method_and_body_before_reloading() {
        let mut service = ConfigService(Arc::new(Mutex::new(Proxy::new(0).await.unwrap())));
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        assert!(matches!(service.poll_ready(&mut cx), Poll::Ready(Ok(()))));
        for (method, body, status) in [
            (Method::GET, "", StatusCode::METHOD_NOT_ALLOWED),
            (Method::PUT, "{", StatusCode::BAD_REQUEST),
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
        let mut server = ConfigServer::new(Proxy::new(0).await.unwrap());
        server.wait().await.unwrap();
    }

    #[tokio::test]
    async fn stop_cancels_an_incomplete_put_without_waiting_for_eof() {
        let mut server = ConfigServer::new(Proxy::new(0).await.unwrap());
        let mut service = ConfigService(server.proxy.clone());
        let (mut sender, body) = Body::channel();
        let mut request = service.call(Request::put("/").body(body).unwrap());
        assert!(futures::poll!(&mut request).is_pending());
        assert!(server.proxy.try_lock().is_ok());

        let shutdown = server.rx.take().unwrap();
        server.task = Some(tokio::spawn(async move {
            select! {
                _ = shutdown => Ok(()),
                _ = request => panic!("PUT completed before body EOF"),
            }
        }));
        tokio::time::timeout(Duration::from_secs(2), server.stop())
            .await
            .unwrap()
            .unwrap();
        assert!(sender.send_data("{}".into()).await.is_err());
    }
}
