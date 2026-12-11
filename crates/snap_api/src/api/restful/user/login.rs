use crate::api::{SnJson, SnPath};
use crate::error::ApiResponseResult;
use crate::load::load_config;
use crate::man::UserManager;
use crate::service::user::{LoginUser, Token, UserLang, UserService};
use crate::AppState;
use axum::extract::State;
use axum::Extension;

#[derive(serde::Serialize, utoipa::ToSchema)]
pub(crate) struct LoginConfig {
    /// Whether the OIDC sign-in provider is enabled.
    oidc_enabled: bool,
    /// Whether password login, registration and password reset are disabled.
    oidc_only: bool,
}

/// Get the public login configuration.
#[utoipa::path(
    get,
    path = "/login/config",
    security(()),
    responses((status = OK, description = "Public login configuration", body = LoginConfig)),
    tag = crate::USER_TAG
)]
pub(crate) async fn login_config() -> ApiResponseResult<LoginConfig> {
    let config = load_config();
    Ok(LoginConfig {
        oidc_enabled: config.api.oidc.as_ref().is_some_and(|oidc| oidc.enabled),
        oidc_only: config.api.oidc_only,
    }
    .into())
}

/// User login
#[utoipa::path(
    method(post),
    path = "/login",
    security(
        (),
    ),
    request_body = LoginUser,
    responses(
        (status = OK, description = "Success", body = Token)
    ),
    tag = crate::USER_TAG
)]
pub(crate) async fn user_login(
    State(state): State<AppState>,
    _lang: UserLang,
    SnJson(user): SnJson<LoginUser>,
) -> ApiResponseResult<Token> {
    let token = UserService::login(user, &state).await?;
    Ok(token.into())
}

pub(crate) async fn verify_email(
    _lang: UserLang,
    State(state): State<AppState>,
    Extension(user_manager): Extension<UserManager>,
    SnPath(token): SnPath<String>,
) -> ApiResponseResult<String> {
    let user = UserService::verify_active_token(token.as_str(), user_manager, &state.db).await?;
    Ok(user.into())
}

#[cfg(test)]
mod tests {
    use super::LoginConfig;

    #[test]
    fn login_config_serializes_only_public_flags() {
        let value = serde_json::to_value(LoginConfig { oidc_enabled: true, oidc_only: true })
            .expect("login config serializes");
        assert_eq!(value["oidc_enabled"], true);
        assert_eq!(value["oidc_only"], true);
        assert_eq!(value.as_object().expect("object").len(), 2);
    }
}
