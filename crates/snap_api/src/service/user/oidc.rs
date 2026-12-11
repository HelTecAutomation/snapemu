use crate::error::{ApiError, ApiResult};
use crate::load::{load_config, OidcConfig};
use crate::man::RedisClient;
use crate::service::device::group::{DeviceGroupService, ReqDeviceGroup};
use crate::service::user::{Token, TokenService};
use crate::{run_with_user, tt, AppState};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use common_define::db::{
    UsersActiveModel, UsersColumn, UsersEntity, UsersModel, UsersTripartiteActiveModel,
    UsersTripartiteColumn, UsersTripartiteEntity,
};
use common_define::time::Timestamp;
use common_define::Id;
use jsonwebtoken::jwk::{JwkSet, KeyOperations, PublicKeyUse};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use rand::distributions::Alphanumeric;
use rand::{thread_rng, Rng};
use reqwest::header::ACCEPT;
use reqwest::{Client, Url};
use sea_orm::{
    ActiveModelTrait, ActiveValue, ColumnTrait, EntityTrait, QueryFilter, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tracing::warn;

const OIDC_STATE_TTL_SECS: u64 = 5 * 60;
const OIDC_HANDOFF_TTL_SECS: u64 = 60;
const OIDC_STATE_PREFIX: &str = "snapemu:oidc:state:";
const OIDC_HANDOFF_PREFIX: &str = "snapemu:oidc:handoff:";
const OIDC_PLATFORM_PREFIX: &str = "oidc:";

fn valid_state(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn valid_ticket(value: &str) -> bool {
    (32..=128).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn valid_authorized_party(
    audiences: &serde_json::Value,
    authorized_party: Option<&str>,
    client_id: &str,
) -> bool {
    let has_multiple_audiences =
        matches!(audiences, serde_json::Value::Array(values) if values.len() > 1);
    match authorized_party {
        Some(value) => value == client_id,
        None => !has_multiple_audiences,
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    userinfo_endpoint: String,
    #[serde(default)]
    response_types_supported: Vec<String>,
    #[serde(default)]
    grant_types_supported: Vec<String>,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
    #[serde(default)]
    id_token_signing_alg_values_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct OidcPendingLogin {
    nonce: String,
    code_verifier: String,
    browser_binding: String,
}

#[derive(Deserialize)]
struct OidcTokenResponse {
    access_token: String,
    token_type: String,
    id_token: Option<String>,
}

#[derive(Deserialize)]
struct IdTokenClaims {
    iss: String,
    sub: String,
    nonce: String,
    aud: serde_json::Value,
    #[serde(default)]
    azp: Option<String>,
    exp: usize,
    iat: usize,
    #[serde(default)]
    nbf: Option<usize>,
}

#[derive(Deserialize)]
struct UserInfo {
    sub: String,
    preferred_username: Option<String>,
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
    name: Option<String>,
    given_name: Option<String>,
    family_name: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Handoff {
    token: Token,
}

pub(crate) struct OidcService;

fn log_oidc_stage_error(stage: &'static str, error: ApiError) -> ApiError {
    let error_class = match &error {
        ApiError::Access(_) => "access",
        ApiError::Refresh(_) => "refresh",
        ApiError::Auth(_) => "auth",
        ApiError::User(_) => "user_validation",
        ApiError::Device { .. } => "device",
        ApiError::Server { case, .. } | ApiError::Restart { case, .. } => case,
    };
    warn!(stage, error_class, "OIDC stage failed; sensitive details redacted");
    error
}

impl OidcService {
    fn config() -> ApiResult<OidcConfig> {
        let config = load_config();
        let oidc = config
            .api
            .oidc
            .clone()
            .filter(|oidc| oidc.enabled)
            .ok_or_else(|| ApiError::User(tt!("messages.user.oidc.not_enabled")))?;
        if oidc.key.trim().is_empty()
            || oidc.issuer.trim().is_empty()
            || oidc.client_id.trim().is_empty()
            || oidc.redirect_uri.trim().is_empty()
        {
            return Err(ApiError::Server {
                case: "oidc config",
                msg: "key, issuer, client_id and redirect_uri are required".into(),
            });
        }
        if oidc.key.len() > 64
            || !oidc
                .key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(ApiError::Server {
                case: "oidc config",
                msg: "key must contain only ASCII letters, digits, dots, underscores or hyphens (max 64 characters)".into(),
            });
        }
        if let Some(uri) =
            oidc.frontend_redirect_uri.as_deref().filter(|uri| !uri.trim().is_empty())
        {
            if Self::validate_endpoint(uri, "frontend_redirect_uri")?.query().is_some() {
                return Err(ApiError::Server {
                    case: "oidc config",
                    msg: "frontend_redirect_uri must not contain a query".into(),
                });
            }
        }
        Ok(oidc)
    }

    fn http_client() -> ApiResult<Client> {
        Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(Into::into)
    }

    fn validate_endpoint(raw: &str, endpoint_name: &'static str) -> ApiResult<Url> {
        let url = Url::parse(raw).map_err(|_| ApiError::Server {
            case: "oidc discovery",
            msg: format!("invalid {endpoint_name} URL").into(),
        })?;
        let local_http = url.scheme() == "http"
            && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1" | "[::1]"));
        if url.scheme() != "https" && !local_http {
            return Err(ApiError::Server {
                case: "oidc discovery",
                msg: format!("{endpoint_name} must use HTTPS").into(),
            });
        }
        if url.username() != "" || url.password().is_some() || url.fragment().is_some() {
            return Err(ApiError::Server {
                case: "oidc discovery",
                msg: format!("invalid {endpoint_name} URL").into(),
            });
        }
        Ok(url)
    }

    async fn discovery(config: &OidcConfig) -> ApiResult<(Discovery, Client)> {
        let issuer = Self::validate_endpoint(&config.issuer, "issuer")?;
        if issuer.query().is_some() {
            return Err(ApiError::Server {
                case: "oidc config",
                msg: "issuer URL must not contain a query".into(),
            });
        }
        let issuer_text = config.issuer.as_str();
        let discovery_url =
            format!("{}/.well-known/openid-configuration", issuer_text.trim_end_matches('/'));
        let discovery_url = Self::validate_endpoint(&discovery_url, "discovery")?;
        let client = Self::http_client()?;
        let response = client.get(discovery_url).header(ACCEPT, "application/json").send().await?;
        if !response.status().is_success() {
            warn!(
                stage = "discovery_response",
                http_status = %response.status(),
                "OIDC stage failed; provider response body redacted"
            );
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        let metadata: Discovery = response
            .json()
            .await
            .map_err(|_| ApiError::User(tt!("messages.user.oidc.login_failed")))?;
        if metadata.issuer != issuer_text {
            return Err(ApiError::Server {
                case: "oidc discovery",
                msg: "discovery issuer does not match configured issuer".into(),
            });
        }
        let authorization_endpoint =
            Self::validate_endpoint(&metadata.authorization_endpoint, "authorization_endpoint")?;
        if authorization_endpoint.query().is_some() {
            return Err(ApiError::Server {
                case: "oidc discovery",
                msg: "authorization_endpoint must not contain a query".into(),
            });
        }
        Self::validate_endpoint(&metadata.token_endpoint, "token_endpoint")?;
        Self::validate_endpoint(&metadata.jwks_uri, "jwks_uri")?;
        Self::validate_endpoint(&metadata.userinfo_endpoint, "userinfo_endpoint")?;
        let redirect_uri = Self::validate_endpoint(&config.redirect_uri, "redirect_uri")?;
        if redirect_uri.query().is_some()
            || config.redirect_uri.contains('#')
            || !config.scopes.iter().any(|scope| scope == "openid")
        {
            return Err(ApiError::Server {
                case: "oidc config",
                msg: "redirect_uri must not contain a fragment and scopes must include openid"
                    .into(),
            });
        }
        if !metadata.response_types_supported.iter().any(|s| s == "code")
            || !metadata.grant_types_supported.iter().any(|s| s == "authorization_code")
            || !metadata.code_challenge_methods_supported.iter().any(|s| s == "S256")
            || !metadata.scopes_supported.iter().any(|s| s == "openid")
            || config
                .scopes
                .iter()
                .any(|scope| !metadata.scopes_supported.iter().any(|s| s == scope))
        {
            return Err(ApiError::Server {
                case: "oidc discovery",
                msg: "provider does not advertise authorization code, PKCE S256 and openid".into(),
            });
        }
        Ok((metadata, client))
    }

    fn random_string(length: usize) -> String {
        thread_rng().sample_iter(&Alphanumeric).take(length).map(char::from).collect()
    }

    fn pkce_challenge(verifier: &str) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    }

    pub(crate) async fn start(
        redis_client: &RedisClient,
    ) -> ApiResult<(String, String, String, bool)> {
        let config =
            Self::config().map_err(|error| log_oidc_stage_error("configuration", error))?;
        let (metadata, _) = Self::discovery(&config)
            .await
            .map_err(|error| log_oidc_stage_error("discovery", error))?;
        let state = Self::random_string(64);
        let nonce = Self::random_string(64);
        let verifier = Self::random_string(64);
        let browser_binding = Self::random_string(64);
        let secure_cookie =
            Url::parse(&config.redirect_uri).map(|url| url.scheme() == "https").unwrap_or(true);
        let pending = OidcPendingLogin {
            nonce,
            code_verifier: verifier.clone(),
            browser_binding: browser_binding.clone(),
        };
        let mut redis = redis_client
            .get()
            .await
            .map_err(|error| log_oidc_stage_error("state_storage", error))?;
        let pending_json = serde_json::to_string(&pending)
            .map_err(ApiError::from)
            .map_err(|error| log_oidc_stage_error("state_storage", error))?;
        let _: () = redis::AsyncCommands::set_ex(
            &mut redis,
            format!("{OIDC_STATE_PREFIX}{state}"),
            pending_json,
            OIDC_STATE_TTL_SECS,
        )
        .await
        .map_err(|error| log_oidc_stage_error("state_storage", error.into()))?;

        let mut authorization_url =
            Self::validate_endpoint(&metadata.authorization_endpoint, "authorization_endpoint")
                .map_err(|error| log_oidc_stage_error("authorization_request", error))?;
        {
            let mut query = authorization_url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &config.client_id)
                .append_pair("redirect_uri", &config.redirect_uri)
                .append_pair("scope", &config.scopes.join(" "))
                .append_pair("state", &state)
                .append_pair("nonce", &pending.nonce)
                .append_pair("code_challenge", &Self::pkce_challenge(&verifier))
                .append_pair("code_challenge_method", "S256");
        }
        Ok((authorization_url.to_string(), state, browser_binding, secure_cookie))
    }

    async fn consume_state(
        redis_client: &RedisClient,
        key: String,
        expected_browser_binding: &str,
    ) -> ApiResult<OidcPendingLogin> {
        // Validate the browser binding and consume state atomically. Invalid callback
        // requests must not be able to invalidate another browser's login attempt.
        let script = redis::Script::new(
            "local value = redis.call('GET', KEYS[1]); if not value then return nil end; local pending = cjson.decode(value); if pending['browser_binding'] ~= ARGV[1] then return nil end; redis.call('DEL', KEYS[1]); return value",
        );
        let mut redis = redis_client.get().await?;
        let raw: Option<String> =
            script.key(key).arg(expected_browser_binding).invoke_async(&mut redis).await?;
        let raw = raw.ok_or_else(|| ApiError::User(tt!("messages.user.oidc.expired")))?;
        serde_json::from_str(&raw).map_err(|_| ApiError::User(tt!("messages.user.oidc.expired")))
    }

    async fn consume_value<T: for<'de> Deserialize<'de>>(
        redis_client: &RedisClient,
        key: String,
    ) -> ApiResult<T> {
        // GET + DEL is one atomic Redis operation, preventing callback/ticket replay.
        let script = redis::Script::new(
            "local value = redis.call('GET', KEYS[1]); if value then redis.call('DEL', KEYS[1]); end; return value",
        );
        let mut redis = redis_client.get().await?;
        let raw: Option<String> = script.key(key).invoke_async(&mut redis).await?;
        let raw = raw.ok_or_else(|| ApiError::User(tt!("messages.user.oidc.expired")))?;
        serde_json::from_str(&raw).map_err(|_| ApiError::User(tt!("messages.user.oidc.expired")))
    }

    pub(crate) async fn callback(
        state: &AppState,
        authorization_code: &str,
        state_param: &str,
        browser_binding: Option<&str>,
    ) -> ApiResult<String> {
        if authorization_code.is_empty()
            || authorization_code.len() > 4096
            || !valid_state(state_param)
        {
            return Err(log_oidc_stage_error(
                "callback_parameters",
                ApiError::User(tt!("messages.user.oidc.login_failed")),
            ));
        }
        let config =
            Self::config().map_err(|error| log_oidc_stage_error("configuration", error))?;
        let browser_binding = browser_binding.ok_or_else(|| {
            log_oidc_stage_error(
                "browser_binding",
                ApiError::User(tt!("messages.user.oidc.login_failed")),
            )
        })?;
        let pending = Self::consume_state(
            &state.redis,
            format!("{OIDC_STATE_PREFIX}{state_param}"),
            browser_binding,
        )
        .await
        .map_err(|error| log_oidc_stage_error("state_validation", error))?;
        let (metadata, client) = Self::discovery(&config)
            .await
            .map_err(|error| log_oidc_stage_error("discovery", error))?;
        let mut form = vec![
            ("grant_type", "authorization_code".to_string()),
            ("code", authorization_code.to_string()),
            ("redirect_uri", config.redirect_uri.clone()),
            ("client_id", config.client_id.clone()),
            ("code_verifier", pending.code_verifier),
        ];
        let secret = config.client_secret.as_deref().filter(|secret| !secret.is_empty());
        let mut token_request =
            client.post(&metadata.token_endpoint).header(ACCEPT, "application/json");
        match secret {
            Some(secret)
                if metadata
                    .token_endpoint_auth_methods_supported
                    .iter()
                    .any(|method| method == "client_secret_post") =>
            {
                form.push(("client_secret", secret.to_string()));
            }
            Some(secret)
                if metadata
                    .token_endpoint_auth_methods_supported
                    .iter()
                    .any(|method| method == "client_secret_basic") =>
            {
                form.retain(|(key, _)| *key != "client_id");
                token_request = token_request.basic_auth(&config.client_id, Some(secret));
            }
            None if metadata
                .token_endpoint_auth_methods_supported
                .iter()
                .any(|method| method == "none") => {}
            _ => {
                return Err(log_oidc_stage_error(
                    "token_endpoint_authentication",
                    ApiError::Server {
                        case: "oidc config",
                        msg:
                            "client credentials do not match provider token-endpoint authentication"
                                .into(),
                    },
                ));
            }
        }
        let response = token_request
            .form(&form)
            .send()
            .await
            .map_err(ApiError::from)
            .map_err(|error| log_oidc_stage_error("token_exchange_transport", error))?;
        if !response.status().is_success() {
            warn!(
                stage = "token_exchange_response",
                http_status = %response.status(),
                "OIDC stage failed; provider response body redacted"
            );
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        let tokens: OidcTokenResponse = response.json().await.map_err(|_| {
            log_oidc_stage_error(
                "token_response_parsing",
                ApiError::User(tt!("messages.user.oidc.login_failed")),
            )
        })?;
        if !tokens.token_type.eq_ignore_ascii_case("bearer") || tokens.access_token.is_empty() {
            return Err(log_oidc_stage_error(
                "token_response_validation",
                ApiError::User(tt!("messages.user.oidc.login_failed")),
            ));
        }
        let id_token = tokens.id_token.as_deref().ok_or_else(|| {
            log_oidc_stage_error(
                "id_token_presence",
                ApiError::User(tt!("messages.user.oidc.login_failed")),
            )
        })?;
        let subject = Self::verify_id_token(&client, &metadata, &config, id_token, &pending.nonce)
            .await
            .map_err(|error| log_oidc_stage_error("id_token_validation", error))?;
        let user_info = Self::userinfo(&client, &metadata, &tokens.access_token)
            .await
            .map_err(|error| log_oidc_stage_error("userinfo", error))?;
        if user_info.sub != subject {
            return Err(log_oidc_stage_error(
                "identity_subject_match",
                ApiError::User(tt!("messages.user.oidc.login_failed")),
            ));
        }

        let token = super::UserService::oidc_login(&config.key, user_info, state)
            .await
            .map_err(|error| log_oidc_stage_error("account_provisioning", error))?;
        let ticket = Self::random_string(64);
        let handoff = Handoff { token };
        let mut redis = state
            .redis
            .get()
            .await
            .map_err(|error| log_oidc_stage_error("handoff_storage", error))?;
        let handoff_json = serde_json::to_string(&handoff)
            .map_err(ApiError::from)
            .map_err(|error| log_oidc_stage_error("handoff_storage", error))?;
        let _: () = redis::AsyncCommands::set_ex(
            &mut redis,
            format!("{OIDC_HANDOFF_PREFIX}{ticket}"),
            handoff_json,
            OIDC_HANDOFF_TTL_SECS,
        )
        .await
        .map_err(|error| log_oidc_stage_error("handoff_storage", error.into()))?;
        Ok(ticket)
    }

    async fn verify_id_token(
        client: &Client,
        metadata: &Discovery,
        config: &OidcConfig,
        token: &str,
        expected_nonce: &str,
    ) -> ApiResult<String> {
        let header = decode_header(token)
            .map_err(|_| ApiError::User(tt!("messages.user.oidc.login_failed")))?;
        let kid = header
            .kid
            .as_deref()
            .ok_or_else(|| ApiError::User(tt!("messages.user.oidc.login_failed")))?;
        let algorithm_name = format!("{:?}", header.alg);
        if !metadata
            .id_token_signing_alg_values_supported
            .iter()
            .any(|supported| supported == &algorithm_name)
            || matches!(header.alg, Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512)
        {
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        let response =
            client.get(&metadata.jwks_uri).header(ACCEPT, "application/json").send().await?;
        if !response.status().is_success() {
            warn!(
                stage = "jwks_response",
                http_status = %response.status(),
                "OIDC stage failed; provider response body redacted"
            );
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        let key_set: JwkSet = response
            .json()
            .await
            .map_err(|_| ApiError::User(tt!("messages.user.oidc.login_failed")))?;
        let jwk = key_set
            .find(kid)
            .ok_or_else(|| ApiError::User(tt!("messages.user.oidc.login_failed")))?;
        if jwk.common.public_key_use.as_ref().is_some_and(|usage| usage != &PublicKeyUse::Signature)
            || jwk.common.key_operations.as_ref().is_some_and(|operations| {
                !operations.iter().any(|operation| operation == &KeyOperations::Verify)
            })
            || jwk
                .common
                .key_algorithm
                .is_some_and(|key_algorithm| format!("{key_algorithm:?}") != algorithm_name)
        {
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        let decoding_key = DecodingKey::from_jwk(jwk)
            .map_err(|_| ApiError::User(tt!("messages.user.oidc.login_failed")))?;
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[metadata.issuer.as_str()]);
        validation.set_audience(&[config.client_id.as_str()]);
        validation.required_spec_claims.insert("nonce".to_string());
        let claims = decode::<IdTokenClaims>(token, &decoding_key, &validation)
            .map_err(|_| ApiError::User(tt!("messages.user.oidc.login_failed")))?
            .claims;
        let now = jsonwebtoken::get_current_timestamp() as usize;
        if claims.iss != metadata.issuer
            || claims.sub.trim().is_empty()
            || claims.nonce != expected_nonce
            || claims.exp == 0
            || claims.iat > now.saturating_add(60)
            || claims.nbf.is_some_and(|nbf| nbf > now.saturating_add(60))
        {
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        if !valid_authorized_party(&claims.aud, claims.azp.as_deref(), config.client_id.as_str()) {
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        Ok(claims.sub)
    }

    async fn userinfo(
        client: &Client,
        metadata: &Discovery,
        access_token: &str,
    ) -> ApiResult<UserInfo> {
        let response = client
            .get(&metadata.userinfo_endpoint)
            .bearer_auth(access_token)
            .header(ACCEPT, "application/json")
            .send()
            .await?;
        if !response.status().is_success() {
            warn!(
                stage = "userinfo_response",
                http_status = %response.status(),
                "OIDC stage failed; provider response body redacted"
            );
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        response.json().await.map_err(|_| ApiError::User(tt!("messages.user.oidc.login_failed")))
    }

    pub(crate) async fn finish(redis_client: &RedisClient, ticket: &str) -> ApiResult<Token> {
        if !valid_ticket(ticket) {
            return Err(log_oidc_stage_error(
                "handoff_ticket_validation",
                ApiError::User(tt!("messages.user.oidc.expired")),
            ));
        }
        let handoff: Handoff =
            Self::consume_value(redis_client, format!("{OIDC_HANDOFF_PREFIX}{ticket}"))
                .await
                .map_err(|error| log_oidc_stage_error("handoff_ticket_consumption", error))?;
        Ok(handoff.token)
    }
}

fn identity_platform(key: &str) -> String {
    format!("{OIDC_PLATFORM_PREFIX}{key}")
}

impl super::UserService {
    async fn oidc_login(key: &str, identity: UserInfo, state: &AppState) -> ApiResult<Token> {
        if identity.sub.trim().is_empty() || identity.sub.len() > 255 {
            return Err(ApiError::User(tt!("messages.user.oidc.login_failed")));
        }
        let platform = identity_platform(key);
        let subject = identity.sub.clone();
        let mut redis = state.redis.get().await?;

        let user: UsersModel = state
            .db
            .transaction::<_, _, ApiError>(|transaction| {
                let platform = platform.clone();
                let subject = subject.clone();
                let preferred_username = identity.preferred_username.clone();
                // Never attach or persist an email claim unless the provider explicitly marks it verified.
                let email = identity.email.clone().filter(|email| {
                    identity.email_verified == Some(true) && !email.trim().is_empty()
                });
                let display_name = identity
                    .name
                    .clone()
                    .or_else(|| match (&identity.given_name, &identity.family_name) {
                        (Some(given), Some(family)) => Some(format!("{given} {family}")),
                        (Some(given), None) => Some(given.clone()),
                        (None, Some(family)) => Some(family.clone()),
                        (None, None) => None,
                    })
                    .or_else(|| preferred_username.clone());
                Box::pin(async move {
                    if let Some(link) = UsersTripartiteEntity::find()
                        .filter(
                            UsersTripartiteColumn::Platform
                                .eq(platform.as_str())
                                .and(UsersTripartiteColumn::UniqueId.eq(subject.as_str())),
                        )
                        .one(transaction)
                        .await?
                    {
                        let linked_user_id =
                            u64::try_from(link.user_id).map_err(|_| ApiError::Server {
                                case: "oidc identity",
                                msg: "linked local user id is invalid".into(),
                            })?;
                        return UsersEntity::find_by_id(Id::from(linked_user_id))
                            .one(transaction)
                            .await?
                            .ok_or_else(|| {
                                ApiError::User(tt!("messages.user.oidc.account_unavailable"))
                            });
                    }

                    if let Some(email) = email.as_deref().filter(|email| !email.trim().is_empty()) {
                        let existing = UsersEntity::find()
                            .filter(UsersColumn::Email.eq(email))
                            .one(transaction)
                            .await?;
                        if existing.is_some() {
                            return Err(ApiError::User(tt!("messages.user.oidc.email_conflict")));
                        }
                    }

                    let mut login_name = preferred_username
                        .filter(|name| {
                            (4..=16).contains(&name.len()) && crate::utils::Checker::username(name)
                        })
                        .unwrap_or_else(|| format!("heltec-{}", OidcService::random_string(8)));
                    let mut collision_attempts = 0;
                    loop {
                        let exists = UsersEntity::find()
                            .filter(UsersColumn::UserLogin.eq(login_name.as_str()))
                            .one(transaction)
                            .await?
                            .is_some();
                        if !exists {
                            break;
                        }
                        collision_attempts += 1;
                        if collision_attempts >= 3 {
                            return Err(ApiError::User(tt!(
                                "messages.user.oidc.username_conflict"
                            )));
                        }
                        login_name = format!("heltec-{}", OidcService::random_string(9));
                    }
                    let uid = uuid::Uuid::new_v4();
                    let model = UsersActiveModel {
                        id: Default::default(),
                        u_id: ActiveValue::Set(uid),
                        user_login: ActiveValue::Set(login_name.clone()),
                        user_nick: ActiveValue::Set(
                            display_name.unwrap_or_else(|| login_name.clone()),
                        ),
                        password: ActiveValue::Set(String::new()),
                        email: ActiveValue::Set(email),
                        active: ActiveValue::Set(true),
                        active_token: ActiveValue::Set(String::new()),
                        picture: ActiveValue::Set(String::new()),
                        create_time: ActiveValue::Set(Timestamp::now()),
                    };
                    let user = model.insert(transaction).await?;
                    let tripartite_user_id =
                        i64::try_from(user.id.0).map_err(|_| ApiError::Server {
                            case: "oidc identity",
                            msg: "local user id exceeds the identity-link range".into(),
                        })?;
                    UsersTripartiteActiveModel {
                        id: Default::default(),
                        user_id: ActiveValue::Set(tripartite_user_id),
                        unique_id: ActiveValue::Set(subject),
                        platform: ActiveValue::Set(platform),
                        create_time: ActiveValue::Set(chrono::Utc::now().into()),
                    }
                    .insert(transaction)
                    .await?;
                    let group = ReqDeviceGroup { name: "All".into(), description: "All".into() };
                    run_with_user(
                        user.id,
                        user.user_login.clone(),
                        DeviceGroupService::create_group_default(group, &mut redis, transaction),
                    )
                    .await?;
                    Ok(user)
                })
            })
            .await?;
        TokenService::create_token(&user, state).await
    }
}

fn append_login_result(login_uri: &str, ticket: Option<&str>) -> String {
    match ticket {
        Some(ticket) => format!("{login_uri}#oidc_ticket={ticket}"),
        None => format!("{login_uri}?oidc=error"),
    }
}

pub(crate) fn login_redirect_url(ticket: Option<&str>) -> ApiResult<String> {
    let config = load_config();
    let configured_uri = config
        .api
        .oidc
        .as_ref()
        .and_then(|oidc| oidc.frontend_redirect_uri.as_deref())
        .filter(|uri| !uri.trim().is_empty());

    let login_uri = if let Some(uri) = configured_uri {
        let parsed = OidcService::validate_endpoint(uri, "frontend_redirect_uri")?;
        if parsed.query().is_some() {
            return Err(ApiError::Server {
                case: "oidc config",
                msg: "frontend_redirect_uri must not contain a query".into(),
            });
        }
        parsed.to_string().trim_end_matches('/').to_string()
    } else {
        let base = config.api.web_url.trim_end_matches('/');
        if base.is_empty() {
            "/user/login".to_string()
        } else {
            let web_url = OidcService::validate_endpoint(base, "api.web_url")?;
            if web_url.query().is_some() {
                return Err(ApiError::Server {
                    case: "oidc config",
                    msg: "api.web_url must not contain a query".into(),
                });
            }
            format!("{base}/user/login")
        }
    };

    Ok(append_login_result(&login_uri, ticket))
}

#[cfg(test)]
mod tests {
    use super::{
        append_login_result, identity_platform, valid_authorized_party, valid_state, valid_ticket,
        OidcService,
    };

    #[test]
    fn oidc_identity_platform_uses_configured_key() {
        assert_eq!(identity_platform("heltec-main"), "oidc:heltec-main");
    }

    #[test]
    fn login_redirect_appends_success_ticket_or_error_query() {
        let login_uri = "https://web.example/user/login";
        assert_eq!(
            append_login_result(login_uri, Some("single-use-ticket")),
            "https://web.example/user/login#oidc_ticket=single-use-ticket"
        );
        assert_eq!(
            append_login_result(login_uri, None),
            "https://web.example/user/login?oidc=error"
        );
    }

    #[test]
    fn callback_state_and_handoff_ticket_reject_malformed_values() {
        assert!(valid_state(&"a".repeat(64)));
        assert!(!valid_state(&"a".repeat(63)));
        assert!(!valid_state(&format!("{}!", "a".repeat(63))));
        assert!(valid_ticket(&"a".repeat(64)));
        assert!(!valid_ticket(&"a".repeat(31)));
        assert!(!valid_ticket(&format!("{}!", "a".repeat(63))));
    }

    #[test]
    fn authorized_party_is_required_for_multiple_audiences_and_must_match() {
        assert!(valid_authorized_party(&serde_json::json!("client"), None, "client"));
        assert!(valid_authorized_party(
            &serde_json::json!(["client", "another"]),
            Some("client"),
            "client"
        ));
        assert!(!valid_authorized_party(&serde_json::json!(["client", "another"]), None, "client"));
        assert!(!valid_authorized_party(&serde_json::json!("client"), Some("another"), "client"));
    }

    #[test]
    fn pkce_challenge_is_url_safe_and_43_characters() {
        let verifier = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
        let challenge = OidcService::pkce_challenge(verifier);
        assert_eq!(challenge.len(), 43);
        assert!(!challenge.contains('='));
        assert!(challenge.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }
}
