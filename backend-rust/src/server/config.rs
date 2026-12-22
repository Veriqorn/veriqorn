//! Configuration from the environment. Names and defaults match the Bun backend,
//! so one `.env` file works for both.

use super::{
    ai::AiConfig,
    outbound::{self, OutboundPolicy},
    storage::StorageConfig,
};
use std::{collections::HashSet, env, fmt, path::PathBuf};
use tokio_rustls::TlsConnector;

#[derive(Debug)]
pub struct ConfigError(String);

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

pub(super) fn invalid(message: impl Into<String>) -> ConfigError {
    ConfigError(message.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DatabaseTls {
    Off,
    Verified,
    /// `DATABASE_SSL_REJECT_UNAUTHORIZED=false`: encrypted, peer not checked.
    Unverified,
}

pub struct DatabaseConfig {
    pub url: String,
    pub tls: DatabaseTls,
    /// Extra PEM roots, on top of the bundled Mozilla roots.
    pub ca_file: Option<PathBuf>,
}

pub struct BootstrapAdmin {
    pub email: String,
    pub password: String,
}

pub struct UpdateAgent {
    /// Without a trailing slash.
    pub url: String,
    pub token: String,
}

pub struct Config {
    pub port: u16,
    /// True unless `NODE_ENV` is `development` or `test`.
    pub production: bool,
    pub database: DatabaseConfig,
    pub jwt_secret: String,
    pub jwt_issuer: String,
    pub jwt_audience: String,
    pub trace_token_secret: String,
    /// How long a link to a Playwright trace works.
    pub trace_token_seconds: u32,
    pub cors_origins: Vec<String>,
    pub cookie_domain: Option<String>,
    pub secure_cookies: bool,
    /// How many reverse proxies in front of the server append to
    /// `X-Forwarded-For`. Zero ignores the header.
    pub trusted_proxies: usize,
    pub bootstrap_empty_database: bool,
    pub bootstrap_admin: Option<BootstrapAdmin>,
    pub run_migrations: bool,
    /// The time zone of the Bun backend whose database the server takes over.
    pub bun_time_zone: Option<String>,
    pub platform_version: String,
    /// Set when both the address and the token are given.
    pub update_agent: Option<UpdateAgent>,
    pub outbound: OutboundPolicy,
    /// Where reruns of the execution mode `agent` are sent.
    pub rerun_agent_endpoint: Option<String>,
    pub storage: StorageConfig,
    /// Where uploads stay while they are imported.
    pub temp_dir: PathBuf,
    /// The directory whose reports can be imported by their path.
    pub import_root: Option<PathBuf>,
    /// The TLS client for outbound connections, see [`outbound::trust`].
    pub trust: TlsConnector,
    pub ai: AiConfig,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| env::var(name).ok())
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        // Compose passes unused options as empty strings. They count as unset
        // everywhere, so that a blank value cannot turn off a check or a storage.
        let lookup = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let text = |name: &str| lookup(name).map(|value| value.trim().to_owned());
        let flag = |name: &str, default: bool| lookup(name).map_or(default, |v| is_true(&v));
        // Only these two names allow weak secrets, so a forgotten variable does not.
        let production = !matches!(text("NODE_ENV").as_deref(), Some("development" | "test"));

        let url = text("DATABASE_URL")
            .ok_or_else(|| invalid("DATABASE_URL environment variable is required"))?;
        let jwt_secret = text("JWT_SECRET")
            .ok_or_else(|| invalid("JWT_SECRET environment variable is required"))?;
        if production {
            let known = [
                "veriqorn-local-jwt-secret",
                "your-super-secret-jwt-key-here",
            ];
            if is_weak(&jwt_secret) || known.contains(&jwt_secret.as_str()) {
                return Err(invalid(
                    "JWT_SECRET must be a unique random value of at least 32 characters. Only NODE_ENV=development accepts another one",
                ));
            }
            let trace_secret = text("TRACE_TOKEN_SECRET").unwrap_or_default();
            if is_weak(&trace_secret) || trace_secret == jwt_secret {
                return Err(invalid(
                    "TRACE_TOKEN_SECRET must be a random value of at least 32 characters that differs from JWT_SECRET. Only NODE_ENV=development accepts another one",
                ));
            }
        }

        let port = port(text("PORT"))?;
        let trace_token_seconds = match text("TRACE_TOKEN_TTL_SECONDS") {
            Some(value) => value
                .parse()
                .ok()
                .filter(|seconds| *seconds > 0)
                .ok_or_else(|| invalid("TRACE_TOKEN_TTL_SECONDS must be a positive number"))?,
            None => 300,
        };
        let cors_origins = match text("CORS_ORIGINS") {
            Some(value) => value
                .split(',')
                .map(str::trim)
                .filter(|origin| !origin.is_empty())
                .map(str::to_owned)
                .collect(),
            None => vec!["http://localhost:3000".to_owned()],
        };
        let secure_cookies = match text("BACKEND_SECURE_COOKIES") {
            Some(value) => is_true(&value),
            None => text("FRONTEND_URL")
                .iter()
                .chain(&cors_origins)
                .any(|origin| origin.to_ascii_lowercase().starts_with("https://")),
        };

        // Bun ignores `sslmode` in the URL and silently connects without TLS.
        let query = url.split_once('?').map_or("", |(_, query)| query);
        let ssl_mode = query
            .split('&')
            .find_map(|parameter| parameter.strip_prefix("sslmode="));
        let verified_unless_disabled = if flag("DATABASE_SSL_REJECT_UNAUTHORIZED", true) {
            DatabaseTls::Verified
        } else {
            DatabaseTls::Unverified
        };
        let tls = match ssl_mode {
            Some("no-verify") => DatabaseTls::Unverified,
            Some("require" | "verify-ca" | "verify-full") => verified_unless_disabled,
            _ if flag("DATABASE_SSL", false) => verified_unless_disabled,
            _ => DatabaseTls::Off,
        };

        let ca_file = text("NODE_EXTRA_CA_CERTS").map(PathBuf::from);
        let trust = outbound::trust(ca_file.as_deref())
            .map_err(|error| invalid(format!("NODE_EXTRA_CA_CERTS: {error}")))?;

        Ok(Self {
            port,
            production,
            database: DatabaseConfig { url, tls, ca_file },
            trace_token_secret: text("TRACE_TOKEN_SECRET").unwrap_or_else(|| jwt_secret.clone()),
            trace_token_seconds,
            jwt_secret,
            jwt_issuer: text("JWT_ISSUER").unwrap_or_else(|| "veriqorn-platform".into()),
            jwt_audience: text("JWT_AUDIENCE").unwrap_or_else(|| "veriqorn-api".into()),
            cors_origins,
            cookie_domain: text("COOKIE_DOMAIN"),
            secure_cookies,
            trusted_proxies: text("BACKEND_TRUST_PROXY").map_or(0, |v| proxy_count(&v)),
            bootstrap_empty_database: flag("BACKEND_BOOTSTRAP_EMPTY_DATABASE", true),
            bootstrap_admin: bootstrap_admin(
                text("BACKEND_BOOTSTRAP_ADMIN_EMAIL"),
                lookup("BACKEND_BOOTSTRAP_ADMIN_PASSWORD"),
            )?,
            run_migrations: flag("BACKEND_RUN_MIGRATIONS", false),
            bun_time_zone: text("BACKEND_BUN_TIME_ZONE"),
            platform_version: text("PLATFORM_VERSION").unwrap_or_else(|| "dev".into()),
            update_agent: text("PLATFORM_UPDATE_AGENT_URL")
                .map(|url| url.trim_end_matches('/').to_owned())
                .filter(|url| !url.is_empty())
                .zip(text("PLATFORM_UPDATE_AGENT_TOKEN"))
                .map(|(url, token)| UpdateAgent { url, token }),
            outbound: OutboundPolicy::parse(
                &lookup("OUTBOUND_ALLOWED_HOSTS").unwrap_or_default(),
                &lookup("OUTBOUND_PRIVATE_ALLOWED_ORIGINS").unwrap_or_default(),
            )
            .map_err(invalid)?,
            rerun_agent_endpoint: text("TEST_RERUN_AGENT_ENDPOINT"),
            storage: StorageConfig::from_lookup(lookup, trust.clone())?,
            temp_dir: text("BACKEND_TEMP_DIR").map_or_else(env::temp_dir, PathBuf::from),
            import_root: text("ALLURE_IMPORT_ROOT").map(import_root).transpose()?,
            trust,
            ai: AiConfig::from_lookup(lookup),
        })
    }
}

