use crate::api::SnJson;
use crate::error::{ApiError, ApiResponse};
use crate::service::user::{login_redirect_url, OidcService, Token};
use crate::AppState;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, COOKIE, PRAGMA, REFERRER_POLICY, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use serde::Deserialize;
use tracing::warn;

const STATE_COOKIE_PREFIX: &str = "snapemu_oidc_state_";
const CALLBACK_COOKIE_PATH: &str = "/api/v1/user/oidc/callback";

fn error_login_redirect() -> String {
    match login_redirect_url(None) {
        Ok(url) => url,
        Err(_) => {
            warn!(
                stage = "frontend_redirect",
                error_class = "invalid_redirect_configuration",
                "OIDC redirect failed; using local fallback"
            );
            "/user/login?oidc=error".to_string()
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize, utoipa::ToSchema)]
pub(crate) struct FinishRequest {
    /// Short-lived, single-use OIDC handoff ticket delivered in the URL fragment.
    ticket: String,
}

fn state_cookie_name(state: &str) -> Option<String> {
    if state.len() == 64 && state.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
        Some(format!("{STATE_COOKIE_PREFIX}{state}"))
    } else {
        None
    }
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(cookie_name, value)| (cookie_name == name).then_some(value))
}

/// Start a Heltec OIDC authorization-code login.
#[utoipa::path(
    get,
    path = "/oidc/start",
    security(()),
    responses((status = 307, description = "Redirect to the configured OIDC provider")),
    tag = crate::USER_TAG
)]
pub(crate) async fn start(State(state): State<AppState>) -> Response {
    match OidcService::start(&state.redis).await {
        Ok((authorization_url, state, browser_binding, secure_cookie)) => {
            let mut response = Redirect::temporary(&authorization_url).into_response();
            let cookie_name = format!("{STATE_COOKIE_PREFIX}{state}");
            let secure = if secure_cookie { "; Secure" } else { "" };
            let cookie = format!(
                "{cookie_name}={browser_binding}; Path={CALLBACK_COOKIE_PATH}; HttpOnly; SameSite=Lax; Max-Age=300{secure}"
            );
            response.headers_mut().append(
                SET_COOKIE,
                HeaderValue::from_str(&cookie).expect("generated OIDC cookie is valid"),
            );
            response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response.headers_mut().insert(PRAGMA, HeaderValue::from_static("no-cache"));
            response
        }
        Err(_) => {
            warn!(
                stage = "authorization_start",
                error_class = "service_failure",
                "OIDC authorization start failed; detailed stage is logged by the service"
            );
            Redirect::temporary(&error_login_redirect()).into_response()
        }
    }
}

/// OIDC authorization-code callback. Provider errors are deliberately not reflected into the URL.
#[utoipa::path(
    get,
    path = "/oidc/callback",
    security(()),
    params(
        ("code" = Option<String>, Query, description = "Authorization code"),
        ("state" = Option<String>, Query, description = "One-time OIDC state")
    ),
    responses((status = 307, description = "Redirect back to the SnapEmu login page")),
    tag = crate::USER_TAG
)]
pub(crate) async fn callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let binding = query
        .state
        .as_deref()
        .and_then(state_cookie_name)
        .and_then(|name| cookie_value(&headers, &name).map(str::to_string));
    let result = if query.error.is_some() {
        warn!(
            stage = "provider_authorization",
            error_class = "provider_rejected_authorization",
            "OIDC provider returned an authorization error; provider details redacted"
        );
        None
    } else if let (Some(code), Some(state_param)) = (query.code, query.state.as_deref()) {
        OidcService::callback(&state, &code, state_param, binding.as_deref()).await.ok()
    } else {
        warn!(
            stage = "callback_parameters",
            error_class = "missing_code_or_state",
            "OIDC callback is missing required parameters"
        );
        None
    };
    let redirect = match login_redirect_url(result.as_deref()) {
        Ok(url) => url,
        Err(_) => error_login_redirect(),
    };
    let mut response = Redirect::temporary(&redirect).into_response();
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(PRAGMA, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if let Some(name) = query.state.as_deref().and_then(state_cookie_name) {
        let cookie =
            format!("{name}=; Path={CALLBACK_COOKIE_PATH}; HttpOnly; SameSite=Lax; Max-Age=0");
        response.headers_mut().append(
            SET_COOKIE,
            HeaderValue::from_str(&cookie).expect("generated OIDC cookie is valid"),
        );
    }
    response
}

/// Consume the one-time OIDC handoff and return a SnapEmu-native token.
#[utoipa::path(
    post,
    path = "/oidc/finish",
    request_body = FinishRequest,
    security(()),
    responses((status = OK, description = "SnapEmu access and refresh tokens", body = Token)),
    tag = crate::USER_TAG
)]
pub(crate) async fn finish(
    State(state): State<AppState>,
    SnJson(request): SnJson<FinishRequest>,
) -> Result<Response, ApiError> {
    let token = OidcService::finish(&state.redis, &request.ticket).await?;
    let mut response = Json(ApiResponse::from(token)).into_response();
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(PRAGMA, HeaderValue::from_static("no-cache"));
    Ok(response)
}
