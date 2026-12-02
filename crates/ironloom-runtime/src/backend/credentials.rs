//! Private credential management. Current FGA grants are authoritative; external effects retain exact original deltas.
use super::*;
use ironloom_policy::live::Relationship;

/// Owning current credential metadata record kind.
pub(super) const KIND: &str = CREDENTIAL_RECORD_KIND;
const PAGE: i64 = 100;
const PERMISSIONS: [Permission; 5] = [
    Permission::View,
    Permission::UseCredential,
    Permission::ReplaceCredential,
    Permission::Share,
    Permission::DeleteCredential,
];
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialState {
    credential_id: CredentialId,
    owner: OperatorId,
    label: ActorId,
    material_kind: CredentialMaterialKind,
    revision: Counter,
    deleted: bool,
    // Historical explicit shares support deletion cleanup only; never authority or regrant input.
    grants: BTreeMap<OperatorId, Vec<Permission>>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialGrantIntent {
    resource_kind: String,
    resource_id: CredentialId,
    revision: Counter,
    delta: CredentialGrantDelta,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum CredentialGrantDelta {
    Owner {
        owner: OperatorId,
    },
    Share {
        grantee: OperatorId,
        permissions: Vec<Permission>,
        revoke: bool,
    },
    Delete {
        owner: OperatorId,
        grantees: Vec<OperatorId>,
    },
}
struct AccountRefresh {
    guard: ironloom_storage::postgres::requests::InferenceCredentials,
    state: CredentialState,
    account: credential_material::AccountMaterial,
    session: AuthenticatedSession,
    project: ProjectId,
    conversation: ConversationId,
}
fn stored(record: &Record, id: &CredentialId) -> Result<CredentialState, ServiceError> {
    let state: CredentialState =
        serde_json::from_value(record.body.clone()).map_err(|_| ServiceError::Unavailable)?;
    if &state.credential_id != id
        || state.revision.get() != record.revision
        || state.revision.get() == 0
        || record.project.is_some()
        || record.assignment.is_some()
        || state
            .grants
            .values()
            .flatten()
            .any(|permission| !PERMISSIONS.contains(permission))
    {
        return Err(ServiceError::Unavailable);
    }
    Ok(state)
}
/// Validates owning metadata before using its nonsecret material purpose for readiness.
pub(super) fn material_kind(
    record: &Record,
    id: &CredentialId,
) -> Result<Option<CredentialMaterialKind>, ServiceError> {
    let state = stored(record, id)?;
    Ok((!state.deleted).then_some(state.material_kind))
}
fn reconnect_required() -> ServiceError {
    ServiceError::Validation(validation::ValidationErrors::field(
        "credential_id",
        "completed_login_replacement_required",
    ))
}
fn resource(id: &CredentialId) -> Result<Resource, ServiceError> {
    Resource::new(ResourceData {
        kind: ResourceKind::Credential,
        id: actor(id.as_str())?,
        project_id: None,
    })
    .map_err(ServiceError::Validation)
}
fn relation(permission: &Permission) -> Result<&'static str, ServiceError> {
    match permission {
        Permission::View => Ok("viewer"),
        Permission::UseCredential => Ok("user"),
        Permission::ReplaceCredential => Ok("replacer"),
        Permission::Share => Ok("sharer"),
        Permission::DeleteCredential => Ok("deleter"),
        _ => Err(ServiceError::Unavailable),
    }
}
fn required_operation(operation: &CredentialOperation) -> Permission {
    match operation {
        CredentialOperation::Create => Permission::View,
        CredentialOperation::Replace => Permission::ReplaceCredential,
        CredentialOperation::Share => Permission::Share,
        CredentialOperation::Delete => Permission::DeleteCredential,
    }
}
impl FactoryBackend {
    async fn credential_summary(
        &self,
        operator: &OperatorId,
        state: &CredentialState,
    ) -> Result<Option<CredentialSummary>, ServiceError> {
        if state.deleted {
            return Ok(None);
        }
        let mut permissions = Vec::new();
        for permission in PERMISSIONS {
            match self
                .require(
                    operator,
                    resource(&state.credential_id)?,
                    permission.clone(),
                )
                .await
            {
                Ok(()) => permissions.push(permission),
                Err(
                    ServiceError::Authentication(AuthenticationError::Forbidden)
                    | ServiceError::ApprovalRequired,
                ) => {}
                Err(error) => return Err(error),
            }
        }
        if permissions.is_empty() {
            return Ok(None);
        }
        CredentialSummary::new(CredentialSummaryData {
            credential_id: state.credential_id.clone(),
            owner: state.owner.clone(),
            label: state.label.clone(),
            material_kind: state.material_kind,
            revision: state.revision,
            permissions,
        })
        .map(Some)
        .map_err(ServiceError::Validation)
    }
    /// Resolves the selected current secret under live use authority and matching metadata revision.
    pub(super) async fn credential_material(
        &self,
        operator: &OperatorId,
        credential: &CredentialId,
    ) -> Result<(Counter, Vec<u8>), ServiceError> {
        self.require(operator, resource(credential)?, Permission::UseCredential)
            .await?;
        let record = self
            .store
            .get(KIND, &actor(credential.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let state = stored(&record, credential)?;
        if state.deleted {
            return Err(forbidden());
        }
        let protected = self
            .store
            .credential_ciphertext(credential)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if protected.owner != state.owner || protected.revision != state.revision.get() {
            return Err(ServiceError::Conflict);
        }
        self.require(operator, resource(credential)?, Permission::UseCredential)
            .await?;
        let secret = self
            .authentication
            .open_credential(&state.owner, credential, &protected.ciphertext)
            .map_err(ServiceError::Authentication)?;
        Ok((
            state.revision,
            credential_material::Material::token_bytes(&secret, state.material_kind)?,
        ))
    }
    /// Resolves exact current publication material on its owning locked connection, without refresh.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) async fn publication_credential_material(
        &self,
        batch: &mut Batch,
        operator: &OperatorId,
        credential: &CredentialId,
    ) -> Result<(Counter, Vec<u8>), ServiceError> {
        batch
            .lock_publication_credential(credential)
            .await
            .map_err(database)?;
        self.require(operator, resource(credential)?, Permission::UseCredential)
            .await?;
        let record = batch
            .get(KIND, &actor(credential.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let state = stored(&record, credential)?;
        let protected = batch
            .publication_credential(credential)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if state.deleted
            || protected.owner != state.owner
            || protected.revision != state.revision.get()
        {
            return Err(ServiceError::Conflict);
        }
        let secret = self
            .authentication
            .open_credential(&state.owner, credential, &protected.ciphertext)
            .map_err(ServiceError::Authentication)?;
        self.require(operator, resource(credential)?, Permission::UseCredential)
            .await?;
        Ok((
            state.revision,
            credential_material::Material::token_bytes(&secret, state.material_kind)?,
        ))
    }

    /// Resolves typed inference material under the existing execution and credential locks.
    pub(super) async fn inference_credential_material(
        &self,
        mut guard: ironloom_storage::postgres::requests::InferenceCredentials,
        session: &AuthenticatedSession,
        credential: &CredentialId,
        billing: ironloom_observability::factory::BillingMode,
        project: &ProjectId,
        conversation: &ConversationId,
    ) -> Result<ironloom_models::providers::http::Secret, ServiceError> {
        use credential_material::Material;
        use ironloom_models::providers::http::Secret;
        use ironloom_observability::factory::BillingMode;
        guard.lock_credential(credential).await.map_err(database)?;
        self.require(
            &session.operator_id,
            resource(credential)?,
            Permission::UseCredential,
        )
        .await?;
        let record = guard
            .get(KIND, &actor(credential.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        let state = stored(&record, credential)?;
        if state.deleted {
            return Err(forbidden());
        }
        let protected = guard
            .credential_ciphertext(credential)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if protected.owner != state.owner || protected.revision != state.revision.get() {
            return Err(ServiceError::Conflict);
        }
        let bytes = self
            .authentication
            .open_credential(&state.owner, credential, &protected.ciphertext)
            .map_err(ServiceError::Authentication)?;
        let material: Material =
            serde_json::from_slice(&bytes).map_err(|_| ServiceError::Unavailable)?;
        if material.kind() != state.material_kind {
            return Err(ServiceError::Conflict);
        }
        self.require(
            &session.operator_id,
            resource(credential)?,
            Permission::UseCredential,
        )
        .await?;
        guard.require_active().await.map_err(database)?;
        match (billing, material) {
            (BillingMode::ApiKey, Material::Token { value }) => {
                guard.commit().await.map_err(database)?;
                Secret::new(value.expose().to_owned()).map_err(|_| ServiceError::Unavailable)
            }
            (BillingMode::Account, Material::ChatgptOauth { account }) => {
                account.validate()?;
                if account.refresh_pending {
                    return Err(reconnect_required());
                }
                let now = guard.database_time_ms().await.map_err(database)?;
                if !account.refresh_due(now) {
                    guard.commit().await.map_err(database)?;
                    return Secret::account(
                        account.access_token.expose().to_owned(),
                        account.account_id.as_str().to_owned(),
                    )
                    .map_err(|_| ServiceError::Unavailable);
                }
                // Once rotation starts, caller loss must not discard a potentially rotated token.
                let backend = self.clone();
                let session = session.clone();
                let project = project.clone();
                let conversation = conversation.clone();
                tokio::spawn(async move {
                    backend
                        .refresh_inference_account(
                            AccountRefresh {
                                guard,
                                state,
                                account,
                                session,
                                project,
                                conversation,
                            },
                            credential_material::REFRESH_URL,
                        )
                        .await
                })
                .await
                .map_err(|_| ServiceError::Unavailable)?
            }
            _ => Err(forbidden()),
        }
    }
    async fn save_account_material(
        &self,
        guard: &mut ironloom_storage::postgres::requests::InferenceCredentials,
        state: &mut CredentialState,
        account: &credential_material::AccountMaterial,
    ) -> Result<(), ServiceError> {
        let previous = state.revision.get();
        state.revision = Counter::new(previous.checked_add(1).ok_or(ServiceError::Unavailable)?);
        let secret = credential_material::Material::ChatgptOauth {
            account: account.clone(),
        }
        .protected_input()?;
        let protected = self
            .authentication
            .protect_credential(&state.owner, &state.credential_id, &secret)
            .map_err(ServiceError::Authentication)?;
        guard
            .rotate_credential(
                &state.credential_id,
                &state.owner,
                previous,
                &protected,
                &value(state)?,
            )
            .await
            .map_err(database)
    }
    async fn refresh_inference_account(
        &self,
        job: AccountRefresh,
        endpoint: &str,
    ) -> Result<ironloom_models::providers::http::Secret, ServiceError> {
        let AccountRefresh {
            mut guard,
            mut state,
            mut account,
            session,
            project,
            conversation,
        } = job;
        let global_key = configuration_key(None)?;
        let local_key = configuration_key(Some(&project))?;
        let mut configuration = Vec::new();
        for key in [&global_key, &local_key] {
            configuration.push(
                guard
                    .get(CONFIGURATION_KIND, key)
                    .await
                    .map_err(database)?
                    .map(|r| (r.revision, r.body)),
            );
        }
        let inference = guard.record().inference.clone();
        let worker = guard.record().worker.clone();
        let assignment = guard.record().assignment.clone();
        // Commit intent before the external mutation. A crash/lost response leaves correction required.
        account.refresh_pending = true;
        self.save_account_material(&mut guard, &mut state, &account)
            .await?;
        guard.commit().await.map_err(database)?;
        // Refresh owns only the credential. Heartbeats and explicit controls stay live during HTTP.
        let mut rotation = self
            .store
            .credential_rotation(
                &session.operator_id,
                &state.credential_id,
                state.revision.get(),
            )
            .await
            .map_err(database)?;
        let current = stored(rotation.record(), &state.credential_id)?;
        if current.deleted
            || current.owner != state.owner
            || current.material_kind != CredentialMaterialKind::ChatgptOauth
        {
            return Err(ServiceError::Conflict);
        }
        let now = rotation.database_time_ms().await.map_err(database)?;
        let refreshed = account.refresh_at(now, endpoint).await?;
        let previous = state.revision.get();
        state.revision = Counter::new(previous.checked_add(1).ok_or(ServiceError::Unavailable)?);
        let protected = self
            .authentication
            .protect_credential(
                &state.owner,
                &state.credential_id,
                &credential_material::Material::ChatgptOauth {
                    account: refreshed.clone(),
                }
                .protected_input()?,
            )
            .map_err(ServiceError::Authentication)?;
        rotation
            .rotate(&state.owner, previous, &protected, &value(&state)?)
            .await
            .map_err(database)?;
        // Observations remain durable even if cancellation/grants/lease changed during HTTP.
        rotation.commit().await.map_err(database)?;
        let mut guard = self
            .store
            .inference_credentials(
                &session.operator_id,
                &session.session_id,
                &inference,
                &conversation,
            )
            .await
            .map_err(database)?;
        guard
            .lock_credential(&state.credential_id)
            .await
            .map_err(database)?;
        let current = guard
            .get(KIND, &actor(state.credential_id.as_str())?)
            .await
            .map_err(database)?
            .ok_or_else(forbidden)?;
        if stored(&current, &state.credential_id)?.revision != state.revision {
            return Err(ServiceError::Conflict);
        }
        for (key, expected) in [&global_key, &local_key].into_iter().zip(configuration) {
            if guard
                .get(CONFIGURATION_KIND, key)
                .await
                .map_err(database)?
                .map(|r| (r.revision, r.body))
                != expected
            {
                return Err(ServiceError::Conflict);
            }
        }
        let admitted = async {
            guard.require_active().await.map_err(database)?;
            self.require(
                &session.operator_id,
                resource(&state.credential_id)?,
                Permission::UseCredential,
            )
            .await?;
            self.require(
                &session.operator_id,
                Resource::new(ResourceData {
                    kind: ResourceKind::Assignment,
                    id: actor(assignment.as_str())?,
                    project_id: Some(project.clone()),
                })
                .map_err(ServiceError::Validation)?,
                Permission::Operate,
            )
            .await?;
            self.require_worker(&session.operator_id, &worker, &assignment, &project)
                .await?;
            if refreshed.expires_at_ms.get() <= guard.database_time_ms().await.map_err(database)? {
                return Err(reconnect_required());
            }
            // Grant checks may outlast the captured session or dispatch lease. Recheck the
            // owning current database state after every external await, before releasing material.
            guard.require_active().await.map_err(database)?;
            Ok(())
        }
        .await;
        guard.commit().await.map_err(database)?;
        admitted?;
        ironloom_models::providers::http::Secret::account(
            refreshed.access_token.expose().to_owned(),
            refreshed.account_id.as_str().to_owned(),
        )
        .map_err(|_| ServiceError::Unavailable)
    }
    /// Lists only current opaque metadata available through present credential-operation grants.
    pub async fn credentials(
        &self,
        session: AuthenticatedSession,
    ) -> Result<Vec<CredentialSummary>, ServiceError> {
        self.authenticated(&session).await?;
        let mut after = None;
        let mut summaries = Vec::new();
        loop {
            let rows = self
                .store
                .list(KIND, None, after.as_ref(), PAGE)
                .await
                .map_err(database)?;
            let exhausted = rows.len() < PAGE as usize;
            for (id, record) in rows {
                after = Some(id.clone());
                let id = CredentialId::new(id.as_str()).map_err(|_| ServiceError::Unavailable)?;
                let state = stored(&record, &id)?;
                if let Some(summary) = self
                    .credential_summary(&session.operator_id, &state)
                    .await?
                {
                    summaries.push(summary);
                }
            }
            if exhausted {
                return Ok(summaries);
            }
        }
    }
    /// Applies existing distinct credential permissions, protected writes and durable recovery intents.
    pub async fn credential(
        &self,
        session: AuthenticatedSession,
        request: CredentialCommand,
    ) -> Result<Option<CredentialSummary>, ServiceError> {
        self.authenticated(&session).await?;
        let id = request.credential_id.clone().unwrap_or(
            CredentialId::new(uuid::Uuid::new_v4().to_string())
                .map_err(|_| ServiceError::Unavailable)?,
        );
        let scope = if request.operation == CredentialOperation::Create {
            actor(&format!(
                "credential:create:{}",
                session.operator_id.as_str()
            ))?
        } else {
            actor(&format!("credential:{}", id.as_str()))?
        };
        let operation = self
            .store
            .begin(
                &session.operator_id,
                &request.command_id,
                &value(&request)?,
                &scope,
            )
            .await
            .map_err(database)?;
        let key = actor(id.as_str())?;
        let state = match operation {
            Operation::Replay(outcome) => {
                // The retained outcome contains an opaque identity only; current metadata/grants govern replay.
                let id: CredentialId = serde_json::from_value(
                    outcome
                        .get("credential_id")
                        .cloned()
                        .ok_or(ServiceError::Unavailable)?,
                )
                .map_err(|_| ServiceError::Unavailable)?;
                let intent: Option<ActorId> = serde_json::from_value(
                    outcome
                        .get("grant_intent")
                        .cloned()
                        .ok_or(ServiceError::Unavailable)?,
                )
                .map_err(|_| ServiceError::Unavailable)?;
                if let Some(intent) = intent {
                    self.synchronize_credential(&id, &intent).await?;
                }
                let record = self
                    .store
                    .get(KIND, &actor(id.as_str())?)
                    .await
                    .map_err(database)?
                    .ok_or_else(forbidden)?;
                let state = stored(&record, &id)?;
                self.authenticated(&session).await?;
                if state.deleted
                    && (state.owner == session.operator_id
                        || request.operation == CredentialOperation::Delete)
                {
                    return Ok(None);
                }
                self.require(
                    &session.operator_id,
                    resource(&id)?,
                    required_operation(&request.operation),
                )
                .await?;
                return self.credential_summary(&session.operator_id, &state).await;
            }
            Operation::Write(mut batch) => {
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(ServiceError::Authentication(
                        AuthenticationError::Unauthenticated,
                    ));
                }
                if matches!(
                    request.operation,
                    CredentialOperation::Share | CredentialOperation::Delete
                ) {
                    batch
                        .require_no_pending_grants(KIND, &key)
                        .await
                        .map_err(database)?;
                }
                let prior = batch.get(KIND, &key).await.map_err(database)?;
                let mut state = if request.operation == CredentialOperation::Create {
                    if prior.is_some() {
                        return Err(ServiceError::Conflict);
                    }
                    CredentialState {
                        credential_id: id.clone(),
                        owner: session.operator_id.clone(),
                        label: request.label.clone().ok_or(ServiceError::Conflict)?,
                        material_kind: request
                            .secret
                            .as_ref()
                            .ok_or(ServiceError::Conflict)?
                            .kind(),
                        revision: Counter::new(1),
                        deleted: false,
                        grants: BTreeMap::new(),
                    }
                } else {
                    let mut state = stored(&prior.clone().ok_or_else(forbidden)?, &id)?;
                    if state.deleted {
                        return Err(forbidden());
                    }
                    self.require(
                        &session.operator_id,
                        resource(&id)?,
                        required_operation(&request.operation),
                    )
                    .await?;
                    if state.revision != request.expected_revision {
                        return Err(ServiceError::Conflict);
                    }
                    state.revision = Counter::new(
                        state
                            .revision
                            .get()
                            .checked_add(1)
                            .ok_or(ServiceError::Conflict)?,
                    );
                    state
                };
                match request.operation {
                    CredentialOperation::Create | CredentialOperation::Replace => {
                        if let Some(label) = &request.label {
                            state.label = label.clone();
                        }
                        let material = credential_material::Material::from_input(
                            request.secret.as_ref().ok_or(ServiceError::Conflict)?,
                        )?;
                        state.material_kind = material.kind();
                        let protected = self
                            .authentication
                            .protect_credential(&state.owner, &id, &material.protected_input()?)
                            .map_err(ServiceError::Authentication)?;
                        batch
                            .write_credential(
                                &id,
                                &state.owner,
                                prior.as_ref().map(|record| record.revision),
                                &protected,
                            )
                            .await
                            .map_err(database)?;
                    }
                    CredentialOperation::Share => {
                        let grantee = request.grantee.as_ref().ok_or(ServiceError::Conflict)?;
                        if grantee == &state.owner {
                            return Err(ServiceError::Validation(
                                ironloom_core::validation::ValidationErrors::field(
                                    "grantee",
                                    "owner_grants_immutable",
                                ),
                            ));
                        }
                        if !batch.operator_exists(grantee).await.map_err(database)? {
                            return Err(forbidden());
                        }
                        let permissions = state.grants.entry(grantee.clone()).or_default();
                        for permission in &request.permissions {
                            if request.revoke {
                                permissions.retain(|current| current != permission);
                            } else if !permissions.contains(permission) {
                                permissions.push(permission.clone());
                            }
                        }
                        batch
                            .advance_credential(&id, request.expected_revision.get())
                            .await
                            .map_err(database)?;
                    }
                    CredentialOperation::Delete => {
                        state.deleted = true;
                        batch
                            .delete_credential(&id, request.expected_revision.get())
                            .await
                            .map_err(database)?;
                    }
                }
                if let Some(prior) = prior {
                    batch
                        .put(
                            KIND,
                            &key,
                            None,
                            None,
                            Some(prior.revision),
                            &value(&state)?,
                        )
                        .await
                        .map_err(database)?;
                } else {
                    batch
                        .insert_record(
                            KIND,
                            &key,
                            None,
                            None,
                            state.revision.get(),
                            &value(&state)?,
                        )
                        .await
                        .map_err(database)?;
                }
                let delta = match request.operation {
                    CredentialOperation::Create => Some(CredentialGrantDelta::Owner {
                        owner: state.owner.clone(),
                    }),
                    CredentialOperation::Replace => None,
                    CredentialOperation::Share => Some(CredentialGrantDelta::Share {
                        grantee: request.grantee.clone().ok_or(ServiceError::Conflict)?,
                        permissions: request.permissions.clone(),
                        revoke: request.revoke,
                    }),
                    CredentialOperation::Delete => Some(CredentialGrantDelta::Delete {
                        owner: state.owner.clone(),
                        grantees: state.grants.keys().cloned().collect(),
                    }),
                };
                let mut changes = vec![ChangeInput {
                    scope: self.configuration_change_scope(None)?,
                    change: Change::StateChanged {},
                }];
                let grant_intent = if let Some(delta) = delta {
                    let operation = actor(&format!(
                        "credential:{}:{}",
                        id.as_str(),
                        state.revision.get()
                    ))?;
                    changes.extend(
                        batch
                            .grant_intent(
                                &operation,
                                &value(&CredentialGrantIntent {
                                    resource_kind: KIND.into(),
                                    resource_id: id.clone(),
                                    revision: state.revision,
                                    delta,
                                })?,
                            )
                            .await
                            .map_err(database)?,
                    );
                    Some(operation)
                } else {
                    None
                };
                batch.audit(None,"credential.changed",&serde_json::json!({"credential_id":id,"revision":state.revision,"operation":request.operation,"grantee":request.grantee,"permissions":request.permissions,"revoke":request.revoke})).await.map_err(database)?;
                batch.append_changes(&changes).await.map_err(database)?;
                if request.operation != CredentialOperation::Create {
                    self.require(
                        &session.operator_id,
                        resource(&id)?,
                        required_operation(&request.operation),
                    )
                    .await?;
                }
                if !batch
                    .session_active(&session.session_id)
                    .await
                    .map_err(database)?
                {
                    return Err(ServiceError::Authentication(
                        AuthenticationError::Unauthenticated,
                    ));
                }
                (*batch)
                    .commit(&serde_json::json!({"credential_id":id,"grant_intent":grant_intent}))
                    .await
                    .map_err(database)?;
                state
            }
        };
        if request.operation != CredentialOperation::Replace {
            self.synchronize_credential(
                &id,
                &actor(&format!(
                    "credential:{}:{}",
                    id.as_str(),
                    state.revision.get()
                ))?,
            )
            .await?;
        }
        self.credential_summary(&session.operator_id, &state).await
    }
    /// Applies only one original prepared delta; a confirmed receipt is a no-write replay.
    /// An admitted effect with no receipt is uncertain, regardless of current tuple equality.
    pub(super) async fn synchronize_credential(
        &self,
        id: &CredentialId,
        operation: &ActorId,
    ) -> Result<(), ServiceError> {
        use ironloom_storage::postgres::GrantDisposition;
        let mut guard = self
            .store
            .resource_grants(KIND, &actor(id.as_str())?)
            .await
            .map_err(database)?;
        let state = stored(guard.current().ok_or_else(forbidden)?, id)?;
        let saved = guard
            .intent(operation)
            .await
            .map_err(database)?
            .ok_or(ServiceError::Unavailable)?;
        let intent: CredentialGrantIntent =
            serde_json::from_value(saved.body).map_err(|_| ServiceError::Unavailable)?;
        if intent.resource_kind != KIND
            || intent.resource_id != *id
            || intent.revision.get() == 0
            || intent.revision > state.revision
            || operation.as_str() != format!("credential:{}:{}", id.as_str(), intent.revision.get())
        {
            return Err(ServiceError::Unavailable);
        }
        match saved.disposition {
            GrantDisposition::Applied => return Ok(()),
            GrantDisposition::Admitted => return Err(ServiceError::Unavailable),
            GrantDisposition::Prepared => {}
        }
        let object = format!("credential:{}", id.as_str());
        let tuple = |operator: &OperatorId, relation: &str| {
            Relationship::new(
                format!("operator:{}", operator.as_str()),
                relation,
                object.clone(),
            )
            .map_err(|_| ServiceError::Unavailable)
        };
        let (mut writes, mut deletes) = (Vec::new(), Vec::new());
        match intent.delta {
            CredentialGrantDelta::Owner { owner } => {
                if owner != state.owner || state.deleted {
                    return Err(ServiceError::Unavailable);
                }
                writes.push(tuple(&owner, "owner")?);
            }
            CredentialGrantDelta::Share {
                grantee,
                permissions,
                revoke,
            } => {
                if grantee == state.owner
                    || state.deleted
                    || permissions.is_empty()
                    || permissions
                        .iter()
                        .any(|permission| !PERMISSIONS.contains(permission))
                {
                    return Err(ServiceError::Unavailable);
                }
                for permission in permissions {
                    let tuple = tuple(&grantee, relation(&permission)?)?;
                    if revoke {
                        deletes.push(tuple);
                    } else {
                        writes.push(tuple);
                    }
                }
            }
            CredentialGrantDelta::Delete { owner, grantees } => {
                if owner != state.owner || !state.deleted {
                    return Err(ServiceError::Unavailable);
                }
                deletes.push(tuple(&owner, "owner")?);
                for grantee in grantees {
                    for permission in PERMISSIONS {
                        deletes.push(tuple(&grantee, relation(&permission)?)?);
                    }
                }
            }
        }
        // Admission commits on the owning connection before transport; pending original intent
        // excludes conflicting mutations even after this resource lock is released.
        // Its uncertainty can never be interpreted as permission to send the same effect again.
        guard.prepare_admission(operation).await.map_err(database)?;
        if *self.reader_shutdown.borrow() {
            return Err(ServiceError::Unavailable);
        }
        guard.commit_admission().await.map_err(database)?;
        const GRANT_BATCH: usize = 100;
        for chunk in deletes.chunks(GRANT_BATCH) {
            self.authority
                .write(vec![], chunk.to_vec())
                .await
                .map_err(|_| ServiceError::Unavailable)?;
        }
        for chunk in writes.chunks(GRANT_BATCH) {
            self.authority
                .write(chunk.to_vec(), vec![])
                .await
                .map_err(|_| ServiceError::Unavailable)?;
        }
        self.store
            .resource_grants(KIND, &actor(id.as_str())?)
            .await
            .map_err(database)?
            .complete_intent(operation)
            .await
            .map_err(database)
    }
}

#[cfg(test)]
mod refresh_tests;
