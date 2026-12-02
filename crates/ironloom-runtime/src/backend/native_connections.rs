//! Native control registration is private, generation-bound, and separate from inference credentials.
use super::*;
use ironloom_core::validation::ValidationErrors;
use ironloom_native::{
    enrollment::{EnrollmentError, Registration},
    relay::RelayError,
};
use ironloom_storage::postgres::native::{NativeTransaction, scope};
use native_support::{NATIVE_CONNECTION_KIND, NativeConnectionRecord};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const PRIVATE_KIND: &str = "native_private";
const REGISTRATION_KIND: &str = "native_registration";
const ACCOUNT_ISSUER: &str = "https://auth.openai.com";
const ACCOUNT_REFRESH: &str = "https://auth.openai.com/oauth/token";
const CONTROL_BASE: &str = "https://chatgpt.com/backend-api/wham/remote/control/server";
const MAX_REFRESH_BYTES: usize = 64 * 1024;
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[derive(Clone, Serialize, Deserialize)]
struct Account {
    access_token: String,
    refresh_token: String,
    id_token: String,
    account_id: ActorId,
    client_id: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Control {
    token: String,
    expires_at_ms: Counter,
}
#[derive(Serialize, Deserialize)]
struct Material {
    account: Account,
    control: Option<Control>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Protected {
    ciphertext: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistrationOwner {
    operator_id: OperatorId,
    node_id: NodeId,
    admission: EnrollmentAdmission,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum EnrollmentAdmission {
    Prepared,
    Admitted {
        generation: Counter,
    },
    Confirmed {
        generation: Counter,
        server: ServerId,
        environment: EnvironmentId,
    },
}
fn invalid() -> ServiceError {
    ServiceError::Validation(ValidationErrors::field(
        "protected_registration",
        "current_account_registration_required",
    ))
}
fn account_import(secret: &SecretInput) -> Result<Account, ServiceError> {
    let value: Value = serde_json::from_str(secret.expose()).map_err(|_| invalid())?;
    if value["auth_mode"] != "chatgpt"
        || !value["OPENAI_API_KEY"].is_null()
        || !value["agent_identity"].is_null()
        || !value["personal_access_token"].is_null()
    {
        return Err(invalid());
    }
    let tokens = &value["tokens"];
    let provenance = &tokens["oauth_provenance"];
    if provenance["issuer"] != ACCOUNT_ISSUER {
        return Err(invalid());
    }
    fn text(value: &Value) -> Result<String, ServiceError> {
        value
            .as_str()
            .filter(|v| !v.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(invalid)
    }
    let account = Account {
        access_token: text(&tokens["access_token"])?,
        refresh_token: text(&tokens["refresh_token"])?,
        id_token: text(&tokens["id_token"])?,
        account_id: ActorId::new(text(&tokens["account_id"])?).map_err(|_| invalid())?,
        client_id: text(&provenance["client_id"])?,
    };
    header(&account.access_token).map_err(|_| invalid())?;
    HeaderValue::from_str(account.account_id.as_str()).map_err(|_| invalid())?;
    Ok(account)
}
fn target() -> Result<RelayTarget, ServiceError> {
    RelayTarget::new(RelayTargetData {
        websocket_url: CONTROL_BASE.replacen("https://", "wss://", 1),
        enroll_url: format!("{CONTROL_BASE}/enroll"),
        refresh_url: format!("{CONTROL_BASE}/refresh"),
        pair_url: format!("{CONTROL_BASE}/pair"),
        pair_status_url: format!("{CONTROL_BASE}/pair/status"),
    })
    .map_err(ServiceError::Validation)
}
fn header(token: &str) -> Result<HeaderValue, EnrollmentError> {
    let mut value =
        HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| EnrollmentError::Protocol)?;
    value.set_sensitive(true);
    Ok(value)
}
fn enrollment_error(_: ServiceError) -> EnrollmentError {
    EnrollmentError::Authentication
}
async fn rotate_account(
    client: &reqwest::Client,
    endpoint: &str,
    account: &Account,
) -> Result<Account, EnrollmentError> {
    let response = client
        .post(endpoint)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", account.refresh_token.as_str()),
            ("client_id", account.client_id.as_str()),
        ])
        .send()
        .await
        .map_err(|_| EnrollmentError::Unavailable)?;
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(EnrollmentError::Deferred(
            response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned),
        ));
    }
    if status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        && let Some(retry) = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
    {
        return Err(EnrollmentError::Deferred(Some(retry.to_owned())));
    }
    if status.is_server_error() {
        return Err(EnrollmentError::Unavailable);
    }
    if matches!(
        status,
        reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
    ) {
        return Err(EnrollmentError::Authentication);
    }
    use futures_util::StreamExt;
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| EnrollmentError::Unavailable)?;
        if bytes.len().saturating_add(chunk.len()) > MAX_REFRESH_BYTES {
            return Err(EnrollmentError::Protocol);
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| EnrollmentError::Protocol)?;
    if !status.is_success() {
        return Err(
            if status == reqwest::StatusCode::BAD_REQUEST && value["error"] == "invalid_grant" {
                EnrollmentError::Authentication
            } else {
                EnrollmentError::Protocol
            },
        );
    }
    if value
        .get("account_id")
        .is_some_and(|id| id.as_str() != Some(account.account_id.as_str()))
        || value
            .get("client_id")
            .is_some_and(|id| id.as_str() != Some(account.client_id.as_str()))
    {
        return Err(EnrollmentError::Protocol);
    }
    let mut rotated = account.clone();
    let access = value["access_token"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or(EnrollmentError::Protocol)?;
    header(access)?;
    rotated.access_token = access.into();
    for (field, destination) in [
        ("refresh_token", &mut rotated.refresh_token),
        ("id_token", &mut rotated.id_token),
    ] {
        if let Some(value) = value.get(field) {
            *destination = value
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or(EnrollmentError::Protocol)?
                .into();
        }
    }
    Ok(rotated)
}
impl FactoryBackend {
    pub(super) fn native_target(&self) -> Result<RelayTarget, ServiceError> {
        #[cfg(test)]
        if let Some(target) = &self.native_test_target {
            return Ok(target.clone());
        }
        target()
    }

