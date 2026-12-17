use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_config::{ConfigError, DbConfig, Deployment, Env, optional};
use scanpay_shared::domain::auth::{AuthKey, OtpCode};

const DEFAULT_BIND_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3000);

#[derive(Debug)]
pub struct ApiConfig {
    pub db: DbConfig,
    pub bind_addr: SocketAddr,
    /// `AUTH_HASH_KEY`: keys the hashes of phone numbers and OTP codes.
    pub auth_key: AuthKey,
    /// `AUTH_LOCAL_OTP_CODE`: a fixed sign-in code for a developer's machine
    /// while no SMS vendor exists (decided 17 Dec 2026). Never sent.
    pub local_otp_code: Option<OtpCode>,
}

impl ApiConfig {
    /// Reads the database settings, `API_BIND_ADDR` (optional, a socket
    /// address such as `127.0.0.1:3000`), `AUTH_HASH_KEY` (required) and
    /// `AUTH_LOCAL_OTP_CODE` (only with `SCANPAY_ENV=local`). Reports every
    /// problem together; secret values never appear in a problem.
    pub fn from_env(env: &impl Env) -> Result<Self, ConfigError> {
        let mut errors = ConfigError::default();
        let db = errors.absorb(DbConfig::from_env(env));
        let bind_addr = errors.absorb(optional(
            env,
            "API_BIND_ADDR",
            DEFAULT_BIND_ADDR,
            "a socket address such as 127.0.0.1:3000",
        ));
        let auth_key = errors.absorb(auth_key(env));
        let local_otp_code = errors.absorb(local_otp_code(env));
        match (db, bind_addr, auth_key, local_otp_code) {
            (Some(db), Some(bind_addr), Some(auth_key), Some(local_otp_code)) => Ok(Self {
                db,
                bind_addr,
                auth_key,
                local_otp_code,
            }),
            _ => Err(errors),
        }
    }
}

fn auth_key(env: &impl Env) -> Result<AuthKey, ConfigError> {
    let raw = env
        .var("AUTH_HASH_KEY")?
        .ok_or_else(|| ConfigError::new("AUTH_HASH_KEY is required"))?;
    STANDARD
        .decode(raw.trim())
        .ok()
        .and_then(|bytes| AuthKey::new(&bytes).ok())
        .ok_or_else(|| ConfigError::new("AUTH_HASH_KEY must be base64 of at least 32 random bytes"))
}

fn local_otp_code(env: &impl Env) -> Result<Option<OtpCode>, ConfigError> {
    let Some(raw) = env.var("AUTH_LOCAL_OTP_CODE")? else {
        return Ok(None);
    };
    if Deployment::from_env(env)? != Some(Deployment::Local) {
        return Err(ConfigError::new(
            "AUTH_LOCAL_OTP_CODE is allowed only when SCANPAY_ENV=local",
        ));
    }
    raw.trim()
        .parse()
        .map(Some)
        .map_err(|_| ConfigError::new("AUTH_LOCAL_OTP_CODE must be six digits"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// base64 of 32 bytes of 0x01.
    const KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    fn env<'a>(extra: &[(&'a str, &'a str)]) -> HashMap<&'a str, &'a str> {
        let mut env = HashMap::from([
            ("DATABASE_URL", "postgres://u:p@127.0.0.1/scanpay"),
            ("AUTH_HASH_KEY", KEY),
        ]);
        env.extend(extra.iter().copied());
        env
    }

    #[test]
    fn defaults_bind_address() {
        let config = ApiConfig::from_env(&env(&[])).unwrap();
        assert_eq!(config.bind_addr.to_string(), "127.0.0.1:3000");
        assert!(config.local_otp_code.is_none());
    }

    #[test]
    fn collects_database_bind_and_auth_key_problems() {
        let env = HashMap::from([("API_BIND_ADDR", "bad")]);
        let err = ApiConfig::from_env(&env).unwrap_err();
        assert_eq!(
            err.problems(),
            [
                "DATABASE_URL is required",
                "API_BIND_ADDR must be a socket address such as 127.0.0.1:3000",
                "AUTH_HASH_KEY is required",
            ]
        );
    }

    #[test]
    fn the_auth_key_is_base64_of_at_least_32_bytes_and_never_echoed() {
        let short = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ=="; // 31 bytes
        for bad in [short, "not base64!"] {
            let err = ApiConfig::from_env(&env(&[("AUTH_HASH_KEY", bad)])).unwrap_err();
            assert_eq!(
                err.problems(),
                ["AUTH_HASH_KEY must be base64 of at least 32 random bytes"]
            );
            assert!(!err.to_string().contains(bad));
        }
    }

    #[test]
    fn a_fixed_local_code_is_allowed_only_when_scanpay_env_is_local() {
        let config = ApiConfig::from_env(&env(&[
            ("SCANPAY_ENV", "local"),
            ("AUTH_LOCAL_OTP_CODE", "123456"),
        ]))
        .unwrap();
        assert_eq!(config.local_otp_code.unwrap().as_str(), "123456");

        for deployment in [None, Some("dev"), Some("staging"), Some("production")] {
            let mut vars = vec![("AUTH_LOCAL_OTP_CODE", "123456")];
            vars.extend(deployment.map(|d| ("SCANPAY_ENV", d)));
            let err = ApiConfig::from_env(&env(&vars)).unwrap_err();
            assert_eq!(
                err.problems(),
                ["AUTH_LOCAL_OTP_CODE is allowed only when SCANPAY_ENV=local"],
                "{deployment:?}"
            );
        }

        let err = ApiConfig::from_env(&env(&[
            ("SCANPAY_ENV", "local"),
            ("AUTH_LOCAL_OTP_CODE", "12345"),
        ]))
        .unwrap_err();
        assert_eq!(err.problems(), ["AUTH_LOCAL_OTP_CODE must be six digits"]);
    }
}
