use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use axum::http::HeaderValue;
use base64::{Engine, engine::general_purpose::STANDARD};
use scanpay_config::{ConfigError, DbConfig, Deployment, Env, optional};
use scanpay_shared::domain::{
    auth::{AuthKey, OtpCode},
    pin::PinPepper,
};
use scanpay_sms::{Account, ApiKey};

use crate::client::TrustedProxies;

const DEFAULT_BIND_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 3000);

#[derive(Debug)]
pub struct ApiConfig {
    pub db: DbConfig,
    pub bind_addr: SocketAddr,
    /// `AUTH_HASH_KEY`: keys the hashes of phone numbers and OTP codes.
    pub auth_key: AuthKey,
    /// `PIN_PEPPER`: keys every PIN hash (ADR-018; base64 of 32 to 64 random
    /// bytes, its own secret, never `AUTH_HASH_KEY`). Never printed.
    pub pin_pepper: PinPepper,
    /// `AUTH_LOCAL_OTP_CODE`: a fixed sign-in code for a developer's machine
    /// while no SMS vendor exists (decided 17 Dec 2026). Never sent.
    pub local_otp_code: Option<OtpCode>,
    /// `AFRICAS_TALKING_API_KEY`, `AFRICAS_TALKING_USERNAME` and the
    /// optional `AFRICAS_TALKING_SENDER_ID`: sign-in codes go by SMS through
    /// Africa's Talking (owner, 18 Dec 2026). Username `sandbox` is the
    /// sandbox; any other is that live app. The key never appears in
    /// `Debug` or in a problem.
    pub sms: Option<Account>,
    /// Serve the API contract at `/docs`: only when `SCANPAY_ENV` is
    /// `local` or `dev`.
    pub serve_docs: bool,
    /// `API_TRUSTED_PROXIES`: the proxies in front of the API, as addresses
    /// or CIDR ranges. Only they may name the client in `X-Forwarded-For`;
    /// none by default, so callers can't choose the address that sign-in and
    /// enrollment failures are counted against (`crate::client`).
    pub trusted_proxies: TrustedProxies,
    /// `POS_RECORDED_TENDERS` (`true` or `false`; off when unset): whether
    /// the tender endpoint accepts anything but one cash tender for the
    /// whole amount (V25, decided 23 Dec 2026: recorded and split tenders).
    /// Off until G1's configuration record turns it on.
    pub recorded_tenders: bool,
    /// `GUEST_WEB_ORIGIN`: where the restaurant guests' web app is served,
    /// such as `https://menu.example.com`. Only pages from there may call
    /// `/v1/guest` from a browser; none when unset (V32, M3).
    pub guest_web_origin: Option<HeaderValue>,
}

