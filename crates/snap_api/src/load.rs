use arc_swap::ArcSwap;
use once_cell::sync::Lazy;
use serde::Deserialize;
use snap_config::SnapConfig;
use std::sync::Arc;
use tracing::info;
use crate::man::influxdb::InfluxDbClient;

#[derive(Debug, Deserialize)]
pub struct AppConfig {
    pub db: snap_config::DatabaseConfig,
    pub redis: snap_config::RedisConfig,
    #[serde(default)]
    pub log: snap_config::LogLevelConfig,
    pub jwt_key: String,
    #[serde(default)]
    pub concat_email: Option<String>,
    pub api: ApiConfig,
    pub device_data_timeout_day: Option<u32>,
    #[serde(default)]
    pub tsdb: Option<snap_config::TsdbConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            db: Default::default(),
            redis: Default::default(),
            log: Default::default(),
            jwt_key: "".to_string(),
            concat_email: None,
            tsdb: Default::default(),
            api: ApiConfig {
                predefine: None,
                oss: None,
                email: None,
                model: None,
                oidc: None,
                oidc_only: false,
                web_url: "".to_string(),
                mqtt_salt: "".to_string(),
                openapi: false,
                tracing: false,
                cors: false,
                host: "0.0.0.0".to_string(),
                port: 8080,
                eui_mask: _default_eui_mask(),
                grpc: _default_grpc(),
            },
            device_data_timeout_day: None,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct PredefineConfig {
    #[serde(default)]
    pub device_url: Option<String>,
    #[serde(default)]
    pub device_auth: Option<String>,
    #[serde(default)]
    pub user_url: Option<String>,
    #[serde(default)]
    pub user_auth: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EmailConfig {
    pub server: String,
    pub user: String,
    pub password: String,
    pub sender: String,
    #[serde(default = "_default_email_port")]
    pub port: u32,
}

#[derive(Debug, Deserialize)]
pub struct AliyunOSSConfig {
    pub bucket: String,
    pub url: String,
    pub prefix: String,
    pub file_url: String,
    pub key: String,
    pub secret: String,
}

#[derive(Debug, Deserialize)]
pub struct ModelConfig {
    pub path: String,
}

#[derive(Clone, Deserialize)]
pub struct OidcConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Stable identifier stored as `oidc:{key}` in `snap_users_tripartite.platform`.
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: Option<String>,
    #[serde(default)]
    pub redirect_uri: String,
    /// Optional absolute frontend login URI used after the OIDC callback.
    #[serde(default)]
    pub frontend_redirect_uri: Option<String>,
    #[serde(default = "_default_oidc_scopes")]
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for OidcConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OidcConfig")
            .field("enabled", &self.enabled)
            .field("key", &self.key)
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "[REDACTED]"))
            .field("redirect_uri", &self.redirect_uri)
            .field("frontend_redirect_uri", &self.frontend_redirect_uri)
            .field("scopes", &self.scopes)
            .finish()
    }
}

fn _default_oidc_scopes() -> Vec<String> {
    vec!["openid".to_string(), "profile".to_string(), "email".to_string()]
}

fn _default_email_port() -> u32 {
    465
}

#[derive(Debug, Deserialize)]
pub struct ApiConfig {
    #[serde(default)]
    pub predefine: Option<PredefineConfig>,
    #[serde(default)]
    pub oss: Option<AliyunOSSConfig>,
    #[serde(default)]
    pub email: Option<EmailConfig>,
    #[serde(default)]
    pub model: Option<ModelConfig>,
    /// Optional external OpenID Connect provider. Disabled when omitted.
    #[serde(default)]
    pub oidc: Option<OidcConfig>,
    /// Disable password login, registration, and password reset (OIDC must be enabled).
    #[serde(default)]
    pub oidc_only: bool,
    #[serde(default)]
    pub web_url: String,
    #[serde(default)]
    pub mqtt_salt: String,
    #[serde(default)]
    pub openapi: bool,
    #[serde(default)]
    pub tracing: bool,
    #[serde(default)]
    pub cors: bool,
    #[serde(default = "_default_host")]
    pub host: String,
    #[serde(default = "_default_port")]
    pub port: u16,
    #[serde(default = "_default_eui_mask")]
    pub eui_mask: u64,
    #[serde(default = "_default_grpc")]
    pub grpc: String,
}

fn _default_grpc() -> String {
    "http://localhost:5100".to_string()
}

fn _default_host() -> String {
    "localhost".to_string()
}

fn _default_port() -> u16 {
    8080
}

fn _default_eui_mask() -> u64 {
    u64::max_value()
}

static CONFIG: Lazy<ArcSwap<AppConfig>> =
    Lazy::new(|| ArcSwap::new(Arc::new(AppConfig::default())));
