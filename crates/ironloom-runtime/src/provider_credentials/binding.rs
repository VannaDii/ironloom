//! Secret resolution delegated to the owning service for one captured request and endpoint.
use super::*;
use crate::backend::FactoryBackend;
use ironloom_core::BoxFuture;
use ironloom_models::providers::http::{Credentials, Secret};
use ironloom_service::factory::{AuthenticatedSession, ServiceError};
use std::sync::Arc;

/// Explicit remote credential callback bound to one persisted response, session and endpoint.
/// A callback is not reusable across later role requests; construction performs no provider I/O.
pub struct ProviderCredentials {
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    endpoint: ProviderEndpoint,
    request: InferenceRequest,
}
impl ProviderCredentials {
    /// Captures trusted composition inputs. The backend rechecks the exact persisted request,
    /// assignment/worker/node/fence, current profile/endpoint and credential-use grant on every call.
    /// The validated endpoint retains Account URL/protocol/streaming restrictions. The backend
    /// must resolve only the matching protected material kind; native control is never a substitute.
    pub fn new(
        backend: Arc<FactoryBackend>,
        session: AuthenticatedSession,
        endpoint: ProviderEndpoint,
        request: InferenceRequest,
    ) -> Result<Self, AdapterError> {
        validate_binding(&endpoint, &request)?;
        Ok(Self {
            backend,
            session,
            endpoint,
            request,
        })
    }
}
impl Credentials for ProviderCredentials {
    fn resolve<'a>(
        &'a self,
        request: &'a InferenceRequest,
    ) -> BoxFuture<'a, Result<Secret, AdapterError>> {
        Box::pin(async move {
            same_request(&self.request, request)?;
            self.backend
                .provider_credentials(&self.session, &self.endpoint, &self.request)
                .await
                .map_err(service)
        })
    }
}
fn service(error: ServiceError) -> AdapterError {
    match error {
        ServiceError::Unavailable => AdapterError::Unavailable,
        _ => AdapterError::Interrupted,
    }
}
