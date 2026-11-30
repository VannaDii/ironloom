//! One fixed public handshake, followed by exact ownership of the same retained connection.
use super::runtime::EngineAuthority;
use hyper_util::{
    client::legacy::connect::{Connection, HttpInfo},
    rt::TokioIo,
};
use ironloom_core::ActorId;
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tower_layer::Layer;
use tower_service::Service;

type Error = Box<dyn std::error::Error + Send + Sync>;
const PUBLIC_HEALTH_REQUEST: &[u8] =
    b"HEAD /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n";
const MAX_HEALTH_HEADERS: usize = 16 * 1024;
const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);

fn invalid_response() -> std::io::Error {
    std::io::Error::other("invalid public helper handshake")
}
fn validate_response(bytes: &[u8]) -> Result<(), std::io::Error> {
    let text = std::str::from_utf8(bytes).map_err(|_| invalid_response())?;
    let mut lines = text
        .strip_suffix("\r\n\r\n")
        .ok_or_else(invalid_response)?
        .split("\r\n");
    let mut status = lines.next().ok_or_else(invalid_response)?.splitn(3, ' ');
    let version = status.next().ok_or_else(invalid_response)?;
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(invalid_response());
    }
    let code = status.next().ok_or_else(invalid_response)?;
    if code.len() != 3
        || !code.bytes().all(|byte| byte.is_ascii_digit())
        || !(200..600).contains(&code.parse::<u16>().map_err(|_| invalid_response())?)
    {
        return Err(invalid_response());
    }
    http::HeaderValue::from_str(status.next().ok_or_else(invalid_response)?)
        .map_err(|_| invalid_response())?;
    let mut headers = http::HeaderMap::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(invalid_response)?;
        let name = http::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid_response())?;
        let value = http::HeaderValue::from_str(value.trim()).map_err(|_| invalid_response())?;
        headers.append(name, value);
    }
    // HEAD has no response body. A closing or ambiguously framed connection cannot be handed
    // to the existing HTTP client, and no new connection may substitute for this one.
    if headers.contains_key(http::header::TRANSFER_ENCODING) {
        return Err(invalid_response());
    }
    let lengths = headers
        .get_all(http::header::CONTENT_LENGTH)
        .iter()
        .collect::<Vec<_>>();
    if lengths.len() > 1
        || lengths.first().is_some_and(|value| {
            value
                .to_str()
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .is_none()
        })
    {
        return Err(invalid_response());
    }
    let mut keep_alive = false;
    for value in headers.get_all(http::header::CONNECTION) {
        for token in value
            .to_str()
            .map_err(|_| invalid_response())?
            .split(',')
            .map(str::trim)
        {
            if token.eq_ignore_ascii_case("close") {
                return Err(invalid_response());
            }
            keep_alive |= token.eq_ignore_ascii_case("keep-alive");
        }
    }
    if version == "HTTP/1.0" && !keep_alive {
        return Err(invalid_response());
    }
    Ok(())
}
async fn public_handshake<T: AsyncRead + AsyncWrite + Unpin>(
    connection: &mut T,
) -> Result<(), std::io::Error> {
    tokio::time::timeout(HEALTH_TIMEOUT, async {
        connection.write_all(PUBLIC_HEALTH_REQUEST).await?;
        connection.flush().await?;
        let mut response = Vec::new();
        while response.len() < MAX_HEALTH_HEADERS {
            // Never consume bytes belonging to a later response or buffer an unbounded body.
            response.push(connection.read_u8().await?);
            if response.ends_with(b"\r\n\r\n") {
                return validate_response(&response);
            }
        }
        Err(invalid_response())
    })
    .await
    .map_err(|_| invalid_response())?
}

