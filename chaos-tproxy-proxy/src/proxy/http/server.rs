use std::convert::TryInto;
use std::fmt;
use std::future::Future;
use std::matches;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::{anyhow, Result};
use http::header::HOST;
use http::uri::{PathAndQuery, Scheme, Uri};
use http::StatusCode;
use hyper::server::conn::Http;
use hyper::service::Service;
use hyper::{client, Body, Client, Request, Response};
use rustls::ClientConfig;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::select;
use tokio::sync::oneshot::Receiver;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, trace};

use crate::handler::http::action::{apply_request_action, apply_response_action};
use crate::handler::http::rule::Target;
use crate::handler::http::selector::{select_request, select_response, select_role};
use crate::proxy::http::config::{Config, HTTPConfig};
use crate::proxy::http::connector::HttpConnector;
use crate::proxy::tcp::listener::TcpListener;
use crate::proxy::tcp::transparent_socket::TransparentSocket;

/// HttpServer is the proxy service behind the iptables tproxy. It would accept the forwarded
/// connection from the iptables tproxy, and then let [HttpService] to handle the connection.
pub struct HttpServer {
    config: Config,
    listener: TcpListener,
}

impl HttpServer {
    pub fn bind(config: Config) -> Result<Self> {
        let addr = SocketAddr::from(([0, 0, 0, 0], config.http_config.listen_port));
        let listener = TcpListener::bind(addr)?;
        Ok(Self { config, listener })
    }

    pub async fn serve(&mut self, mut rx: Receiver<()>) -> Result<()> {
        tracing::info!("Proxy Listening");
        let http_config = Arc::new(self.config.http_config.clone());
        let rx_mut = &mut rx;

        loop {
            let stream = select! {
                stream = self.listener.accept() => {
                    stream
                },
                _ = &mut *rx_mut => {
                    return Ok(());
                }
            }?;
            let (addr_remote, addr_local) = match (stream.peer_addr(), stream.local_addr()) {
                (Ok(remote), Ok(local)) => (remote, local),
                (Err(err), _) | (_, Err(err)) => {
                    debug!("Skipping connection after address lookup failed: {}", err);
                    continue;
                }
            };
            debug!(target : "Accept streaming", "remote={:?}, local={:?}",addr_remote, addr_local);
            if let Some(tls_config) = &self.config.tls_config {
                let tls_client_config = Arc::new(tls_config.tls_client_config.clone());
                let tls_server_config = Arc::new(tls_config.tls_server_config.clone());
                let service = HttpService::new(
                    addr_remote,
                    addr_local,
                    http_config.clone(),
                    Some(tls_client_config.clone()),
                );
                let acceptor = TlsAcceptor::from(tls_server_config.clone());
                tokio::spawn(async move {
                    match serve_https(stream, &service, acceptor).await {
                        Ok(_) => {}
                        Err(e) => {
                            error!("{}", e);
                        }
                    };
                });
            } else {
                let service = HttpService::new(addr_remote, addr_local, http_config.clone(), None);
                tokio::spawn(async move {
                    match serve_http_with_error_return(stream, &service).await {
                        Ok(_) => {}
                        Err(e) => {
                            error!("{}", e);
                        }
                    };
                });
            }
        }
    }
}

/// serve_https would make the HttpService resolving the resolve TLS stream.
#[tracing::instrument(
    name = "TLS Stream",
    level = "error",
    skip_all,
    fields(peer = %service.remote, local = %service.target)
)]
pub async fn serve_https(
    stream: TcpStream,
    service: &HttpService,
    acceptor: TlsAcceptor,
) -> Result<()> {
    let log_key = format!(
        "{{ peer={},local={} }}",
        stream.peer_addr()?,
        stream.local_addr()?
    );

    let mut tls_stream = acceptor.accept(stream).await?;
    loop {
        let (r, parts) = Http::new()
            .serve_connection_with_parts(tls_stream, service.clone())
            .await;
        let part_stream = match r {
            Ok(()) => match parts {
                Some(part) => part.io,
                None => {
                    return Ok(());
                }
            },
            Err(e) => {
                // TODO(@STRRL): require similar error resolving in `serve_http_with_error_return`
                return Err(anyhow!("{}: stream block with error: {}", log_key, e));
            }
        };
        tls_stream = part_stream;
    }
}

