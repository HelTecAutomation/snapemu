mod auth;
mod info;
mod login;
mod oidc;
mod signup;
mod token;

pub(crate) use auth::auth;
pub(crate) use auth::UserLang;
pub(crate) use login::*;
pub(crate) use oidc::{login_redirect_url, OidcService};
pub(crate) use signup::*;

pub(crate) use info::save_picture;
pub(crate) use info::Picture;
pub(crate) use info::UserPutInfo;
pub(crate) use info::UserRespInfo;
pub(crate) use token::Token;
pub(crate) use token::TokenService;

pub(crate) struct UserService;
