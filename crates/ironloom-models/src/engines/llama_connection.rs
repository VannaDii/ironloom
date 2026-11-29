//! Per-original-helper connection gate; no HTTP bytes precede exact connected-peer ownership.
use super::runtime::EngineAuthority;
use hyper_util::client::legacy::connect::{Connection, HttpInfo};
use ironloom_core::ActorId;
use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tower_layer::Layer;
use tower_service::Service;

type Error = Box<dyn std::error::Error + Send + Sync>;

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
/// Existing connector wrapped before Hyper can dispatch any HTTP request bytes.
#[derive(Clone)]
pub(super) struct Guarded<S> {
    inner: S,
    guard: Guard,
}
impl<S, R> Service<R> for Guarded<S>
where
    S: Service<R, Error = Error> + Send,
    S::Future: Send + 'static,
    S::Response: Connection + Send + 'static,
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
            guard
                .authority
                .helper_connection(&guard.process, info.local_addr(), info.remote_addr())
                .await
                .map_err(|_| std::io::Error::other("unverified helper peer"))?;
            // Return this SAME connected stream. Hyper cannot dispatch headers before this future
            // completes, and all reconnects traverse this layer. Pool reuse retains this peer.
            Ok(connection)
        })
    }
}