/// The port of the server. The health check reads it on its own, too.
pub(super) fn port(value: Option<String>) -> Result<u16, ConfigError> {
    match value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => value
            .parse()
            .map_err(|_| invalid("PORT must be a number between 0 and 65535")),
        None => Ok(3001),
    }
}

/// Too short, or a few characters again and again. 32 random characters have far
/// more than eight different ones, in hexadecimal too.
fn is_weak(secret: &str) -> bool {
    secret.len() < 32 || secret.bytes().collect::<HashSet<_>>().len() < 8
}

pub(super) fn is_true(value: &str) -> bool {
    ["1", "true", "yes", "on"].contains(&value.trim().to_ascii_lowercase().as_str())
}

/// `true` means one proxy, as in Bun. A number states the length of the chain.
fn proxy_count(value: &str) -> usize {
    value.parse().unwrap_or(usize::from(is_true(value)))
}

/// Without this setting nobody can import from a path. The default of Bun was a
/// directory that also held the uploads of all projects.
fn import_root(path: String) -> Result<PathBuf, ConfigError> {
    let path = PathBuf::from(path);
    if !path.is_absolute() || path.parent().is_none() {
        return Err(invalid(
            "ALLURE_IMPORT_ROOT must be the absolute path of a directory, and not the root of the file system",
        ));
    }
    Ok(path)
}