    /// Reads this authenticated human's current node connection, without exposing protected material.
    pub async fn native_connection(
        &self,
        session: AuthenticatedSession,
    ) -> Result<NativeConnectionState, ServiceError> {
        self.authenticated(&session).await?;
        let id = scope(&session.operator_id, &self.infrastructure.node_id).map_err(database)?;
        if let Some(record) = self
            .store
            .get(NATIVE_CONNECTION_KIND, &id)
            .await
            .map_err(database)?
        {
            let current: NativeConnectionRecord =
                serde_json::from_value(record.body).map_err(|_| ServiceError::Unavailable)?;
            if current.operator_id != session.operator_id
                || current.node_id != self.infrastructure.node_id
            {
                return Err(ServiceError::Unavailable);
            }
            Ok(current.state)
        } else {
            NativeConnectionState::new(NativeConnectionStateData {
                node_id: self.infrastructure.node_id.clone(),
                generation: Counter::new(0),
                status: NativeConnectionStatus::Disconnected,
                enrollment: None,
            })
            .map_err(ServiceError::Validation)
        }
    }
    /// Imports/replaces one explicit current-format registration, or changes its durable preference.
    /// A generation tombstone is retained on deletion; no account, session, or node is manufactured.
    pub async fn configure_native(
        &self,
        session: AuthenticatedSession,
        request: NativeConnectionCommand,
    ) -> Result<NativeConnectionState, ServiceError> {
        self.authenticated(&session).await?;
        if request.node_id != self.infrastructure.node_id {
            return Err(forbidden());
        }
        let id = scope(&session.operator_id, &request.node_id).map_err(database)?;
        let operation = self
            .store
            .begin(
                &session.operator_id,
                &request.command_id,
                &value(&request)?,
                &id,
            )
            .await
            .map_err(database)?;
        let mut batch = match operation {
            Operation::Replay(_) => return self.native_connection(session).await,
            Operation::Write(batch) => batch,
        };
        if !batch
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        let old = batch
            .get(NATIVE_CONNECTION_KIND, &id)
            .await
            .map_err(database)?;
        let previous = old.as_ref().map(|row| row.revision);
        let current: Option<NativeConnectionRecord> = old
            .map(|row| serde_json::from_value(row.body).map_err(|_| ServiceError::Unavailable))
            .transpose()?;
        let generation = current
            .as_ref()
            .map(|row| row.generation)
            .unwrap_or(Counter::new(0));
        if generation != request.expected_generation {
            return Err(ServiceError::Conflict);
        }
        let next = Counter::new(
            generation
                .get()
                .checked_add(1)
                .ok_or(ServiceError::Conflict)?,
        );
        let mut state = current.unwrap_or(NativeConnectionRecord {
            operator_id: session.operator_id.clone(),
            node_id: request.node_id.clone(),
            session: session.clone(),
            generation,
            enabled: false,
            state: NativeConnectionState::new(NativeConnectionStateData {
                node_id: request.node_id.clone(),
                generation,
                status: NativeConnectionStatus::Disconnected,
                enrollment: None,
            })
            .map_err(ServiceError::Validation)?,
            registration_id: None,
        });
        if state.operator_id != session.operator_id || state.node_id != request.node_id {
            return Err(ServiceError::Unavailable);
        }
        let old_secret = batch.get(PRIVATE_KIND, &id).await.map_err(database)?;
        let material = match request.operation {
            NativeConnectionOperation::Import => {
                // Replacing credentials cannot erase the disposition of an original remote effect.
                if let Some(registration) = &state.registration_id {
                    let original = batch
                        .get(REGISTRATION_KIND, &actor(registration.as_str())?)
                        .await
                        .map_err(database)?
                        .ok_or(ServiceError::Unavailable)?;
                    let original: RegistrationOwner = serde_json::from_value(original.body)
                        .map_err(|_| ServiceError::Unavailable)?;
                    if original.operator_id != session.operator_id
                        || original.node_id != request.node_id
                    {
                        return Err(ServiceError::Unavailable);
                    }
                    if matches!(original.admission, EnrollmentAdmission::Admitted { .. }) {
                        return Err(ServiceError::Conflict);
                    }
                }
                let account = account_import(
                    request
                        .protected_registration
                        .as_ref()
                        .ok_or_else(invalid)?,
                )?;
                let registration = CredentialId::new(uuid::Uuid::new_v4().to_string())
                    .map_err(|_| ServiceError::Unavailable)?;
                batch
                    .put(
                        REGISTRATION_KIND,
                        &actor(registration.as_str())?,
                        None,
                        None,
                        None,
                        &value(&RegistrationOwner {
                            operator_id: session.operator_id.clone(),
                            node_id: request.node_id.clone(),
                            admission: EnrollmentAdmission::Prepared,
                        })?,
                    )
                    .await
                    .map_err(database)?;
                state.registration_id = Some(registration);
                state.enabled = true;
                state.state = NativeConnectionState::new(NativeConnectionStateData {
                    node_id: request.node_id.clone(),
                    generation: next,
                    status: NativeConnectionStatus::Connecting,
                    enrollment: None,
                })
                .map_err(ServiceError::Validation)?;
                Some(Material {
                    account,
                    control: None,
                })
            }
            NativeConnectionOperation::SetEnabled => {
                if state.registration_id.is_none() {
                    return Err(ServiceError::Conflict);
                }
                let secret = old_secret.as_ref().ok_or(ServiceError::Unavailable)?;
                let protected: Protected = serde_json::from_value(secret.body.clone())
                    .map_err(|_| ServiceError::Unavailable)?;
                let bytes = self
                    .authentication
                    .open_native(
                        &session.operator_id,
                        &request.node_id,
                        generation,
                        &protected.ciphertext,
                    )
                    .map_err(ServiceError::Authentication)?;
                let material: Material =
                    serde_json::from_slice(&bytes).map_err(|_| ServiceError::Unavailable)?;
                state.enabled = request.enabled.ok_or(ServiceError::Conflict)?;
                let mut visible = (*state.state).clone();
                visible.generation = next;
                if let Some(enrollment) = &visible.enrollment {
                    let mut changed = (**enrollment).clone();
                    changed.enabled = state.enabled;
                    changed.authentication_generation = next;
                    visible.enrollment =
                        Some(NativeEnrollment::new(changed).map_err(ServiceError::Validation)?);
                }
                state.state =
                    NativeConnectionState::new(visible).map_err(ServiceError::Validation)?;
                Some(material)
            }
            NativeConnectionOperation::Delete => {
                // Retain the private original-effect reference even after removing its credentials.
                // A later import must not turn an admitted unknown enrollment into Prepared.
                state.enabled = false;
                state.state = NativeConnectionState::new(NativeConnectionStateData {
                    node_id: request.node_id.clone(),
                    generation: next,
                    status: NativeConnectionStatus::Disconnected,
                    enrollment: None,
                })
                .map_err(ServiceError::Validation)?;
                None
            }
        };
        let protected = if let Some(material) = material {
            Protected {
                ciphertext: self
                    .authentication
                    .seal_native(
                        &session.operator_id,
                        &request.node_id,
                        next,
                        &serde_json::to_vec(&material).map_err(|_| ServiceError::Unavailable)?,
                    )
                    .map_err(ServiceError::Authentication)?,
            }
        } else {
            Protected { ciphertext: vec![] }
        };
        batch
            .put(
                PRIVATE_KIND,
                &id,
                None,
                None,
                old_secret.as_ref().map(|row| row.revision),
                &value(&protected)?,
            )
            .await
            .map_err(database)?;
        state.generation = next;
        state.session = session.clone();
        batch
            .put(
                NATIVE_CONNECTION_KIND,
                &id,
                None,
                None,
                previous,
                &value(&state)?,
            )
            .await
            .map_err(database)?;
        batch.audit(None,"native.connection_changed",&serde_json::json!({"node":request.node_id,"generation":next,"enabled":state.enabled})).await.map_err(database)?;
        batch
            .append_changes(&[ChangeInput {
                scope: ChangeScope::Node(request.node_id.clone()),
                change: Change::StateChanged {},
            }])
            .await
            .map_err(database)?;
        if !batch
            .session_active(&session.session_id)
            .await
            .map_err(database)?
        {
            return Err(ServiceError::Authentication(
                AuthenticationError::Unauthenticated,
            ));
        }
        batch
            .commit(&serde_json::json!({"generation":next}))
            .await
            .map_err(database)?;
        Ok(state.state)
    }
    async fn native_material(
        &self,
        registration: &CredentialId,
        generation: Counter,
    ) -> Result<
        (
            NativeTransaction,
            ActorId,
            NativeConnectionRecord,
            Material,
            u64,
        ),
        EnrollmentError,
    > {
        let owner = self
            .store
            .get(
                REGISTRATION_KIND,
                &actor(registration.as_str()).map_err(enrollment_error)?,
            )
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
            .ok_or(EnrollmentError::Authentication)?;
        let owner: RegistrationOwner =
            serde_json::from_value(owner.body).map_err(|_| EnrollmentError::Protocol)?;
        let id =
            scope(&owner.operator_id, &owner.node_id).map_err(|_| EnrollmentError::Unavailable)?;
        let mut tx = self
            .store
            .native_state(&owner.operator_id, &owner.node_id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?;
        let record = tx
            .get(NATIVE_CONNECTION_KIND, &id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
            .ok_or(EnrollmentError::Authentication)?;
        let current: NativeConnectionRecord =
            serde_json::from_value(record.body).map_err(|_| EnrollmentError::Protocol)?;
        if owner.node_id != self.infrastructure.node_id
            || current.operator_id != owner.operator_id
            || current.node_id != owner.node_id
            || current.registration_id.as_ref() != Some(registration)
            || current.generation != generation
            || !current.enabled
            || !tx
                .session_active(&current.session.session_id)
                .await
                .map_err(|_| EnrollmentError::Unavailable)?
        {
            return Err(EnrollmentError::Authentication);
        }
        let row = tx
            .get(PRIVATE_KIND, &id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
            .ok_or(EnrollmentError::Authentication)?;
        let protected: Protected =
            serde_json::from_value(row.body).map_err(|_| EnrollmentError::Protocol)?;
        let bytes = self
            .authentication
            .open_native(
                &owner.operator_id,
                &owner.node_id,
                generation,
                &protected.ciphertext,
            )
            .map_err(|_| EnrollmentError::Authentication)?;
        let material: Material =
            serde_json::from_slice(&bytes).map_err(|_| EnrollmentError::Protocol)?;
        Ok((tx, id, current, material, row.revision))
    }
    /// Durably admits one exact imported generation before its original external enrollment.
    /// Only a never-admitted generation may win. Errors, including a lost commit response, never
    /// grant permission to send; an admitted unconfirmed generation remains uncertain on restart.
    pub async fn admit_native_enrollment(
        &self,
        registration: CredentialId,
        generation: Counter,
    ) -> Result<(), EnrollmentError> {
        let (mut tx, _, current, _, _) = self.native_material(&registration, generation).await?;
        if current.state.enrollment.is_some() {
            return Err(EnrollmentError::Unavailable);
        }
        let id = actor(registration.as_str()).map_err(enrollment_error)?;
        let row = tx
            .get(REGISTRATION_KIND, &id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
            .ok_or(EnrollmentError::Authentication)?;
        let mut original: RegistrationOwner =
            serde_json::from_value(row.body).map_err(|_| EnrollmentError::Protocol)?;
        if original.operator_id != current.operator_id
            || original.node_id != current.node_id
            || !matches!(original.admission, EnrollmentAdmission::Prepared)
        {
            return Err(EnrollmentError::Unavailable);
        }
        original.admission = EnrollmentAdmission::Admitted { generation };
        tx.put(
            REGISTRATION_KIND,
            &id,
            Some(row.revision),
            &serde_json::to_value(original).map_err(|_| EnrollmentError::Protocol)?,
        )
        .await
        .map_err(|_| EnrollmentError::Unavailable)?;
        if !tx
            .session_active(&current.session.session_id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
        {
            return Err(EnrollmentError::Authentication);
        }
        tx.commit().await.map_err(|_| EnrollmentError::Unavailable)
    }
    pub(super) async fn native_control_remaining(
        &self,
        enrollment: &NativeEnrollment,
    ) -> Result<std::time::Duration, EnrollmentError> {
        let (tx, _, current, material, _) = self
            .native_material(
                &enrollment.control_registration_ref,
                enrollment.authentication_generation,
            )
            .await?;
        if current.state.enrollment.as_ref() != Some(enrollment) {
            return Err(EnrollmentError::Authentication);
        }
        let expiry = material
            .control
            .ok_or(EnrollmentError::Authentication)?
            .expires_at_ms
            .get();
        let now = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        let remaining =
            u64::try_from(i128::from(expiry) - now).map_err(|_| EnrollmentError::Authentication)?;
        tx.commit()
            .await
            .map_err(|_| EnrollmentError::Unavailable)?;
        Ok(std::time::Duration::from_millis(remaining))
    }
    /// Applies the current imported account only to its approved enrollment/refresh/pairing target.
    pub async fn native_account_request(
        &self,
        registration: CredentialId,
        generation: Counter,
        request: reqwest::RequestBuilder,
        recover: bool,
    ) -> Result<reqwest::RequestBuilder, EnrollmentError> {
        let (mut tx, id, current, mut material, revision) =
            self.native_material(&registration, generation).await?;
        let target = self.native_target().map_err(enrollment_error)?;
        let prepared = request
            .try_clone()
            .ok_or(EnrollmentError::Protocol)?
            .build()
            .map_err(|_| EnrollmentError::Protocol)?;
        if prepared.headers().contains_key(AUTHORIZATION)
            || prepared.headers().contains_key("ChatGPT-Account-ID")
        {
            return Err(EnrollmentError::Authentication);
        }
        let url = prepared.url().to_string();
        if ![
            &target.enroll_url,
            &target.refresh_url,
            &target.pair_url,
            &target.pair_status_url,
        ]
        .contains(&&url)
        {
            return Err(EnrollmentError::Authentication);
        }
        if recover {
            // Holding the same enrollment lock prevents refresh-token rotation racing a newer login.
            let client = reqwest::Client::builder()
                .timeout(REFRESH_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| EnrollmentError::Unavailable)?;
            material.account = rotate_account(&client, ACCOUNT_REFRESH, &material.account).await?;
            let protected = Protected {
                ciphertext: self
                    .authentication
                    .seal_native(
                        &current.operator_id,
                        &current.node_id,
                        generation,
                        &serde_json::to_vec(&material).map_err(|_| EnrollmentError::Protocol)?,
                    )
                    .map_err(|_| EnrollmentError::Unavailable)?,
            };
            tx.put(
                PRIVATE_KIND,
                &id,
                Some(revision),
                &serde_json::to_value(protected).map_err(|_| EnrollmentError::Protocol)?,
            )
            .await
            .map_err(|_| EnrollmentError::Unavailable)?;
        }
        let request = request
            .header(AUTHORIZATION, header(&material.account.access_token)?)
            .header("ChatGPT-Account-ID", material.account.account_id.as_str());
        tx.commit()
            .await
            .map_err(|_| EnrollmentError::Unavailable)?;
        Ok(request)
    }
    /// Returns current generation-bound relay headers to the trusted socket callback only.
    pub async fn native_control_headers(
        &self,
        enrollment: NativeEnrollment,
    ) -> Result<HeaderMap, RelayError> {
        let (mut tx, _, current, material, _) = self
            .native_material(
                &enrollment.control_registration_ref,
                enrollment.authentication_generation,
            )
            .await
            .map_err(|_| RelayError::Authentication)?;
        self.validate_native(&mut tx, &enrollment, &current.session)
            .await
            .map_err(|_| RelayError::Authentication)?;
        let control = material.control.ok_or(RelayError::Authentication)?;
        let now = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        if i128::from(control.expires_at_ms.get()) <= now {
            return Err(RelayError::Authentication);
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            header(&control.token).map_err(|_| RelayError::Protocol)?,
        );
        tx.commit().await.map_err(|_| RelayError::Unavailable)?;
        Ok(headers)
    }
    /// Applies a current control token only to the configured relay target's HTTP control endpoints.
    pub async fn native_control_request(
        &self,
        enrollment: NativeEnrollment,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, EnrollmentError> {
        let url = request
            .try_clone()
            .ok_or(EnrollmentError::Protocol)?
            .build()
            .map_err(|_| EnrollmentError::Protocol)?
            .url()
            .to_string();
        if ![
            &enrollment.relay_target.refresh_url,
            &enrollment.relay_target.pair_url,
            &enrollment.relay_target.pair_status_url,
        ]
        .contains(&&url)
        {
            return Err(EnrollmentError::Authentication);
        }
        let headers = self
            .native_control_headers(enrollment)
            .await
            .map_err(|_| EnrollmentError::Authentication)?;
        Ok(request.headers(headers))
    }
    /// Commits one confirmed upstream registration iff the same enabled import generation is current.
    pub async fn native_registration_commit(
        &self,
        registration: CredentialId,
        generation: Counter,
        response: Registration,
    ) -> Result<NativeEnrollment, EnrollmentError> {
        let expiry = OffsetDateTime::parse(&response.expires_at, &Rfc3339)
            .map_err(|_| EnrollmentError::Protocol)?;
        let expiry_ms = u64::try_from(expiry.unix_timestamp_nanos() / 1_000_000)
            .map_err(|_| EnrollmentError::Protocol)?;
        if expiry <= OffsetDateTime::now_utc() {
            return Err(EnrollmentError::Protocol);
        }
        header(&response.token)?;
        let (mut tx, id, mut current, mut material, revision) =
            self.native_material(&registration, generation).await?;
        let registration_key = actor(registration.as_str()).map_err(enrollment_error)?;
        let original_row = tx
            .get(REGISTRATION_KIND, &registration_key)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
            .ok_or(EnrollmentError::Authentication)?;
        let mut original: RegistrationOwner =
            serde_json::from_value(original_row.body).map_err(|_| EnrollmentError::Protocol)?;
        if original.operator_id != current.operator_id || original.node_id != current.node_id {
            return Err(EnrollmentError::Authentication);
        }
        if current.state.enrollment.as_ref().is_some_and(|old| {
            old.server_id != response.server || old.environment_id != response.environment
        }) {
            return Err(EnrollmentError::Protocol);
        }
        match &original.admission {
            EnrollmentAdmission::Admitted {
                generation: admitted,
            } if *admitted == generation && current.state.enrollment.is_none() => {}
            EnrollmentAdmission::Confirmed {
                server,
                environment,
                ..
            } if current.state.enrollment.is_some()
                && *server == response.server
                && *environment == response.environment => {}
            _ => return Err(EnrollmentError::Authentication),
        }
        let target = self.native_target().map_err(enrollment_error)?;
        let enrollment = NativeEnrollment::new(NativeEnrollmentData {
            installation_id: InstallationId::new(self.installation.as_str())
                .map_err(|_| EnrollmentError::Protocol)?,
            node_id: current.node_id.clone(),
            server_id: response.server,
            environment_id: response.environment,
            persistence_key: NativePersistenceKey::new(NativePersistenceKeyData {
                websocket_url: target.websocket_url.clone(),
                external_account_id: material.account.account_id.clone(),
                client_name: None,
            })
            .map_err(|_| EnrollmentError::Protocol)?,
            relay_target: target,
            external_account_id: material.account.account_id.clone(),
            operator_id: current.operator_id.clone(),
            enabled: true,
            authentication_generation: generation,
            control_registration_ref: registration.clone(),
            inference_credential_ref: None,
        })
        .map_err(|_| EnrollmentError::Protocol)?;
        material.control = Some(Control {
            token: response.token,
            expires_at_ms: Counter::new(expiry_ms),
        });
        let protected = Protected {
            ciphertext: self
                .authentication
                .seal_native(
                    &current.operator_id,
                    &current.node_id,
                    generation,
                    &serde_json::to_vec(&material).map_err(|_| EnrollmentError::Protocol)?,
                )
                .map_err(|_| EnrollmentError::Unavailable)?,
        };
        tx.put(
            PRIVATE_KIND,
            &id,
            Some(revision),
            &serde_json::to_value(protected).map_err(|_| EnrollmentError::Protocol)?,
        )
        .await
        .map_err(|_| EnrollmentError::Unavailable)?;
        let row = tx
            .get(NATIVE_CONNECTION_KIND, &id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
            .ok_or(EnrollmentError::Authentication)?;
        current.state = NativeConnectionState::new(NativeConnectionStateData {
            node_id: current.node_id.clone(),
            generation,
            status: NativeConnectionStatus::Connected,
            enrollment: Some(enrollment.clone()),
        })
        .map_err(|_| EnrollmentError::Protocol)?;
        tx.put(
            NATIVE_CONNECTION_KIND,
            &id,
            Some(row.revision),
            &serde_json::to_value(&current).map_err(|_| EnrollmentError::Protocol)?,
        )
        .await
        .map_err(|_| EnrollmentError::Unavailable)?;
        original.admission = EnrollmentAdmission::Confirmed {
            generation,
            server: enrollment.server_id.clone(),
            environment: enrollment.environment_id.clone(),
        };
        tx.put(
            REGISTRATION_KIND,
            &registration_key,
            Some(original_row.revision),
            &serde_json::to_value(original).map_err(|_| EnrollmentError::Protocol)?,
        )
        .await
        .map_err(|_| EnrollmentError::Unavailable)?;
        if !tx
            .session_active(&current.session.session_id)
            .await
            .map_err(|_| EnrollmentError::Unavailable)?
        {
            return Err(EnrollmentError::Authentication);
        }
        tx.commit()
            .await
            .map_err(|_| EnrollmentError::Unavailable)?;
        Ok(enrollment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn import_requires_explicit_issued_account_provenance_and_never_accepts_api_keys() {
        let valid = serde_json::json!({"auth_mode":"chatgpt","tokens":{"access_token":"access","refresh_token":"refresh","id_token":"id","account_id":"account","oauth_provenance":{"issuer":ACCOUNT_ISSUER,"client_id":"issued-client"}}});
        assert!(account_import(&SecretInput::new(valid.to_string()).unwrap()).is_ok());
        for mutation in ["api_key", "mode", "issuer", "client", "account", "header"] {
            let mut invalid = valid.clone();
            match mutation {
                "api_key" => invalid["OPENAI_API_KEY"] = serde_json::json!("secret"),
                "mode" => invalid["auth_mode"] = serde_json::json!("apikey"),
                "issuer" => {
                    invalid["tokens"]["oauth_provenance"]["issuer"] =
                        serde_json::json!("https://other.example")
                }
                "client" => invalid["tokens"]["oauth_provenance"]["client_id"] = Value::Null,
                "account" => invalid["tokens"]["account_id"] = Value::Null,
                _ => invalid["tokens"]["access_token"] = serde_json::json!("bad\nheader"),
            }
            assert!(
                account_import(&SecretInput::new(invalid.to_string()).unwrap()).is_err(),
                "{mutation}"
            );
        }
    }
    async fn refresh_fixture(
        status: &str,
        extra: &str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/token", listener.local_addr().unwrap());
        let response = format!(
            "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                assert_ne!(read, 0);
                bytes.extend_from_slice(&buffer[..read]);
                if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..end]);
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::trim)
                                .map(str::to_owned)
                        })
                        .unwrap()
                        .parse()
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8(bytes).unwrap()
        });
        (endpoint, task)
    }
    #[tokio::test]
    async fn refresh_preserves_exact_deferral_and_transient_failures_without_replacing_account() {
        let original = Account {
            access_token: "original-access".into(),
            refresh_token: "original-refresh".into(),
            id_token: "original-id".into(),
            account_id: ActorId::new("account").unwrap(),
            client_id: "issued-client".into(),
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        for (status, headers, body, expected) in [
            (
                "429 Too Many Requests",
                "Retry-After: Wed, 21 Oct 2099 07:28:00 GMT\r\n",
                "{}",
                EnrollmentError::Deferred(Some("Wed, 21 Oct 2099 07:28:00 GMT".into())),
            ),
            (
                "503 Service Unavailable",
                "",
                "{}",
                EnrollmentError::Unavailable,
            ),
            (
                "503 Service Unavailable",
                "Retry-After: 17\r\n",
                "{}",
                EnrollmentError::Deferred(Some("17".into())),
            ),
            (
                "401 Unauthorized",
                "",
                "{}",
                EnrollmentError::Authentication,
            ),
            (
                "400 Bad Request",
                "",
                r#"{"error":"invalid_grant"}"#,
                EnrollmentError::Authentication,
            ),
            (
                "400 Bad Request",
                "",
                r#"{"error":"invalid_request"}"#,
                EnrollmentError::Protocol,
            ),
            (
                "200 OK",
                "",
                r#"{"access_token":"replacement","account_id":"other"}"#,
                EnrollmentError::Protocol,
            ),
        ] {
            let (endpoint, task) = refresh_fixture(status, headers, body).await;
            assert!(
                matches!(rotate_account(&client,&endpoint,&original).await,Err(error) if error==expected)
            );
            let request = task.await.unwrap();
            assert!(
                request.contains("refresh_token=original-refresh")
                    && request.contains("client_id=issued-client")
            );
            assert_eq!(original.access_token, "original-access");
            assert_eq!(original.refresh_token, "original-refresh");
        }
        let (endpoint,task)=refresh_fixture("200 OK","",r#"{"access_token":"rotated-access","refresh_token":"rotated-refresh","id_token":"rotated-id"}"#).await;
        let rotated = rotate_account(&client, &endpoint, &original).await.unwrap();
        task.await.unwrap();
        assert_eq!(rotated.access_token, "rotated-access");
        assert_eq!(rotated.refresh_token, "rotated-refresh");
        assert_eq!(rotated.id_token, "rotated-id");
        assert_eq!(rotated.account_id, original.account_id);
        assert_eq!(rotated.client_id, original.client_id);
    }
}