///  serve_http_with_error_return would make the HttpService resolve the incoming TCP stream.
///
/// TODO(@STRRL): rename it to `serve_http` to keep naming consistent with `serve_https`
#[tracing::instrument(
    name = "Stream",
    level = "error",
    skip_all,
    fields(peer = %service.remote, local = %service.target)
)]
pub async fn serve_http_with_error_return(
    mut stream: TcpStream,
    service: &HttpService,
) -> Result<()> {
    loop {
        let (r, parts) = Http::new()
            .error_return(true)
            .serve_connection_with_parts(stream, service.clone())
            .await;
        let part_stream = match r {
            Ok(()) => match parts {
                Some(part) => part.io,
                None => {
                    return Ok(());
                }
            },
            Err(e) => {
                return if e.is_parse() {
                    debug!("Turn into tcp transfer.");
                    match parts {
                        Some(mut part) => {
                            let addr_target = part.io.local_addr()?;
                            let addr_local = part.io.peer_addr()?;
                            let socket = TransparentSocket::bind(addr_local)?;
                            debug!("Bind local addrs.");
                            let mut client_stream = socket.connect(addr_target).await?;
                            debug!("Connected target addrs.");
                            client_stream.write_all(part.read_buf.as_ref()).await?;
                            tokio::io::copy_bidirectional(&mut part.io, &mut client_stream).await?;
                            Ok(())
                        }
                        None => Ok(()),
                    }
                } else {
                    if !e.to_string().contains("error shutting down connection") {
                        tracing::info!("fail to serve http: {}", e);
                    }
                    Ok(())
                }
            }
        };
        stream = part_stream;
    }
}

/// HttpService could handle the forwarded connection from [HttpServer], it would parse the packet
/// content, forwarding the request to the target server, and then return the response to the client.
/// Also, it would inject the chaos at the same time.
#[derive(Clone)]
pub struct HttpService {
    remote: SocketAddr,
    target: SocketAddr,
    config: Arc<HTTPConfig>,
    tls_client_config: Option<Arc<ClientConfig>>,
}

impl fmt::Debug for HttpService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpService")
            .field("remote", &self.remote)
            .field("target", &self.target)
            .field("config", &self.config)
            .finish()
    }
}

impl HttpService {
    fn new(
        addr_remote: SocketAddr,
        addr_target: SocketAddr,
        config: Arc<HTTPConfig>,
        tls_client_config: Option<Arc<ClientConfig>>,
    ) -> Self {
        Self {
            remote: addr_remote,
            target: addr_target,
            config,
            tls_client_config,
        }
    }

    /// role_ok would check the role of the chaos-tproxy, eg. working on client-side or server-side.
    /// If `role` in config is `None`, it would effect both client-side and server-side.
    fn role_ok(&self) -> bool {
        let role = match &self.config.role {
            None => return true,
            Some(r) => r.clone(),
        };

        select_role(&self.remote.ip(), &self.target.ip(), &role)
    }

