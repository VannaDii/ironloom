//! Protected enrollment callbacks are available before any native relay enrollment exists.
use crate::backend::FactoryBackend;
use ironloom_core::{BoxFuture, Counter, CredentialId};
use ironloom_native::{
    enrollment::{EnrollmentError, Registration, RegistrationStore},
    relay::RelayError,
    socket::ConnectionAuth,
};
use ironloom_service::factory::NativeEnrollment;
use reqwest::{RequestBuilder, header::HeaderMap};

impl RegistrationStore for FactoryBackend {
    fn account_request(
        &self,
        registration: CredentialId,
        generation: Counter,
        request: RequestBuilder,
        recover: bool,
    ) -> BoxFuture<'_, Result<RequestBuilder, EnrollmentError>> {
        Box::pin(async move {
            self.native_account_request(registration, generation, request, recover)
                .await
        })
    }
    fn control_request(
        &self,
        enrollment: NativeEnrollment,
        request: RequestBuilder,
    ) -> BoxFuture<'_, Result<RequestBuilder, EnrollmentError>> {
        Box::pin(async move { self.native_control_request(enrollment, request).await })
    }
    fn commit(
        &self,
        registration: CredentialId,
        generation: Counter,
        response: Registration,
    ) -> BoxFuture<'_, Result<NativeEnrollment, EnrollmentError>> {
        Box::pin(async move {
            self.native_registration_commit(registration, generation, response)
                .await
        })
    }
}
impl ConnectionAuth for FactoryBackend {
    fn headers(
        &self,
        enrollment: NativeEnrollment,
    ) -> BoxFuture<'_, Result<HeaderMap, RelayError>> {
        Box::pin(async move { self.native_control_headers(enrollment).await })
    }
}