fn bootstrap_admin(
    email: Option<String>,
    password: Option<String>,
) -> Result<Option<BootstrapAdmin>, ConfigError> {
    let (email, password) = match (email, password) {
        (None, None) => return Ok(None),
        (Some(email), Some(password)) => (email, password),
        _ => {
            return Err(invalid(
                "BACKEND_BOOTSTRAP_ADMIN_EMAIL and BACKEND_BOOTSTRAP_ADMIN_PASSWORD must be provided together",
            ));
        }
    };
    if !super::validation::is_email(&email) {
        return Err(invalid(
            "BACKEND_BOOTSTRAP_ADMIN_EMAIL must be a valid email address",
        ));
    }
    if !super::validation::is_strong_password(&password) {
        return Err(invalid(
            "BACKEND_BOOTSTRAP_ADMIN_PASSWORD must be 12-128 characters and contain at least three character classes",
        ));
    }
    Ok(Some(BootstrapAdmin { email, password }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_certificate_file_without_certificates_stops_the_start() {
        for file in ["/no/such/synthetic.pem", "Cargo.toml"] {
            let error = load(&[("NODE_EXTRA_CA_CERTS", file)]).err().unwrap();
            assert!(error.to_string().starts_with("NODE_EXTRA_CA_CERTS: "));
            assert!(error.to_string().contains(file));
        }
    }

    fn load(extra: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let mut values = vec![
            ("DATABASE_URL", "postgresql://u:p@db:5432/app"),
            ("JWT_SECRET", "synthetic-secret"),
            ("NODE_ENV", "test"),
        ];
        values.extend_from_slice(extra);
        Config::from_lookup(|name| {
            values
                .iter()
                .rev()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn defaults_match_the_bun_backend() {
        let config = load(&[]).unwrap();
        assert_eq!(config.port, 3001);
        assert_eq!(config.jwt_issuer, "veriqorn-platform");
        assert_eq!(config.jwt_audience, "veriqorn-api");
        assert_eq!(config.trace_token_secret, config.jwt_secret);
        assert_eq!(config.trace_token_seconds, 300);
        assert_eq!(config.cors_origins, ["http://localhost:3000"]);
        assert_eq!(config.trusted_proxies, 0);
        assert_eq!(config.database.tls, DatabaseTls::Off);
        assert!(config.bootstrap_empty_database);
        assert!(!config.run_migrations && !config.secure_cookies && !config.production);
        assert!(config.bun_time_zone.is_none());
        // Compose passes unused options as empty strings.
        let blank = load(&[
            ("BACKEND_BOOTSTRAP_ADMIN_EMAIL", ""),
            ("BACKEND_BOOTSTRAP_ADMIN_PASSWORD", ""),
            ("BACKEND_SECURE_COOKIES", ""),
            ("COOKIE_DOMAIN", " "),
        ])
        .unwrap();
        assert!(blank.bootstrap_admin.is_none() && blank.cookie_domain.is_none());
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        for blank in ["", "  "] {
            let config = load(&[
                ("DATABASE_SSL", "true"),
                ("DATABASE_SSL_REJECT_UNAUTHORIZED", blank),
                ("BACKEND_BOOTSTRAP_EMPTY_DATABASE", blank),
                ("MINIO_ENABLED", blank),
                ("MINIO_ACCESS_KEY", "synthetic"),
                ("MINIO_SECRET_KEY", "synthetic"),
                ("LOCAL_REPOSITORY_ROOTS", blank),
                ("VERIQORN_STORAGE_ENCRYPTION_KEY", blank),
                ("PORT", blank),
            ])
            .unwrap();
            assert_eq!(config.database.tls, DatabaseTls::Verified);
            assert!(config.bootstrap_empty_database);
            assert!(config.storage.installation.is_some());
            assert!(config.storage.encryption_key.is_none());
            assert_eq!(config.ai.repository_roots.len(), 5);
            assert_eq!(config.port, 3001);
        }
    }

    #[test]
    fn a_wrong_encryption_key_stops_the_start() {
        for key in ["short", &"ab".repeat(32)] {
            let error = load(&[("VERIQORN_STORAGE_ENCRYPTION_KEY", key)]);
            let error = error.err().unwrap().to_string();
            assert!(error.starts_with("VERIQORN_STORAGE_ENCRYPTION_KEY "));
            // The value is a secret.
            assert!(!error.contains(key));
        }
    }

    #[test]
    fn imports_from_a_path_are_off_unless_a_directory_is_named() {
        let root = |value| load(&[("ALLURE_IMPORT_ROOT", value)]).map(|config| config.import_root);
        assert_eq!(root("").unwrap(), None);
        let reports = env::temp_dir().join("reports");
        assert_eq!(
            root(reports.to_str().unwrap()).unwrap(),
            Some(reports.clone())
        );
        for value in ["/", "backend/uploads", "."] {
            assert!(root(value).is_err(), "{value}");
        }
        let config = load(&[("BACKEND_TEMP_DIR", "/data/tmp")]).unwrap();
        assert_eq!(config.temp_dir, PathBuf::from("/data/tmp"));
    }

    #[test]
    fn trace_links_need_a_positive_lifetime() {
        let seconds =
            |value| load(&[("TRACE_TOKEN_TTL_SECONDS", value)]).map(|c| c.trace_token_seconds);
        assert_eq!(seconds("60").unwrap(), 60);
        assert_eq!(seconds("").unwrap(), 300);
        for value in ["0", "-1", "soon"] {
            assert!(seconds(value).is_err(), "{value}");
        }
    }

    #[test]
    fn production_rejects_weak_secrets() {
        let strong = "a-synthetic-secret-with-more-than-32-characters";
        let other = "another-synthetic-secret-with-32-characters";
        let production = |jwt, trace| {
            load(&[
                ("NODE_ENV", "production"),
                ("JWT_SECRET", jwt),
                ("TRACE_TOKEN_SECRET", trace),
            ])
        };
        assert!(production("short", other).is_err());
        assert!(production(strong, "").is_err());
        assert!(production(strong, strong).is_err());
        assert!(production(strong, other).is_ok());
    }

    #[test]
    fn weak_secrets_need_an_explicit_development_environment() {
        let strong = "a-synthetic-secret-with-more-than-32-characters";
        let start_with = |secrets: &[(&str, &str)]| {
            let trace = (
                "TRACE_TOKEN_SECRET",
                "another-synthetic-secret-with-32-characters",
            );
            load(&[secrets, &[trace]].concat())
        };
        let start =
            |environment, jwt| start_with(&[("NODE_ENV", environment), ("JWT_SECRET", jwt)]);
        for environment in ["", "production", "prod", "staging", "Development"] {
            assert!(start(environment, "x").is_err(), "{environment}");
            assert!(start(environment, strong).unwrap().production);
        }
        for environment in ["development", "test"] {
            assert!(!start(environment, "x").unwrap().production);
        }
        // Long enough, but nothing to guess.
        for weak in ["x", "ab", "1234"].map(|text| text.repeat(20)) {
            let secrets = [("NODE_ENV", "production"), ("JWT_SECRET", weak.as_str())];
            assert!(start_with(&secrets).is_err(), "{weak}");
        }
    }

    #[test]
    fn tls_follows_the_flags_and_the_url() {
        let tls = |values: &[(&str, &str)]| load(values).unwrap().database.tls;
        assert_eq!(tls(&[("DATABASE_SSL", "true")]), DatabaseTls::Verified);
        assert_eq!(
            tls(&[
                ("DATABASE_SSL", "true"),
                ("DATABASE_SSL_REJECT_UNAUTHORIZED", "false")
            ]),
            DatabaseTls::Unverified
        );
        assert_eq!(
            tls(&[("DATABASE_URL", "postgresql://u:p@db/app?sslmode=require")]),
            DatabaseTls::Verified
        );
        assert_eq!(
            tls(&[(
                "DATABASE_URL",
                "postgresql://u:p@db/app?a=b&sslmode=no-verify"
            )]),
            DatabaseTls::Unverified
        );
    }

    #[test]
    fn proxy_setting_accepts_a_flag_or_a_chain_length() {
        let proxies = |value| {
            load(&[("BACKEND_TRUST_PROXY", value)])
                .unwrap()
                .trusted_proxies
        };
        assert_eq!(
            ["true", "on", "1", "2", "false", "0", ""].map(proxies),
            [1, 1, 1, 2, 0, 0, 0]
        );
    }

    #[test]
    fn bootstrap_credentials_are_checked_as_a_pair() {
        let admin = |email, password| {
            load(&[
                ("BACKEND_BOOTSTRAP_ADMIN_EMAIL", email),
                ("BACKEND_BOOTSTRAP_ADMIN_PASSWORD", password),
            ])
        };
        assert!(admin("admin@example.test", "").is_err());
        assert!(admin("admin", "Synthetic-Admin-1").is_err());
        assert!(admin("admin@example.test", "weak").is_err());
        assert!(admin("admin@example.test", "Synthetic-Admin-1").is_ok());
    }

    #[test]
    fn secure_cookies_follow_https_origins_unless_overridden() {
        assert!(
            load(&[("CORS_ORIGINS", "https://qa.example.test")])
                .unwrap()
                .secure_cookies
        );
        assert!(
            !load(&[
                ("CORS_ORIGINS", "https://qa.example.test"),
                ("BACKEND_SECURE_COOKIES", "false")
            ])
            .unwrap()
            .secure_cookies
        );
    }
}