    /// handle would execute the core inject and forward logic.
    #[tracing::instrument(
        name = "handle HTTP Request",
        level = "error",
        skip_all,
        fields(remote = %self.remote, target = %self.target)
    )]
    async fn handle(self, mut request: Request<Body>) -> Result<Response<Body>> {
        debug!("Proxy is handling http request");

        let role_ok = self.role_ok();
        let request_rules: Vec<_> = self
            .config
            .rules
            .iter()
            .filter(|rule| {
                role_ok
                    && matches!(rule.target, Target::Request)
                    && select_request(self.target.port(), &request, &rule.selector)
            })
            .collect();

        // inject chaos into request
        for rule in request_rules {
            debug!("request matched, rule({:?})", rule);
            request = apply_request_action(request, &rule.actions).await?;
        }

        let uri = request.uri().clone();
        let method = request.method().clone();
        let headers = request.headers().clone();
        trace!("URI: {}", request.uri());
        let mut parts = request.uri().clone().into_parts();

        // because the original request URL is not carried in the HTTP request, we should rebuild it.
        parts.authority = match request
            .headers()
            .iter()
            .find(|(header_name, _)| **header_name == HOST)
        {
            None => self.target.to_string().parse().ok(),
            Some((_, value)) => Some(value.as_bytes().try_into()?),
        };
        trace!("authority: {:?}", parts.authority);
        if parts.path_and_query.is_none() {
            parts.path_and_query = Some(PathAndQuery::from_static("/"))
        }
        if self.tls_client_config.is_some() {
            parts.scheme = Some(Scheme::HTTPS);
        } else {
            parts.scheme = Some(Scheme::HTTP);
        }

        *request.uri_mut() = Uri::from_parts(parts)?;

        // forward HTTP/HTTPS request
        let rsp_fut = if let Some(tls_client_config) = &self.tls_client_config {
            let https = hyper_rustls::HttpsConnectorBuilder::new()
                .with_tls_config((**tls_client_config).clone())
                .https_only()
                .enable_http1()
                .enable_http2()
                .wrap_connector(HttpConnector::new(self.target, self.remote));

            let client: client::Client<_, hyper::Body> = client::Client::builder().build(https);
            client.request(request)
        } else {
            let client = Client::builder().build(HttpConnector::new(self.target, self.remote));
            client.request(request)
        };

        let mut response = match rsp_fut.await {
            Ok(resp) => resp,
            Err(err) => {
                error!("fail to forward request: {}", err);
                Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Body::empty())?
            }
        };

        let response_rules: Vec<_> = self
            .config
            .rules
            .iter()
            .filter(|rule| {
                role_ok
                    && matches!(rule.target, Target::Response)
                    && select_response(
                        self.target.port(),
                        &uri,
                        &method,
                        &headers,
                        &response,
                        &rule.selector,
                    )
            })
            .collect();

        // inject chaos into response
        for rule in response_rules {
            debug!("response matched");
            response = apply_response_action(response, &rule.actions).await?;
        }
        Ok(response)
    }
}

impl Service<Request<Body>> for HttpService {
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
        Box::pin(self.clone().handle(request))
    }
}

#[cfg(test)]
mod tests {
    use std::convert::TryFrom;
    use std::io;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use futures::task::noop_waker;
    use serde_json::{json, Value};
    use tokio::io::AsyncReadExt;
    use tokio::sync::oneshot;
    use tokio::time::timeout;

    use super::*;
    use crate::proxy::http::config::TLSConfig;
    use crate::raw_config::{RawConfig, RawFile, Role, TLSRawConfig};

    const TIMEOUT: Duration = Duration::from_secs(3);
    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n";

    fn config(rules: Value) -> Config {
        Config::try_from(RawConfig {
            rules: serde_json::from_value(rules).unwrap(),
            ..Default::default()
        })
        .unwrap()
    }

    fn tls_config() -> TLSConfig {
        TLSConfig::try_from(TLSRawConfig {
            cert_file: RawFile::Contents(include_bytes!("../../../testdata/tls.crt").to_vec()),
            key_file: RawFile::Contents(include_bytes!("../../../testdata/tls-pkcs1.key").to_vec()),
            ca_file: None,
        })
        .unwrap()
    }

    fn service(rules: Value) -> HttpService {
        // Distinct loopback addresses for role checks, destination port zero for failed forwards.
        HttpService::new(
            SocketAddr::from(([127, 0, 0, 2], 0)),
            SocketAddr::from(([127, 0, 0, 1], 0)),
            Arc::new(config(rules).http_config),
            None,
        )
    }

    #[test]
    fn role_uses_remote_for_client_and_target_for_server() {
        let mut service = service(json!([]));
        let debug = format!("{service:?}");
        assert!(debug.contains(&service.remote.to_string()));
        assert!(debug.contains(&service.target.to_string()));
        let remote = Ipv4Addr::new(127, 0, 0, 2);
        let target = Ipv4Addr::LOCALHOST;
        for (role, expected) in [
            (None, true),
            (Some(Role::Client(vec![remote])), true),
            (Some(Role::Client(vec![target])), false),
            (Some(Role::Server(vec![target])), true),
            (Some(Role::Server(vec![remote])), false),
        ] {
            Arc::make_mut(&mut service.config).role = role;
            assert_eq!(service.role_ok(), expected, "{:?}", service.config.role);
        }
    }