/// Connection policy captured from one original service-owned helper generation.
#[derive(Clone)]
pub(super) struct Guard {
    /// Original authority resolves persisted process identity; no replacement PID is accepted.
    pub authority: Arc<dyn EngineAuthority>,
    /// Protected service process record belonging to this kernel alone.
    pub process: ActorId,
}
impl<S> Layer<S> for Guard {
    type Service = Guarded<S>;
    fn layer(&self, inner: S) -> Self::Service {
        Guarded {
            inner,
            guard: self.clone(),
        }
    }
}
/// Existing connector held through its public handshake and original accepted-peer proof.
#[derive(Clone)]
pub(super) struct Guarded<S> {
    inner: S,
    guard: Guard,
}
impl<S, R> Service<R> for Guarded<S>
where
    S: Service<R, Error = Error> + Send,
    S::Future: Send + 'static,
    S::Response: Connection + Send + Unpin + 'static,
    TokioIo<S::Response>: AsyncRead + AsyncWrite + Unpin,
{
    type Response = S::Response;
    type Error = Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Error>> + Send>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Error>> {
        self.inner.poll_ready(cx)
    }
    fn call(&mut self, request: R) -> Self::Future {
        let connection = self.inner.call(request);
        let guard = self.guard.clone();
        Box::pin(async move {
            let connection = connection.await?;
            let mut extra = http::Extensions::new();
            connection.connected().get_extras(&mut extra);
            let info = extra
                .get::<HttpInfo>()
                .ok_or_else(|| std::io::Error::other("missing helper peer"))?;
            if !info.local_addr().is_ipv4()
                || !info.remote_addr().is_ipv4()
                || !info.local_addr().ip().is_loopback()
                || !info.remote_addr().ip().is_loopback()
            {
                return Err(std::io::Error::other("nonlocal helper peer").into());
            }
            let mut stream = TokioIo::new(connection);
            public_handshake(&mut stream).await?;
            guard
                .authority
                .helper_connection(&guard.process, info.local_addr(), info.remote_addr())
                .await
                .map_err(|_| std::io::Error::other("unverified helper peer"))?;
            // Only the fixed public HEAD preceded proof. Hyper receives the identical stream
            // afterward; every reconnect crosses this layer and pool reuse retains this peer.
            Ok(stream.into_inner())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ACCEPTED: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";

    #[tokio::test]
    async fn public_head_retains_exact_stream_and_does_not_consume_later_bytes() {
        let (mut client, mut server) = tokio::io::duplex(MAX_HEALTH_HEADERS);
        let task = tokio::spawn(async move {
            let mut request = vec![0; PUBLIC_HEALTH_REQUEST.len()];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(
                request,
                b"HEAD /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: keep-alive\r\n\r\n"
            );
            server.write_all(ACCEPTED).await.unwrap();
            // A sentinel proves framing reads stop at the HEAD header boundary.
            server.write_all(b"sentinel").await.unwrap();
            let mut protected = [0; 5];
            server.read_exact(&mut protected).await.unwrap();
            assert_eq!(&protected, b"after");
        });
        public_handshake(&mut client).await.unwrap();
        let mut sentinel = [0; 8];
        client.read_exact(&mut sentinel).await.unwrap();
        assert_eq!(&sentinel, b"sentinel");
        client.write_all(b"after").await.unwrap();
        task.await.unwrap();
    }
    #[test]
    fn health_is_not_readiness_or_permission_and_invalid_framing_denies() {
        for response in [
            ACCEPTED,
            b"HTTP/1.1 503 Loading\r\nContent-Length: 2\r\n\r\n",
            b"HTTP/1.0 200 OK\r\nConnection: keep-alive\r\n\r\n",
        ] {
            validate_response(response).unwrap();
        }
        for response in [
            b"not http\r\n\r\n".as_slice(),
            b"HTTP/1.1 101 Upgrade\r\n\r\n",
            b"HTTP/1.1 200\r\n\r\n",
            b"HTTP/1.1 200 bad\0reason\r\n\r\n",
            b"HTTP/1.0 200 OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: invalid\r\n\r\n",
            b"HTTP/1.1 200 OK\r\n invalid: folded\r\n\r\n",
        ] {
            assert!(validate_response(response).is_err(), "{response:?}");
        }
    }
    #[tokio::test]
    async fn oversize_and_incomplete_response_never_retry_the_public_request() {
        for response in [
            vec![b'x'; MAX_HEALTH_HEADERS],
            b"HTTP/1.1 200 OK\r\n".to_vec(),
        ] {
            let (mut client, mut server) = tokio::io::duplex(MAX_HEALTH_HEADERS);
            let task = tokio::spawn(async move {
                let mut request = vec![0; PUBLIC_HEALTH_REQUEST.len()];
                server.read_exact(&mut request).await.unwrap();
                assert_eq!(request, PUBLIC_HEALTH_REQUEST);
                server.write_all(&response).await.unwrap();
                server.shutdown().await.unwrap();
                let mut extra = Vec::new();
                server.read_to_end(&mut extra).await.unwrap();
                assert!(extra.is_empty());
            });
            assert!(public_handshake(&mut client).await.is_err());
            drop(client);
            task.await.unwrap();
        }
    }
    #[tokio::test]
    async fn silent_peer_times_out_without_another_request() {
        let (mut client, mut server) = tokio::io::duplex(MAX_HEALTH_HEADERS);
        let task = tokio::spawn(async move {
            let mut request = vec![0; PUBLIC_HEALTH_REQUEST.len()];
            server.read_exact(&mut request).await.unwrap();
            assert_eq!(request, PUBLIC_HEALTH_REQUEST);
            let mut extra = Vec::new();
            server.read_to_end(&mut extra).await.unwrap();
            assert!(extra.is_empty());
        });
        assert!(public_handshake(&mut client).await.is_err());
        drop(client);
        task.await.unwrap();
    }
}
