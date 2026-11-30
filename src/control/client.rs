//! A client for the control API, for `heliobridge control`.
//!
//! The container image has no shell and no `curl`, so reaching the socket from `docker exec` takes a client
//! in the binary itself. One request, one connection; the answer is copied out as it arrives, so a route that
//! streams JSON Lines shows each line when it comes rather than all of them at the end.

use std::path::{Path, PathBuf};

use http_body_util::{BodyExt as _, Full};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use snafu::{ResultExt as _, Snafu};
use tokio::io::{AsyncWrite, AsyncWriteExt as _};
use tokio::net::UnixStream;

/// Why a request could not be made or its answer not passed on.
#[derive(Debug, Snafu)]
pub enum ClientError {
    /// No control API answered at the socket.
    #[snafu(display("could not connect to the control socket {}", path.display()))]
    Connect {
        /// The socket.
        path: PathBuf,
        /// What connecting said.
        source: std::io::Error,
    },
    /// The method is not one HTTP knows.
    #[snafu(display("{method:?} is not an HTTP method"))]
    Method {
        /// The method given.
        method: String,
        /// What parsing it said.
        source: http::method::InvalidMethod,
    },
    /// The route cannot be put in a request.
    #[snafu(display("{path:?} cannot be requested"))]
    Request {
        /// The route given.
        path: String,
        /// What building the request said.
        source: http::Error,
    },
    /// The connection failed mid-request.
    #[snafu(display("the request failed"))]
    Http {
        /// What the connection said.
        source: hyper::Error,
    },
    /// The answer could not be written out.
    #[snafu(display("could not write the answer"))]
    Write {
        /// What writing said.
        source: std::io::Error,
    },
}

/// Send one request to the control API at `socket`, and copy the answer to `out` on success or to `err`
/// otherwise, preceded there by the status. Returns the status.
///
/// A body is sent as JSON, which is what every route that takes one expects. An answer that does not end in a
/// newline gets one, so the next prompt starts on a line of its own.
///
/// # Errors
///
/// [`ClientError`] when nothing answers at the socket, the request cannot be built, the connection fails, or
/// the answer cannot be written.
pub async fn request<O, E>(
    socket: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    out: &mut O,
    err: &mut E,
) -> Result<http::StatusCode, ClientError>
where
    O: AsyncWrite + Unpin,
    E: AsyncWrite + Unpin,
{
    let method = http::Method::from_bytes(method.to_ascii_uppercase().as_bytes()).context(MethodSnafu { method })?;
    let mut request = http::Request::builder()
        .method(method)
        .uri(path)
        // HTTP/1.1 requires one; the API serves no other host.
        .header(http::header::HOST, "localhost");
    if body.is_some() {
        request = request.header(http::header::CONTENT_TYPE, "application/json");
    }
    let request = request
        .body(Full::new(Bytes::from(body.unwrap_or_default().to_owned())))
        .context(RequestSnafu { path })?;

    let stream = UnixStream::connect(socket)
        .await
        .context(ConnectSnafu { path: socket })?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .context(HttpSnafu)?;
    // Drives the socket; it ends with the exchange, and an error there surfaces through `send_request` or the
    // body instead.
    let driver = tokio::spawn(connection);

    let response = sender.send_request(request).await.context(HttpSnafu)?;
    let status = response.status();
    if status.is_success() {
        copy(response.into_body(), out).await?;
    } else {
        err.write_all(format!("{status}\n").as_bytes())
            .await
            .context(WriteSnafu)?;
        copy(response.into_body(), err).await?;
    }
    driver.abort();
    Ok(status)
}

/// Copy a body out frame by frame, flushing each, and end it with a newline if it has none.
async fn copy<W: AsyncWrite + Unpin>(mut body: hyper::body::Incoming, to: &mut W) -> Result<(), ClientError> {
    let mut last = None;
    while let Some(frame) = body.frame().await {
        let Ok(chunk) = frame.context(HttpSnafu)?.into_data() else {
            continue;
        };
        if let Some(&byte) = chunk.last() {
            last = Some(byte);
        }
        to.write_all(&chunk).await.context(WriteSnafu)?;
        to.flush().await.context(WriteSnafu)?;
    }
    if last.is_some_and(|byte| byte != b'\n') {
        to.write_all(b"\n").await.context(WriteSnafu)?;
    }
    to.flush().await.context(WriteSnafu)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{ClientError, request};
    use crate::control::{Registry, listen};
    use crate::growatt::driver::Growatt;
    use crate::target::Targets;

    fn socket(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("heliobridge-client-{name}-{}.sock", std::process::id()))
    }

    #[tokio::test]
    async fn a_success_goes_to_standard_output_and_an_error_to_standard_error() {
        let path = socket("answers");
        listen(&path, Registry::default(), Targets::new(None, 1), Arc::new(Growatt)).expect("listen");
        let (mut out, mut err) = (Vec::new(), Vec::new());

        let status = request(&path, "get", "/healthz", None, &mut out, &mut err)
            .await
            .expect("answered");
        assert!(status.is_success());
        assert_eq!(String::from_utf8_lossy(&out), "ok\n");
        assert!(err.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        let status = request(&path, "GET", "/devices/0EXAMPLE00000001", None, &mut out, &mut err)
            .await
            .expect("answered");
        assert!(!status.is_success());
        assert!(out.is_empty(), "nothing on standard output for an error");
        let err = String::from_utf8_lossy(&err);
        assert!(err.starts_with(&format!("{status}\n")), "{err}");
        assert!(err.ends_with('\n'), "{err}");

        drop(std::fs::remove_file(&path));
    }

    #[tokio::test]
    async fn no_server_is_a_connection_error_naming_the_socket() {
        let path = socket("absent");
        let error = request(&path, "GET", "/devices", None, &mut Vec::new(), &mut Vec::new())
            .await
            .expect_err("nothing listens");
        assert!(matches!(error, ClientError::Connect { .. }));
        assert!(error.to_string().contains(&path.display().to_string()));
    }
}