    #[tokio::test]
    async fn request_rules_match_original_path_and_abort_before_forwarding() {
        let mut service = service(json!([
            {"target": "Request", "selector": {"path": "/old"},
             "actions": {"replace": {"path": "/new"}}},
            {"target": "Request", "selector": {"path": "/old"}, "actions": {"abort": true}}
        ]));
        let waker = noop_waker();
        assert!(matches!(
            service.poll_ready(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(()))
        ));
        // If the abort is skipped, URI reconstruction will reject this Host.
        let request = Request::get("/old")
            .header(HOST, "bad host")
            .body(Body::empty())
            .unwrap();
        let error = service.call(request).await.unwrap_err();
        assert_eq!(error.to_string(), "Abort applied");
    }

    #[tokio::test]
    async fn invalid_host_fails_before_forwarding() {
        let request = Request::get("/")
            .header(HOST, "bad host")
            .body(Body::empty())
            .unwrap();
        let error = service(json!([])).handle(request).await.unwrap_err();
        assert!(error.is::<http::uri::InvalidUri>());
    }

    #[tokio::test]
    async fn failed_http_and_https_forwards_return_bad_gateway() {
        for tls in [None, Some(Arc::new(tls_config().tls_client_config))] {
            let mut service = service(json!([]));
            service.tls_client_config = tls;
            let request = Request::get("/")
                .header(HOST, "localhost")
                .body(Body::empty())
                .unwrap();
            let response = service.handle(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        }
    }

    #[tokio::test]
    async fn response_rules_match_modified_request_and_original_bad_gateway() {
        let service = service(json!([
            {"target": "Request", "selector": {}, "actions": {"replace": {
                "path": "/new", "method": "POST", "headers": {"x-tag": "changed"}
            }}},
            {"target": "Response", "selector": {
                "path": "/new", "method": "POST", "request_headers": {"x-tag": "changed"}, "code": 502
            }, "actions": {"replace": {"code": 503}}},
            {"target": "Response", "selector": {"code": 502},
             "actions": {"replace": {"headers": {"x-error": "upstream"}}}}
        ]));
        let request = Request::get("/old").body(Body::empty()).unwrap();
        let response = service.handle(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["x-error"], "upstream");
    }

    async fn connected_pair(bytes: &[u8]) -> (TcpStream, TcpStream) {
        let (listener, addr) = TcpListener::loopback().await;
        let mut client = TcpStream::connect(addr).await.unwrap();
        let server = listener.accept().await.unwrap();
        client.write_all(bytes).await.unwrap();
        (client, server)
    }

    async fn assert_closed_without_response(mut client: TcpStream) {
        let n = timeout(TIMEOUT, client.read(&mut [0]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn abort_closes_http_exchange_without_a_response() {
        let (client, stream) = connected_pair(GET).await;
        let service = service(json!([
            {"target": "Request", "selector": {}, "actions": {"abort": true}}
        ]));
        timeout(TIMEOUT, serve_http_with_error_return(stream, &service))
            .await
            .unwrap()
            .unwrap();
        assert_closed_without_response(client).await;
    }

    #[tokio::test]
    async fn non_http_bytes_propagate_raw_tcp_socket_failure() {
        // Keep the peer's address occupied even on hosts that allow IP_TRANSPARENT.
        let (_client, stream) = connected_pair(b"\x00not HTTP\r\n\r\n").await;
        let service = service(json!([]));
        let error = timeout(TIMEOUT, serve_http_with_error_return(stream, &service))
            .await
            .unwrap()
            .unwrap_err();
        assert!(error.is::<io::Error>());
    }

    #[tokio::test]
    async fn tls_rejects_plaintext_before_serving_http() {
        let (_client, stream) = connected_pair(GET).await;
        let acceptor = TlsAcceptor::from(Arc::new(tls_config().tls_server_config));
        let service = service(json!([]));
        let error = timeout(TIMEOUT, serve_https(stream, &service, acceptor))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn server_dispatches_connections_until_shutdown() {
        let (listener, addr) = TcpListener::loopback().await;
        let mut server = HttpServer {
            listener,
            config: config(json!([
                {"target": "Request", "selector": {}, "actions": {"abort": true}}
            ])),
        };
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move { server.serve(rx).await });
        for _ in 0..2 {
            let mut client = TcpStream::connect(addr).await.unwrap();
            client.write_all(GET).await.unwrap();
            assert_closed_without_response(client).await;
        }
        tx.send(()).unwrap();
        timeout(TIMEOUT, task).await.unwrap().unwrap().unwrap();
    }
}
