use crate::{service, AppState};
use axum::middleware;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

mod delete;
mod info;
pub(crate) mod login;
mod oidc;
mod picture;
mod refresh;
mod signup;

pub(crate) fn router() -> OpenApiRouter<AppState> {
    let picture = OpenApiRouter::new()
        .routes(routes!(picture::picture))
        .layer(middleware::from_fn(service::user::auth))
        .layer(axum::extract::DefaultBodyLimit::max(5 * 1024 * 1024));
    OpenApiRouter::new()
        .routes(routes!(info::info, info::get_info))
        .layer(middleware::from_fn(service::user::auth))
        .routes(routes!(login::login_config))
        .routes(routes!(login::user_login))
        // Keep different OIDC paths in separate registrations to avoid MethodRouter overlap.
        .routes(routes!(oidc::start))
        .routes(routes!(oidc::callback))
        .routes(routes!(oidc::finish))
        .routes(routes!(signup::user_signup))
        .routes(routes!(signup::reset))
        .routes(routes!(signup::reset_password))
        .routes(routes!(refresh::refresh))
        .nest("/delete", delete::router())
        .merge(picture)
}

#[cfg(test)]
mod tests {
    use super::router;

    #[test]
    fn user_routes_register_without_overlapping_methods() {
        let _ = router();
    }
}