impl ApiConfig {
    /// Reads the database settings, `API_BIND_ADDR` (optional, a socket
    /// address such as `127.0.0.1:3000`), `AUTH_HASH_KEY` and `PIN_PEPPER` (required) and
    /// `AUTH_LOCAL_OTP_CODE` (only with `SCANPAY_ENV=local`) and the
    /// `AFRICAS_TALKING_*` settings (not together with `AUTH_LOCAL_OTP_CODE`;
    /// no sandbox in production). Reports every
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
        let pin_pepper = errors.absorb(pin_pepper(env));
        let local_otp_code = errors.absorb(local_otp_code(env));
        let sms = errors.absorb(sms_account(env));
        let trusted_proxies = errors.absorb(trusted_proxies(env));
        let recorded_tenders = errors.absorb(recorded_tenders(env));
        let guest_web_origin = errors.absorb(guest_web_origin(env));
        if let (Some(Some(_)), Some(Some(_))) = (&local_otp_code, &sms) {
            errors.push("set only one of AUTH_LOCAL_OTP_CODE and AFRICAS_TALKING_API_KEY");
            return Err(errors);
        }
        match (
            db,
            bind_addr,
            auth_key,
            pin_pepper,
            local_otp_code,
            sms,
            trusted_proxies,
            recorded_tenders,
            guest_web_origin,
        ) {
            (
                Some(db),
                Some(bind_addr),
                Some(auth_key),
                Some(pin_pepper),
                Some(local_otp_code),
                Some(sms),
                Some(trusted_proxies),
                Some(recorded_tenders),
                Some(guest_web_origin),
            ) => Ok(Self {
                db,
                bind_addr,
                auth_key,
                pin_pepper,
                local_otp_code,
                sms,
                serve_docs: serve_docs(env),
                trusted_proxies,
                recorded_tenders,
                guest_web_origin,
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

fn pin_pepper(env: &impl Env) -> Result<PinPepper, ConfigError> {
    let raw = env
        .var("PIN_PEPPER")?
        .ok_or_else(|| ConfigError::new("PIN_PEPPER is required"))?;
    let bytes = STANDARD
        .decode(raw.trim())
        .ok()
        .filter(|bytes| PinPepper::new(bytes).is_ok())
        .ok_or_else(|| ConfigError::new("PIN_PEPPER must be base64 of 32 to 64 random bytes"))?;
    let auth_key = env.var("AUTH_HASH_KEY")?;
    if auth_key.and_then(|key| STANDARD.decode(key.trim()).ok()) == Some(bytes.clone()) {
        return Err(ConfigError::new(
            "PIN_PEPPER must differ from AUTH_HASH_KEY",
        ));
    }
    PinPepper::new(&bytes)
        .map_err(|_| ConfigError::new("PIN_PEPPER must be base64 of 32 to 64 random bytes"))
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

fn recorded_tenders(env: &impl Env) -> Result<bool, ConfigError> {
    match env.var("POS_RECORDED_TENDERS")?.as_deref().map(str::trim) {
        None => Ok(false),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(_) => Err(ConfigError::new(
            "POS_RECORDED_TENDERS must be true or false",
        )),
    }
}

/// One origin, written exactly as a browser sends it in `Origin`: anything
/// else would never match, or would let more than the web app in.
fn guest_web_origin(env: &impl Env) -> Result<Option<HeaderValue>, ConfigError> {
    let Some(raw) = env.var("GUEST_WEB_ORIGIN")? else {
        return Ok(None);
    };
    let own_machine = serve_docs(env)
        && raw.strip_prefix("http://").is_some_and(|host| {
            let name = host.split(':').next();
            matches!(name, Some("localhost" | "127.0.0.1")) && is_host(host)
        });
    let https = raw
        .strip_prefix("https://")
        .is_some_and(|host| is_host(host) && !host.ends_with(":443"));
    if !(https || own_machine) {
        return Err(ConfigError::new(
            "GUEST_WEB_ORIGIN must be one address such as https://menu.example.com: https, lower case, no path (http://localhost only when SCANPAY_ENV is local or dev)",
        ));
    }
    HeaderValue::from_str(&raw)
        .map(Some)
        .map_err(|_| ConfigError::new("GUEST_WEB_ORIGIN must be one address"))
}

/// A lower-case host name or IPv4 address, with an optional port.
fn is_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    let label = |label: &str| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    name.split('.').all(label)
        && port.is_none_or(|port| {
            !port.starts_with('0') && !port.starts_with('+') && port.parse::<u16>().is_ok()
        })
}

fn trusted_proxies(env: &impl Env) -> Result<TrustedProxies, ConfigError> {
    if env.var("API_TRUSTED_PROXY")?.is_some() {
        return Err(ConfigError::new(
            "API_TRUSTED_PROXY is replaced by API_TRUSTED_PROXIES (addresses or CIDR ranges, comma-separated)",
        ));
    }
    match env.var("API_TRUSTED_PROXIES")? {
        None => Ok(TrustedProxies::default()),
        Some(raw) => TrustedProxies::parse(&raw).map_err(|err| ConfigError::new(err.to_string())),
    }
}

/// An unreadable `SCANPAY_ENV` is reported by `DbConfig`; here it serves
/// nothing.
fn serve_docs(env: &impl Env) -> bool {
    matches!(
        Deployment::from_env(env),
        Ok(Some(Deployment::Local | Deployment::Dev))
    )
}

/// The sandbox reaches only Africa's Talking's simulator, so production
/// refuses username `sandbox`: nobody would ever receive a code.
fn sms_account(env: &impl Env) -> Result<Option<Account>, ConfigError> {
    let key = env.var("AFRICAS_TALKING_API_KEY")?;
    let username = env.var("AFRICAS_TALKING_USERNAME")?;
    let sender_id = env.var("AFRICAS_TALKING_SENDER_ID")?;
    let Some(key) = key else {
        return match (username, sender_id) {
            (None, None) => Ok(None),
            (Some(_), _) => Err(ConfigError::new(
                "AFRICAS_TALKING_API_KEY is required with AFRICAS_TALKING_USERNAME",
            )),
            (None, Some(_)) => Err(ConfigError::new(
                "AFRICAS_TALKING_API_KEY is required with AFRICAS_TALKING_SENDER_ID",
            )),
        };
    };
    let username = username.map(|u| u.trim().to_owned()).ok_or_else(|| {
        ConfigError::new(
            "AFRICAS_TALKING_USERNAME is required with AFRICAS_TALKING_API_KEY: sandbox, or your live app's username",
        )
    })?;
    let account = Account {
        username,
        api_key: ApiKey::new(&key)
            .map_err(|_| ConfigError::new("AFRICAS_TALKING_API_KEY must not be empty"))?,
        sender_id: sender_id.map(|s| s.trim().to_owned()),
    };
    if account.is_sandbox() && Deployment::from_env(env)? == Some(Deployment::Production) {
        return Err(ConfigError::new(
            "AFRICAS_TALKING_USERNAME=sandbox is refused when SCANPAY_ENV=production",
        ));
    }
    Ok(Some(account))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// base64 of 32 bytes of 0x01.
    const KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";
    /// base64 of 32 bytes of 0x02.
    const PEPPER: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";

    fn env<'a>(extra: &[(&'a str, &'a str)]) -> HashMap<&'a str, &'a str> {
        let mut env = HashMap::from([
            ("DATABASE_URL", "postgres://u:p@127.0.0.1/scanpay"),
            ("AUTH_HASH_KEY", KEY),
            ("PIN_PEPPER", PEPPER),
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
    fn v32_the_guest_web_app_is_one_https_address_and_none_by_default() {
        let origin = |vars: &[(&'static str, &'static str)]| {
            ApiConfig::from_env(&env(vars)).map(|config| config.guest_web_origin)
        };
        assert_eq!(origin(&[]).unwrap(), None);
        for good in ["https://menu.example.com", "https://menu.example.com:8443"] {
            let set = origin(&[("GUEST_WEB_ORIGIN", good)]).unwrap();
            assert_eq!(set.unwrap(), good);
        }
        let bad = [
            "*",
            "null",
            "menu.example.com",
            "https://",
            "https://*.example.com",
            "https://menu.example.com/",
            "https://menu.example.com/app",
            "https://menu.example.com?x",
            "https://Menu.example.com",
            "https://u:p@menu.example.com",
            "https://menu.example.com:443",
            "https://a.example.com,https://b.example.com",
            "http://menu.example.com",
            "http://localhost:5173",
        ];
        for bad in bad {
            let err = origin(&[("GUEST_WEB_ORIGIN", bad)]).unwrap_err();
            assert_eq!(err.problems().len(), 1, "{bad}");
            assert!(err.problems()[0].starts_with("GUEST_WEB_ORIGIN must be"));
        }
        // A developer's own machine, over plain HTTP.
        for (deployment, allowed) in [
            ("local", true),
            ("dev", true),
            ("staging", false),
            ("production", false),
        ] {
            let vars = [
                ("SCANPAY_ENV", deployment),
                ("GUEST_WEB_ORIGIN", "http://localhost:5173"),
            ];
            assert_eq!(origin(&vars).is_ok(), allowed, "{deployment}");
        }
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
                "PIN_PEPPER is required",
            ]
        );
    }

    #[test]
    fn the_pin_pepper_is_base64_of_32_to_64_bytes_its_own_and_never_echoed() {
        let short = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAg=="; // 31 bytes
        let long = STANDARD.encode([2u8; 65]);
        for bad in [short, long.as_str(), "not base64!"] {
            let err = ApiConfig::from_env(&env(&[("PIN_PEPPER", bad)])).unwrap_err();
            assert_eq!(
                err.problems(),
                ["PIN_PEPPER must be base64 of 32 to 64 random bytes"]
            );
            assert!(!err.to_string().contains(bad));
        }
        let err = ApiConfig::from_env(&env(&[("PIN_PEPPER", KEY)])).unwrap_err();
        assert_eq!(
            err.problems(),
            ["PIN_PEPPER must differ from AUTH_HASH_KEY"]
        );
        assert!(!err.to_string().contains(KEY));
        assert!(!format!("{:?}", ApiConfig::from_env(&env(&[])).unwrap()).contains(PEPPER));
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

    #[test]
    fn the_docs_are_served_only_in_local_and_dev() {
        for (deployment, served) in [
            (Some("local"), true),
            (Some("dev"), true),
            (Some("staging"), false),
            (Some("production"), false),
            (None, false),
        ] {
            let vars: Vec<_> = deployment.map(|d| ("SCANPAY_ENV", d)).into_iter().collect();
            let config = ApiConfig::from_env(&env(&vars)).unwrap();
            assert_eq!(config.serve_docs, served, "{deployment:?}");
        }
    }

    #[test]
    fn trusted_proxies_are_off_unless_named_and_must_be_addresses_or_ranges() {
        let none = ApiConfig::from_env(&env(&[])).unwrap();
        assert_eq!(none.trusted_proxies, TrustedProxies::default());
        let config = ApiConfig::from_env(&env(&[(
            "API_TRUSTED_PROXIES",
            " 172.16.0.0/12, 10.0.0.5 ",
        )]))
        .unwrap();
        assert_eq!(
            config.trusted_proxies,
            TrustedProxies::parse("172.16.0.0/12,10.0.0.5").unwrap()
        );
        let err = ApiConfig::from_env(&env(&[("API_TRUSTED_PROXIES", "proxy.local")])).unwrap_err();
        assert!(err.to_string().contains("API_TRUSTED_PROXIES"), "{err}");
    }

    #[test]
    fn v25_recorded_and_split_tenders_are_off_unless_switched_on() {
        let off = ApiConfig::from_env(&env(&[])).unwrap();
        assert!(!off.recorded_tenders);
        for (value, expected) in [("true", true), ("false", false), (" true ", true)] {
            let config = ApiConfig::from_env(&env(&[("POS_RECORDED_TENDERS", value)])).unwrap();
            assert_eq!(config.recorded_tenders, expected, "{value:?}");
        }
        // Nothing but the two words counts: a typo never turns it on or off.
        for value in ["1", "yes", "on", "TRUE"] {
            let err = ApiConfig::from_env(&env(&[("POS_RECORDED_TENDERS", value)])).unwrap_err();
            assert!(
                err.to_string().contains("POS_RECORDED_TENDERS"),
                "{value:?}: {err}"
            );
        }
    }

    #[test]
    fn the_old_single_proxy_setting_is_refused() {
        let err = ApiConfig::from_env(&env(&[("API_TRUSTED_PROXY", "10.0.0.5")])).unwrap_err();
        assert!(
            err.to_string()
                .contains("API_TRUSTED_PROXY is replaced by API_TRUSTED_PROXIES"),
            "{err}"
        );
    }

    const SECRET: &str = "atsk_secret_value";

    #[test]
    fn africas_talking_sandbox_or_live_is_read_and_the_key_never_echoed() {
        for deployment in [None, Some("local"), Some("dev"), Some("staging")] {
            let mut vars = vec![
                ("AFRICAS_TALKING_API_KEY", SECRET),
                ("AFRICAS_TALKING_USERNAME", "sandbox"),
            ];
            vars.extend(deployment.map(|d| ("SCANPAY_ENV", d)));
            let config = ApiConfig::from_env(&env(&vars)).unwrap();
            let sms = config.sms.as_ref().unwrap();
            assert!(sms.is_sandbox(), "{deployment:?}");
            assert_eq!(sms.sender_id, None);
            assert!(!format!("{config:?}").contains(SECRET));
        }
        assert!(ApiConfig::from_env(&env(&[])).unwrap().sms.is_none());

        for deployment in [Some("local"), Some("production")] {
            let mut vars = vec![
                ("AFRICAS_TALKING_API_KEY", SECRET),
                ("AFRICAS_TALKING_USERNAME", " scanpay "),
                ("AFRICAS_TALKING_SENDER_ID", "SCANPAY"),
            ];
            vars.extend(deployment.map(|d| ("SCANPAY_ENV", d)));
            let sms = ApiConfig::from_env(&env(&vars)).unwrap().sms.unwrap();
            assert!(!sms.is_sandbox());
            assert_eq!(sms.username, "scanpay");
            assert_eq!(sms.sender_id.as_deref(), Some("SCANPAY"));
        }
    }

    #[test]
    fn the_sandbox_is_refused_in_production() {
        let err = ApiConfig::from_env(&env(&[
            ("SCANPAY_ENV", "production"),
            ("AFRICAS_TALKING_API_KEY", SECRET),
            ("AFRICAS_TALKING_USERNAME", "sandbox"),
        ]))
        .unwrap_err();
        assert_eq!(
            err.problems(),
            ["AFRICAS_TALKING_USERNAME=sandbox is refused when SCANPAY_ENV=production"]
        );
        assert!(!err.to_string().contains(SECRET));
    }

    #[test]
    fn the_key_and_username_come_together() {
        let err = ApiConfig::from_env(&env(&[("AFRICAS_TALKING_API_KEY", SECRET)])).unwrap_err();
        assert_eq!(
            err.problems(),
            [
                "AFRICAS_TALKING_USERNAME is required with AFRICAS_TALKING_API_KEY: sandbox, or your live app's username"
            ]
        );
        assert!(!err.to_string().contains(SECRET));
        for (name, value) in [
            ("AFRICAS_TALKING_USERNAME", "sandbox"),
            ("AFRICAS_TALKING_SENDER_ID", "SCANPAY"),
        ] {
            let err = ApiConfig::from_env(&env(&[(name, value)])).unwrap_err();
            assert_eq!(
                err.problems(),
                [format!("AFRICAS_TALKING_API_KEY is required with {name}")]
            );
        }
        // Blank means unset, as for every other variable (`Env::var`).
        let config = ApiConfig::from_env(&env(&[("AFRICAS_TALKING_API_KEY", "  ")])).unwrap();
        assert!(config.sms.is_none());
    }

    #[test]
    fn a_fixed_local_code_and_africas_talking_are_not_set_together() {
        let err = ApiConfig::from_env(&env(&[
            ("SCANPAY_ENV", "local"),
            ("AUTH_LOCAL_OTP_CODE", "123456"),
            ("AFRICAS_TALKING_API_KEY", SECRET),
            ("AFRICAS_TALKING_USERNAME", "sandbox"),
        ]))
        .unwrap_err();
        assert_eq!(
            err.problems(),
            ["set only one of AUTH_LOCAL_OTP_CODE and AFRICAS_TALKING_API_KEY"]
        );
    }
}
