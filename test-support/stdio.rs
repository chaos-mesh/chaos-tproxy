use std::io;
use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{ensure, Context as _};
use hyper::client::conn::Builder;
use hyper::{Body, Request, StatusCode, Version};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

use super::BINARY;

const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn cli_exit_status_and_output_streams() {
    for (args, code) in [
        (&["--help"][..], 0),
        (&["--version"], 0),
        (&["--unknown-option"], 1),
        (&[], 1),
        (&["--proxy"], 1),
        (&["Cargo.toml"], 1),
    ] {
        let output = std::process::Command::new(BINARY)
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
        assert_eq!(output.stdout.is_empty(), code != 0, "{args:?}");
        assert_eq!(stderr.is_empty(), code == 0, "{args:?}");
        match args {
            [] => assert!(stderr.contains("config file is required")),
            ["--proxy"] => assert!(stderr.contains("--ipc-path") && !stderr.contains("panicked")),
            ["Cargo.toml"] => assert!(stderr.contains("invalid file extension")),
            _ => {}
        }
    }
}

#[tokio::test]
async fn sigterm_during_partial_put_exits_with_stdin_still_open() {
    let mut child = Command::new(BINARY)
        .arg("-i")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Keep stdin out of Child::wait, which would otherwise close it.
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let headers = b"PUT / HTTP/1.1\r\nHost: localhost\r\n\
                    Content-Length: 2\r\nExpect: 100-continue\r\n\r\n";
    stdin.write_all(headers).await.unwrap();
    // Hyper sends Continue once the handler starts reading the body.
    const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
    let mut reply = [0; CONTINUE.len()];
    timeout(TIMEOUT, stdout.read_exact(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&reply, CONTINUE);
    stdin.write_all(b"{").await.unwrap();
    assert_eq!(
        unsafe { libc::kill(child.id().unwrap() as i32, libc::SIGTERM) },
        0
    );
    let status = timeout(TIMEOUT, child.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(0));
}

struct ChildIo {
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl AsyncRead for ChildIo {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildIo {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

#[tokio::test]
async fn http2_configuration_errors_preserve_connection_and_stdin_eof_exits() {
    let mut child = Command::new(BINARY)
        .arg("-i")
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let io = ChildIo {
        stdin: child.stdin.take().unwrap(),
        stdout: child.stdout.take().unwrap(),
    };
    let mut stderr = child.stderr.take().unwrap();
    let stderr_reader = tokio::spawn(async move {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).await.unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    });

    let requests: anyhow::Result<()> = async {
        let (mut sender, connection) =
            timeout(TIMEOUT, Builder::new().http2_only(true).handshake(io))
                .await
                .context("HTTP/2 handshake timed out")??;
        let driver = tokio::spawn(connection);
        let result = async {
            for (json, expected_status, expected_error) in [
                ("{}", StatusCode::OK, None),
                (
                    r#""notconfig""#,
                    StatusCode::BAD_REQUEST,
                    Some("invalid type"),
                ),
                (
                    r#"{"proxy_ports":[]}"#,
                    StatusCode::BAD_REQUEST,
                    Some("proxy_ports must not be empty"),
                ),
                ("{}", StatusCode::OK, None),
            ] {
                timeout(TIMEOUT, async {
                    let request = Request::put("http://localhost/")
                        .header("content-type", "application/json")
                        .body(Body::from(json))?;
                    let response = sender.send_request(request).await?;
                    ensure!(response.version() == Version::HTTP_2, "expected HTTP/2");
                    ensure!(
                        response.status() == expected_status,
                        "PUT {json} returned {}, expected {expected_status}",
                        response.status()
                    );
                    let body = hyper::body::to_bytes(response.into_body()).await?;
                    if let Some(expected_error) = expected_error {
                        ensure!(
                            String::from_utf8_lossy(&body).contains(expected_error),
                            "missing configuration error {expected_error:?} in {body:?}"
                        );
                    } else {
                        ensure!(
                            body.is_empty(),
                            "unexpected successful response body {body:?}"
                        );
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .with_context(|| format!("PUT {json} timed out"))??;
            }
            Ok(())
        }
        .await;
        driver.abort();
        let _ = driver.await;
        result
    }
    .await;

    if let Err(error) = requests {
        child.kill().await.unwrap();
        panic!("{error:#}\nstderr:\n{}", stderr_reader.await.unwrap());
    }
    let status = match timeout(TIMEOUT, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            child.kill().await.unwrap();
            panic!(
                "stdin EOF did not stop the process\nstderr:\n{}",
                stderr_reader.await.unwrap()
            );
        }
    };
    let stderr = stderr_reader.await.unwrap();
    let status = status.unwrap();
    assert_eq!(status.code(), Some(0), "stderr:\n{stderr}");
}
