//! Request-scoped provider credential callbacks with explicit material and billing selection.
use ironloom_config::factory::ProviderEndpoint;
use ironloom_models::{factory::InferenceRequest, providers::AdapterError};
use ironloom_observability::factory::BillingMode;

fn validate_binding(
    endpoint: &ProviderEndpoint,
    request: &InferenceRequest,
) -> Result<(), AdapterError> {
    if !matches!(endpoint.billing, BillingMode::ApiKey | BillingMode::Account)
        || request.selection.billing != endpoint.billing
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

/// Request-scoped resolver bound to the original admitted response and explicit billing.
pub use binding::ProviderCredentials;

#[cfg(test)]
mod tests;
