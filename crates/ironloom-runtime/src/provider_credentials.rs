//! Request-scoped provider credential callbacks; native control accounts never grant inference.
use ironloom_config::factory::ProviderEndpoint;
use ironloom_models::{factory::InferenceRequest, providers::AdapterError};
use ironloom_observability::factory::BillingMode;

fn validate_binding(
    endpoint: &ProviderEndpoint,
    request: &InferenceRequest,
) -> Result<(), AdapterError> {
    if endpoint.billing != BillingMode::ApiKey
        || request.selection.billing != BillingMode::ApiKey
        || request.selection.engine.is_some()
        || request.selection.provider != endpoint.provider
    {
        return Err(AdapterError::Unsupported);
    }
    if request.selection.credential_id.is_none() {
        return Err(AdapterError::Unavailable);
    }
    Ok(())
}
fn same_request(
    captured: &InferenceRequest,
    supplied: &InferenceRequest,
) -> Result<(), AdapterError> {
    if supplied != captured {
        return Err(AdapterError::Interrupted);
    }
    Ok(())
}

mod binding;

/// Request-scoped API-key resolver bound to the original admitted response.
pub use binding::ProviderCredentials;

#[cfg(test)]
mod tests;