pub fn load_config() -> arc_swap::Guard<Arc<AppConfig>> {
    CONFIG.load()
}

pub fn store_config(config: String, env_prefix: String) -> arc_swap::Guard<Arc<AppConfig>> {
    if !std::path::Path::new(&config).exists() {
        eprintln!("not fount config file in {}", config);
        let config = SnapConfig::builder().env_prefix(&env_prefix).build().unwrap();
        CONFIG.store(Arc::new(config.into_local_config().unwrap()));
        return load_config();
    }
    let config = SnapConfig::builder().add_file(&config).env_prefix(&env_prefix).build().unwrap();
    CONFIG.store(Arc::new(config.into_local_config().unwrap()));
    load_config()
}

pub fn load_tsdb() -> InfluxDbClient {
    let config = load_config();
    let tsdb_config = config.tsdb.clone().unwrap();
    let client = influxdb2::Client::new(tsdb_config.host, tsdb_config.org, tsdb_config.token);
    InfluxDbClient::new(tsdb_config.bucket, client)
}


pub async fn load_db() -> sea_orm::DatabaseConnection {
    let config = load_config();
    let username = config.db.username.clone();
    let password = config.db.password.clone();
    let port = config.db.port;
    let count = config.db.connection_count;
    let db = config.db.db.clone();
    let host = config.db.host.clone();
    info!(event = "config", "type" = "db", host = host, "DB Config success");
    let url = format!("postgres://{username}:{password}@{host}:{port}/{db}");
    let mut option = sea_orm::ConnectOptions::new(url);
    option.max_connections(count as _);
    option.sqlx_logging(false);
    sea_orm::Database::connect(option).await.unwrap()
}

#[cfg(test)]
mod tests {
    use super::{ApiConfig, OidcConfig};

    #[test]
    fn oidc_configuration_defaults_and_secret_debug_redaction() {
        let oidc: OidcConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "key": "test-provider",
            "issuer": "https://identity.example",
            "client_id": "snapemu",
            "client_secret": "never-print-this",
            "redirect_uri": "https://api.example/api/v1/user/oidc/callback"
        }))
        .expect("OIDC config deserializes");
        assert_eq!(oidc.scopes, ["openid", "profile", "email"]);
        assert!(!format!("{oidc:?}").contains("never-print-this"));

        let api: ApiConfig = serde_json::from_value(serde_json::json!({
            "oidc": { "enabled": true },
            "oidc_only": true
        }))
        .expect("API OIDC settings deserialize");
        assert!(api.oidc.as_ref().is_some_and(|config| config.enabled));
        assert!(api.oidc_only);

        let defaults: ApiConfig =
            serde_json::from_value(serde_json::json!({})).expect("API defaults deserialize");
        assert!(defaults.oidc.is_none());
        assert!(!defaults.oidc_only);
    }

    #[test]
    fn oidc_configuration_loads_from_file() {
        let path = std::env::temp_dir()
            .join(format!("snapemu-oidc-config-{}.yaml", uuid::Uuid::new_v4().simple()));
        std::fs::write(
            &path,
            r#"
jwt_key: test-key
db: {}
redis: {}
api:
  oidc_only: true
  oidc:
    enabled: true
    key: test-provider
    issuer: https://identity.example
    client_id: snapemu
    redirect_uri: https://api.example/api/v1/user/oidc/callback
"#,
        )
        .expect("temporary config file is written");
        let config: crate::load::AppConfig = snap_config::SnapConfig::builder()
            .add_file(path.to_str().expect("config path is valid UTF-8"))
            .env_prefix(&format!("SNAPEMU_OIDC_FILE_TEST_{}", uuid::Uuid::new_v4().simple()))
            .build()
            .expect("file config builds")
            .into_local_config()
            .expect("app config deserializes from file");
        std::fs::remove_file(path).expect("temporary config file is removed");
        assert!(config.api.oidc_only);
        assert!(config.api.oidc.as_ref().is_some_and(|oidc| oidc.enabled));
    }

    #[test]
    fn oidc_only_can_be_overridden_by_environment() {
        let prefix = format!("SNAPEMU_OIDC_TEST_{}", uuid::Uuid::new_v4().simple());
        let variable = format!("{prefix}_oidc_only");
        // SAFETY: the unique test-only variable avoids racing with other tests or runtime config.
        unsafe { std::env::set_var(&variable, "true") };
        let config: ApiConfig = snap_config::SnapConfig::builder()
            .env_prefix(&prefix)
            .build()
            .expect("environment config builds")
            .into_local_config()
            .expect("API config deserializes from environment");
        unsafe { std::env::remove_var(&variable) };
        assert!(config.oidc_only);
    }
}
