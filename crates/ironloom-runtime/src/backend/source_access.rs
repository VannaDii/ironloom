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
        // Source-account resolution can run inside an owning resource transaction. It needs
        // current authorized policy, not the manual Devices view's second catalog transaction.
        self.authenticated(session).await?;
        self.require(
            &session.operator_id,
            self.resource(project).await?,
            Permission::View,
        )
        .await?;
        let (global, local) = self.configuration_records(project).await?;
        let configuration = self
            .effective_configuration(
                &session.operator_id,
                project,
                global.as_ref(),
                local.as_ref(),
                None,
            )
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
            if !official_target(hub, &built) {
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

fn official_target(hub: Hub, request: &reqwest::Request) -> bool {
    let url = request.url();
    if url.scheme() != "https" || url.port_or_known_default() != Some(443) {
        return false;
    }
    match (hub, url.host_str()) {
        (Hub::HuggingFace, Some("huggingface.co"))
        | (Hub::ModelScope, Some("modelscope.cn"))
        | (Hub::Kaggle, Some("api.kaggle.com")) => true,
        (Hub::Kaggle, Some("www.kaggle.com")) if request.method() == reqwest::Method::GET => {
            let parts = url
                .path()
                .trim_start_matches('/')
                .split('/')
                .collect::<Vec<_>>();
            let [
                "api",
                "v1",
                "models",
                publisher,
                model,
                framework,
                variation,
                version,
                "download",
            ] = parts.as_slice()
            else {
                return false;
            };
            [publisher, model, framework, variation].iter().all(|part| {
                !part.is_empty()
                    && **part != "."
                    && **part != ".."
                    && part
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            }) && version.parse::<u64>().is_ok_and(|value| value > 0)
                && url.query().is_none()
                && url.fragment().is_none()
        }
        _ => false,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn kaggle_canonical_archive_destination_does_not_authorize_other_account_routes() {
        let client = reqwest::Client::new();
        let allowed =
            "https://www.kaggle.com/api/v1/models/owner/model/framework/variation/3/download";
        assert!(official_target(
            Hub::Kaggle,
            &client.get(allowed).build().unwrap()
        ));
        assert!(!official_target(
            Hub::Kaggle,
            &client.post(allowed).build().unwrap()
        ));
        for denied in [
            "https://www.kaggle.com/account/login",
            "https://www.kaggle.com/api/v1/models/owner/model/framework/variation/0/download",
            "https://www.kaggle.com/api/v1/models/owner/model/framework/variation/3/download?other=account",
            "https://www.kaggle.com/api/v1/models/owner/model/framework/variation/3/download/extra",
            "https://www.kaggle.com:444/api/v1/models/owner/model/framework/variation/3/download",
            "https://www.kaggle.com/api/v1/models/owner/model/framework/variation/3/download#other",
        ] {
            assert!(
                !official_target(Hub::Kaggle, &client.get(denied).build().unwrap()),
                "{denied}"
            );
        }
    }
}
