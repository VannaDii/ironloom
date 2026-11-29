//! Typed protected credential contents. Purpose is explicit and never detected from opaque token text.
use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const ACCOUNT_ISSUER: &str = "https://auth.openai.com";
const ACCOUNT_CLAIMS: &str = "https://api.openai.com/auth";
const REFRESH_URL: &str = "https://auth.openai.com/oauth/token";
const REFRESH_WINDOW_MS: u64 = 5 * 60 * 1000;
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
const MAX_REFRESH_BYTES: usize = 64 * 1024;
const MAX_LOGIN_BYTES: usize = 256 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
/// Current imported inference login identity, encrypted only in the existing credential store.
pub(super) struct AccountMaterial {
    /// Current inference access token; never a native control token.
    pub access_token: SecretInput,
    /// Refresh material bound to the original login owner and client.
    pub refresh_token: SecretInput,
    /// Original identity token used only for local identity selection.
    pub id_token: SecretInput,
    /// Recorded supported OAuth issuer; never inferred from an arbitrary endpoint.
    pub issuer: String,
    /// Client recorded by the completed login flow.
    pub client_id: ActorId,
    /// Original completed-login owner; refresh cannot change it.
    pub login_owner_id: ActorId,
    /// Exact selected ChatGPT account used by the inference header.
    pub account_id: ActorId,
    /// Original user identity selected from current ID-token claims.
    pub user_id: ActorId,
    /// Access-token expiry from the current token, without inventing a lifetime.
    pub expires_at_ms: Counter,
    /// Actual recorded completed-login or refresh timestamp.
    pub last_refresh_ms: Counter,
    /// A sent or interrupted rotation cannot be retried without an explicit replacement.
    pub refresh_pending: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
/// Current protected purpose envelope; generic token callers reject account material.
pub(super) enum Material {
    /// Opaque explicitly submitted source token or inference API key.
    Token { value: SecretInput },
    /// Explicitly consented supported completed login for eligible account inference.
    ChatgptOauth { account: AccountMaterial },
}
fn invalid() -> ServiceError {
    ServiceError::Validation(validation::ValidationErrors::field(
        "secret",
        "supported_completed_login_required",
    ))
}
fn text(value: &Value) -> Result<&str, ServiceError> {
    value
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(invalid)
}
fn id(value: &Value) -> Result<ActorId, ServiceError> {
    ActorId::new(text(value)?).map_err(|_| invalid())
}
fn token(value: &Value) -> Result<SecretInput, ServiceError> {
    SecretInput::new(text(value)?.to_owned()).map_err(|_| invalid())
}
fn claims(token: &SecretInput) -> Result<Value, ServiceError> {
    let parts = token.expose().split('.').collect::<Vec<_>>();
    if parts.len() != 3 || parts.iter().any(|part| part.is_empty()) {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(parts[1]).map_err(|_| invalid())?;
    let claims: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if !claims.is_object() {
        return Err(invalid());
    }
    // These local claims select identity and expiry only; they never establish grants or entitlement.
    Ok(claims)
}
fn account(input: &SecretInput) -> Result<AccountMaterial, ServiceError> {
    if input.expose().len() > MAX_LOGIN_BYTES {
        return Err(invalid());
    }
    let record: Value = serde_json::from_str(input.expose()).map_err(|_| invalid())?;
    if record["auth_mode"] != "chatgpt"
        || !record["OPENAI_API_KEY"].is_null()
        || !record["agent_identity"].is_null()
        || !record["personal_access_token"].is_null()
    {
        return Err(invalid());
    }
    let tokens = &record["tokens"];
    let provenance = &tokens["oauth_provenance"];
    if provenance["issuer"] != ACCOUNT_ISSUER {
        return Err(invalid());
    }
    let id_token = token(&tokens["id_token"])?;
    let access_token = token(&tokens["access_token"])?;
    let identity = claims(&id_token)?;
    let selected = &identity[ACCOUNT_CLAIMS];
    let account_id = id(&tokens["account_id"])?;
    if id(&selected["chatgpt_account_id"])? != account_id {
        return Err(invalid());
    }
    if !selected["chatgpt_account_is_fedramp"].is_null() {
        match selected["chatgpt_account_is_fedramp"].as_bool() {
            Some(false) => {}
            _ => return Err(ServiceError::Unavailable),
        }
    }
    let user = match (selected.get("chatgpt_user_id"), selected.get("user_id")) {
        (Some(current), Some(other)) if current != other => return Err(invalid()),
        (Some(current), _) => current,
        (_, Some(current)) => current,
        _ => return Err(invalid()),
    };
    let expires = claims(&access_token)?["exp"]
        .as_u64()
        .and_then(|seconds| seconds.checked_mul(1000))
        .filter(|value| *value > 0)
        .ok_or_else(invalid)?;
    let refreshed = OffsetDateTime::parse(text(&record["last_refresh"])?, &Rfc3339)
        .map_err(|_| invalid())?
        .unix_timestamp_nanos()
        / 1_000_000;
    let refreshed = u64::try_from(refreshed).map_err(|_| invalid())?;
    if refreshed == 0 {
        return Err(invalid());
    }
    Ok(AccountMaterial {
        access_token,
        refresh_token: token(&tokens["refresh_token"])?,
        id_token,
        issuer: ACCOUNT_ISSUER.into(),
        client_id: id(&provenance["client_id"])?,
        login_owner_id: id(&tokens["login_owner_id"])?,
        account_id,
        user_id: id(user)?,
        expires_at_ms: Counter::new(expires),
        last_refresh_ms: Counter::new(refreshed),
        refresh_pending: false,
    })
}
impl Material {
    /// Validates the explicitly selected current input before encrypting any material.
    pub(super) fn from_input(input: &CredentialMaterialInput) -> Result<Self, ServiceError> {
        match &**input {
            CredentialMaterialInputData::Token { value } => Ok(Self::Token {
                value: value.clone(),
            }),
            CredentialMaterialInputData::ChatgptOauth {
                completed_login,
                inference_consent: true,
            } => Ok(Self::ChatgptOauth {
                account: account(completed_login)?,
            }),
            _ => Err(invalid()),
        }
    }
    /// Returns only the public nonsecret purpose.
    pub(super) fn kind(&self) -> CredentialMaterialKind {
        match self {
            Self::Token { .. } => CredentialMaterialKind::Token,
            Self::ChatgptOauth { .. } => CredentialMaterialKind::ChatgptOauth,
        }
    }
    /// Serializes typed material solely for the existing credential cipher context.
    pub(super) fn protected_input(&self) -> Result<SecretInput, ServiceError> {
        SecretInput::new(serde_json::to_string(self).map_err(|_| ServiceError::Unavailable)?)
            .map_err(ServiceError::Validation)
    }
    /// Resolves only an explicitly stored token purpose; no content sniffing or old decoder exists.
    pub(super) fn token_bytes(
        bytes: &[u8],
        expected: CredentialMaterialKind,
    ) -> Result<Vec<u8>, ServiceError> {
        let material: Self =
            serde_json::from_slice(bytes).map_err(|_| ServiceError::Unavailable)?;
        if material.kind() != expected {
            return Err(ServiceError::Conflict);
        }
        match material {
            Self::Token { value } => Ok(value.expose().as_bytes().to_vec()),
            _ => Err(forbidden()),
        }
    }
}

#[derive(Deserialize)]
struct RefreshResponse {
    id_token: Option<SecretInput>,
    access_token: Option<SecretInput>,
    refresh_token: Option<SecretInput>,
}
impl AccountMaterial {
    /// Preserves the recorded current login identity; local JWT data never establishes authorization.
    pub(super) fn validate(&self) -> Result<(), ServiceError> {
        if self.issuer != ACCOUNT_ISSUER || self.last_refresh_ms.get() == 0 {
            return Err(invalid());
        }
        let identity = claims(&self.id_token)?;
        let auth = &identity[ACCOUNT_CLAIMS];
        let user = match (auth.get("chatgpt_user_id"), auth.get("user_id")) {
            (Some(current), Some(other)) if current != other => return Err(invalid()),
            (Some(current), _) | (_, Some(current)) => current,
            _ => return Err(invalid()),
        };
        if id(&auth["chatgpt_account_id"])? != self.account_id || id(user)? != self.user_id {
            return Err(invalid());
        }
        if !auth["chatgpt_account_is_fedramp"].is_null()
            && auth["chatgpt_account_is_fedramp"].as_bool() != Some(false)
        {
            return Err(ServiceError::Unavailable);
        }
        let access = claims(&self.access_token)?;
        if access["exp"]
            .as_u64()
            .and_then(|seconds| seconds.checked_mul(1000))
            != Some(self.expires_at_ms.get())
        {
            return Err(invalid());
        }
        let access_auth = &access[ACCOUNT_CLAIMS];
        for (field, expected) in [
            ("chatgpt_account_id", &self.account_id),
            ("chatgpt_user_id", &self.user_id),
        ] {
            if let Some(actual) = access_auth.get(field)
                && id(actual)? != *expected
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
    /// Uses the pinned supported-login proactive expiry window, without a missing-expiry fallback.
    pub(super) fn refresh_due(&self, now: u64) -> bool {
        self.expires_at_ms.get() <= now.saturating_add(REFRESH_WINDOW_MS)
    }
    /// Refreshes only through the recorded supported issuer. Redirects and alternate endpoints fail.
    pub(super) async fn refresh(&self, now: u64) -> Result<Self, ServiceError> {
        self.refresh_at(now, REFRESH_URL).await
    }
    async fn refresh_at(&self, now: u64, endpoint: &str) -> Result<Self, ServiceError> {
        self.validate()?;
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(REFRESH_TIMEOUT)
            .build()
            .map_err(|_| ServiceError::Unavailable)?;
        let mut response=client.post(endpoint).json(&serde_json::json!({
            "grant_type":"refresh_token","client_id":self.client_id,"refresh_token":self.refresh_token.expose(),"refresh_reason":"proactive_expiry"
        })).send().await.map_err(|_|ServiceError::Unavailable)?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED
            || response.status() == reqwest::StatusCode::BAD_REQUEST
        {
            return Err(forbidden());
        }
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|length| length > MAX_REFRESH_BYTES as u64)
        {
            return Err(ServiceError::Unavailable);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| ServiceError::Unavailable)?
        {
            if body
                .len()
                .checked_add(chunk.len())
                .is_none_or(|size| size > MAX_REFRESH_BYTES)
            {
                return Err(ServiceError::Unavailable);
            }
            body.extend_from_slice(&chunk);
        }
        let refreshed: RefreshResponse =
            serde_json::from_slice(&body).map_err(|_| ServiceError::Unavailable)?;
        let access_token = refreshed
            .access_token
            .unwrap_or_else(|| self.access_token.clone());
        let expires = claims(&access_token)?["exp"]
            .as_u64()
            .and_then(|seconds| seconds.checked_mul(1000))
            .filter(|value| *value > 0)
            .ok_or_else(invalid)?;
        let mut next = self.clone();
        next.access_token = access_token;
        if let Some(id) = refreshed.id_token {
            next.id_token = id;
        }
        if let Some(refresh) = refreshed.refresh_token {
            next.refresh_token = refresh;
        }
        next.expires_at_ms = Counter::new(expires);
        next.last_refresh_ms = Counter::new(now);
        next.refresh_pending = false;
        next.validate()?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn jwt(payload: Value) -> String {
        format!(
            "{}.{}.signature",
            URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256"}"#),
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
        )
    }
    fn login() -> Value {
        serde_json::json!({"auth_mode":"chatgpt","tokens":{
            "id_token":jwt(serde_json::json!({ACCOUNT_CLAIMS:{"chatgpt_account_id":"selected-account","chatgpt_user_id":"original-user","chatgpt_account_is_fedramp":false}})),
            "access_token":jwt(serde_json::json!({"exp":4_000_000_000u64})),"refresh_token":"original-refresh",
            "oauth_provenance":{"issuer":ACCOUNT_ISSUER,"client_id":"supported-client"},"login_owner_id":"original-login-owner","account_id":"selected-account"
        },"last_refresh":"2026-11-28T12:00:00Z"})
    }
    fn input(record: Value) -> CredentialMaterialInput {
        CredentialMaterialInput::new(CredentialMaterialInputData::ChatgptOauth {
            completed_login: SecretInput::new(record.to_string()).unwrap(),
            inference_consent: true,
        })
        .unwrap()
    }
    #[test]
    fn explicit_current_login_retains_owner_account_expiry_and_purpose_without_secret_debug() {
        let input = input(login());
        assert!(!format!("{input:?}").contains("original-refresh"));
        let material = Material::from_input(&input).unwrap();
        let Material::ChatgptOauth { account } = &material else {
            panic!("exact chosen purpose")
        };
        assert_eq!(account.login_owner_id.as_str(), "original-login-owner");
        assert_eq!(account.account_id.as_str(), "selected-account");
        assert_eq!(account.user_id.as_str(), "original-user");
        assert_eq!(account.expires_at_ms.get(), 4_000_000_000_000);
        assert!(
            Material::token_bytes(
                material.protected_input().unwrap().expose().as_bytes(),
                CredentialMaterialKind::ChatgptOauth
            )
            .is_err()
        );
        let CredentialMaterialInputData::ChatgptOauth {
            completed_login, ..
        } = &*input
        else {
            unreachable!()
        };
        let opaque = completed_login.expose().to_owned();
        let token = CredentialMaterialInput::new(CredentialMaterialInputData::Token {
            value: SecretInput::new(opaque.clone()).unwrap(),
        })
        .unwrap();
        let material = Material::from_input(&token).unwrap();
        assert_eq!(
            Material::token_bytes(
                material.protected_input().unwrap().expose().as_bytes(),
                CredentialMaterialKind::Token
            )
            .unwrap(),
            opaque.as_bytes(),
            "explicit token text is opaque, never sniffed into account purpose"
        );
        assert!(Material::token_bytes(b"old-raw-token", CredentialMaterialKind::Token).is_err());
    }
    #[test]
    fn missing_or_foreign_current_login_identity_and_unsupported_routing_fail_closed() {
        for field in [
            "issuer",
            "client",
            "owner",
            "account",
            "expiry",
            "refresh",
            "last_refresh",
            "native",
            "fedramp",
        ] {
            let mut value = login();
            match field {
                "issuer" => {
                    value["tokens"]["oauth_provenance"]["issuer"] =
                        Value::String("https://foreign.invalid".into())
                }
                "client" => value["tokens"]["oauth_provenance"]["client_id"] = Value::Null,
                "owner" => value["tokens"]["login_owner_id"] = Value::Null,
                "account" => value["tokens"]["account_id"] = Value::String("other-account".into()),
                "expiry" => {
                    value["tokens"]["access_token"] = Value::String(jwt(serde_json::json!({})))
                }
                "refresh" => value["tokens"]["refresh_token"] = Value::Null,
                "last_refresh" => value["last_refresh"] = Value::Null,
                "native" => value["personal_access_token"] = Value::String("control-token".into()),
                "fedramp" => {
                    value["tokens"]["id_token"] = Value::String(jwt(
                        serde_json::json!({ACCOUNT_CLAIMS:{"chatgpt_account_id":"selected-account","chatgpt_user_id":"original-user","chatgpt_account_is_fedramp":true}}),
                    ))
                }
                _ => unreachable!(),
            }
            assert!(Material::from_input(&input(value)).is_err(), "{field}");
        }
    }
}
