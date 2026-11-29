//! Current human/source-account binding shared by metadata and owned download composition.
use super::*;
use ironloom_config::factory::SourceAccountAccess;
use ironloom_models::{
    providers::AdapterError,
    sources::hubs::{Hub, SourceCredentials},
};
use sha2::{Digest, Sha256};

/// Nonsecret source binding; the resolver retains the original authorized human/session scope.
pub struct SourceAccessBinding {
    /// Exactly registered source transport; no arbitrary authenticated destination.
    pub hub: Hub,
    /// Current session/project/configuration/credential revision namespace.
    pub binding: ActorId,
    /// Live resolver; configured credential failures never become anonymous access.
    pub credentials: Arc<dyn SourceCredentials>,
}
struct BoundSourceCredentials {
    backend: FactoryBackend,
    session: AuthenticatedSession,
    project: Option<ProjectId>,
    host: ActorId,
    binding: ActorId,
}
impl FactoryBackend {
    /// Resolves only explicit current source access, with no discovery or transfer side effects.
    pub async fn source_access(
        &self,
        session: &AuthenticatedSession,
        project: Option<&ProjectId>,
        host: &ActorId,
    ) -> Result<SourceAccessBinding, ServiceError> {
        let (hub, binding, _) = self.source_material(session, project, host).await?;
        Ok(SourceAccessBinding {
            hub,
            binding: binding.clone(),
            credentials: Arc::new(BoundSourceCredentials {
                backend: self.clone(),
                session: session.clone(),
                project: project.cloned(),
                host: host.clone(),
                binding,
            }),
        })
    }
    async fn source_material(
        &self,
        session: &AuthenticatedSession,
        project: Option<&ProjectId>,
        host: &ActorId,
    ) -> Result<(Hub, ActorId, Option<Vec<u8>>), ServiceError> {
        let configuration = self
            .configuration(session.clone(), project.cloned())
            .await?;
        let hub = match host.as_str() {
            "huggingface" => Hub::HuggingFace,
            "modelscope" => Hub::ModelScope,
            "kaggle" => Hub::Kaggle,
            _ => {
                return Err(ServiceError::Validation(
                    validation::ValidationErrors::field("host", "registered_source_required"),
                ));
            }
        };
        let account = configuration
            .source_accounts
            .iter()
            .find(|account| &account.host == host)
            .ok_or_else(forbidden)?;
        let (revision, material) = match &account.access {
            SourceAccountAccess::Anonymous => (None, None),
            SourceAccountAccess::Credential(credential) => {
                let (revision, secret) = self
                    .credential_material(&session.operator_id, credential)
                    .await?;
                (Some(revision), Some(secret))
            }
        };
        let namespace = serde_json::to_vec(&(
            &session.operator_id,
            &session.session_id,
            project,
            host,
            &account.access,
            revision,
            configuration.revision,
        ))
        .map_err(|_| ServiceError::Unavailable)?;
        let binding = actor(&hex::encode(Sha256::digest(namespace)))?;
        Ok((hub, binding, material))
    }
}
impl SourceCredentials for BoundSourceCredentials {
    fn account(&self) -> ActorId {
        self.binding.clone()
    }
    fn authorize(
        &self,
        hub: Hub,
        request: reqwest::RequestBuilder,
    ) -> BoxFuture<'_, Result<reqwest::RequestBuilder, AdapterError>> {
        Box::pin(async move {
            if hub.id() != self.host.as_str() {
                return Err(AdapterError::Unsupported);
            }
            let (_, binding, secret) = self
                .backend
                .source_material(&self.session, self.project.as_ref(), &self.host)
                .await
                .map_err(|_| AdapterError::Unavailable)?;
            if binding != self.binding {
                return Err(AdapterError::Interrupted);
            }
            let (client, built) = request.build_split();
            let built = built.map_err(|_| AdapterError::Unavailable)?;
            if built.headers().contains_key(reqwest::header::AUTHORIZATION)
                || !built.url().username().is_empty()
                || built.url().password().is_some()
            {
                return Err(AdapterError::Unsupported);
            }
            let expected = match hub {
                Hub::HuggingFace => "huggingface.co",
                Hub::ModelScope => "modelscope.cn",
                Hub::Kaggle => "api.kaggle.com",
            };
            if built.url().scheme() != "https"
                || built.url().host_str() != Some(expected)
                || built.url().port_or_known_default() != Some(443)
            {
                return Err(AdapterError::Unsupported);
            }
            let mut request = reqwest::RequestBuilder::from_parts(client, built);
            if let Some(secret) = secret {
                let secret = std::str::from_utf8(&secret).map_err(|_| AdapterError::Unavailable)?;
                request = request.bearer_auth(secret);
            }
            Ok(request)
        })
    }
}
