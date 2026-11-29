//! Remote adapter composition from the original assignment session and fenced dispatch.
use super::*;
use assignments::stored_run;
use ironloom_config::factory::{ProviderDialect, ProviderEndpoint};
use ironloom_models::{
    factory::InferenceRequest,
    providers::{
        AdapterError, Provider,
        http::{Capabilities, Credentials, Dialect, Endpoint, HttpProvider, Secret},
    },
};
use ironloom_observability::factory::BillingMode;
use ironloom_storage::postgres::dispatch::DispatchLease;

struct AssignmentCredentials {
    backend: Arc<FactoryBackend>,
    session: AuthenticatedSession,
    endpoint: ProviderEndpoint,
    claim: DispatchLease,
}

impl Credentials for AssignmentCredentials {
    fn resolve<'a>(
        &'a self,
        request: &'a InferenceRequest,
    ) -> BoxFuture<'a, Result<Secret, AdapterError>> {
        Box::pin(async move {
            self.backend
                .resolve_provider_credentials(
                    &self.session,
                    &self.endpoint,
                    request,
                    Some(&self.claim),
                )
                .await
                .map_err(|error| match error {
                    ServiceError::Unavailable => AdapterError::Unavailable,
                    _ => AdapterError::Interrupted,
                })
        })
    }
}

impl FactoryBackend {
    pub(super) fn remote_profile_available(
        &self,
        profile: &ModelProfileConfiguration,
        endpoints: &[ProviderEndpoint],
    ) -> bool {
        profile.engine.is_none()
            && profile.credential_id.is_some()
            && matches!(profile.billing, BillingMode::ApiKey | BillingMode::Account)
            && endpoints.iter().any(|endpoint| {
                endpoint.provider == profile.provider
                    && endpoint.billing == profile.billing
                    && matches!(
                        endpoint.dialect,
                        ProviderDialect::Responses
                            | ProviderDialect::Anthropic
                            | ProviderDialect::ChatCompletions
                    )
            })
            && (self.remote_http || self.infrastructure.providers.contains(&profile.provider))
    }

    /// Composes explicit remote adapters for one original assignment claim without endpoint I/O.
    /// Each actual admitted request resolves credentials under the saved creation session and
    /// current profile, endpoint, worker, dispatch and credential authority before sending bytes.
    /// Local engines require their separate reservation/lifetime boundary and are not substituted.
    pub async fn assignment_remote_providers(
        self: &Arc<Self>,
        claim: &DispatchLease,
    ) -> Result<BTreeMap<ActorId, Arc<dyn Provider>>, ServiceError> {
        let run = stored_run(
            self.store
                .get("assignment", &actor(claim.assignment_id.as_str())?)
                .await
                .map_err(database)?
                .ok_or_else(forbidden)?,
            &claim.assignment_id,
        )?;
        if run.project_id != claim.project_id
            || run.owner_node != claim.node_id
            || claim.node_id != self.infrastructure.node_id
        {
            return Err(forbidden());
        }
        self.authenticated(&run.origin_session).await?;
        let (global, local) = self.configuration_records(Some(&run.project_id)).await?;
        let configuration = self
            .effective_configuration(
                &run.operator_id,
                Some(&run.project_id),
                global.as_ref(),
                local.as_ref(),
                None,
            )
            .await?;
        let mut providers: BTreeMap<ActorId, Arc<dyn Provider>> = BTreeMap::new();
        for endpoint in &configuration.endpoints {
            if !configuration.models.iter().any(|profile| {
                profile.provider == endpoint.provider
                    && profile.billing == endpoint.billing
                    && self.remote_profile_available(profile, &configuration.endpoints)
            }) || !matches!(endpoint.billing, BillingMode::ApiKey | BillingMode::Account)
            {
                continue;
            }
            let wire = Endpoint {
                provider: endpoint.provider.clone(),
                base: endpoint
                    .base
                    .parse()
                    .map_err(|_| ServiceError::Unavailable)?,
                dialect: match endpoint.dialect {
                    ProviderDialect::Responses => Dialect::Responses,
                    ProviderDialect::Anthropic => Dialect::Anthropic,
                    ProviderDialect::ChatCompletions => Dialect::ChatCompletions,
                },
                billing: endpoint.billing.clone(),
                capabilities: Capabilities {
                    streaming: endpoint.streaming,
                    tools: endpoint.tools,
                    stream_usage: endpoint.stream_usage,
                    reasoning_efforts: endpoint
                        .reasoning_efforts
                        .iter()
                        .map(|effort| effort.as_str().to_owned())
                        .collect(),
                },
            };
            let credentials = Arc::new(AssignmentCredentials {
                backend: self.clone(),
                session: run.origin_session.clone(),
                endpoint: endpoint.clone(),
                claim: claim.clone(),
            });
            let provider =
                HttpProvider::new(wire, credentials).map_err(|_| ServiceError::Unavailable)?;
            providers.insert(endpoint.provider.clone(), Arc::new(provider));
        }
        Ok(providers)
    }
}
