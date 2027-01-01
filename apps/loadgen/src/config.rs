//! The run's settings, from `LOADGEN_*` variables.

use std::{path::PathBuf, time::Duration};

use scanpay_config::{ConfigError, Env};
use uuid::Uuid;

/// How the tool signs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    /// Request a code for `phone`, then verify `code`: a local API with
    /// `AUTH_LOCAL_OTP_CODE`.
    FixedCode { phone: String, code: String },
    /// Refresh a session whose refresh token is in this file; the rotated
    /// token is written back to it.
    RefreshTokenFile(PathBuf),
}

/// What the terminals do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Cash sales, in a Retail organization.
    Retail,
    /// Takeaway orders, sent to the kitchen, billed and paid in cash, in a
    /// Restaurant organization.
    Restaurant,
}

impl Flow {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retail => "retail",
            Self::Restaurant => "restaurant",
        }
    }

    /// Requests one terminal makes per cycle, on average. Retail: a sale, its
    /// tender and its receipt, plus a reprint and a catalogue read every
    /// tenth cycle. Restaurant: an order, two lines, a kitchen ticket, a bill,
    /// its tender and its receipt, plus a reprint, a menu read and the unpaid
    /// bills every tenth.
    fn requests_per_cycle(self) -> f64 {
        match self {
            Self::Retail => 3.2,
            Self::Restaurant => 7.3,
        }
    }

    /// The unhurried pace each keeps to unless told otherwise.
    fn default_interval_ms(self) -> u32 {
        match self {
            Self::Retail => 2_000,
            Self::Restaurant => 5_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadConfig {
    pub flow: Flow,
    /// Without a trailing slash.
    pub base_url: String,
    pub sign_in: SignIn,
    /// An organization the signed-in person owns; unset accepts the
    /// business ScanPay staff registered for their phone.
    pub organization: Option<Uuid>,
    pub terminals: u32,
    pub cycles: u32,
    pub interval: Duration,
    pub out: PathBuf,
}

/// The steady reads beside the terminals' cycles, a minute: the owner's sales
/// list, or a kitchen screen on the first terminal reading the feed.
pub const STEADY_READS_PER_MINUTE: f64 = 12.0;
/// Planned rates stay this far under the accepted quotas (120 a minute per
/// terminal, 1,200 per organization), so the run measures latency, not
/// the limiter.
pub const MAX_PER_TERMINAL_PER_MINUTE: f64 = 100.0;
pub const MAX_PER_ORGANIZATION_PER_MINUTE: f64 = 1_000.0;

impl LoadConfig {
    pub fn from_env(env: &impl Env) -> Result<Self, ConfigError> {
        let mut problems = ConfigError::default();

        let flow = match problems.absorb(env.var("LOADGEN_FLOW")).flatten() {
            None => Flow::Retail,
            Some(raw) => match raw.trim() {
                "retail" => Flow::Retail,
                "restaurant" => Flow::Restaurant,
                _ => {
                    problems.push("LOADGEN_FLOW must be retail or restaurant");
                    Flow::Retail
                }
            },
        };

        let base_url = match problems.absorb(env.var("LOADGEN_BASE_URL")).flatten() {
            None => {
                problems.push("LOADGEN_BASE_URL is required");
                None
            }
            Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
                Some(url.trim().trim_end_matches('/').to_owned())
            }
            Some(_) => {
                problems.push("LOADGEN_BASE_URL must start with http:// or https://");
                None
            }
        };

        let phone = problems.absorb(env.var("LOADGEN_PHONE")).flatten();
        let code = problems.absorb(env.var("LOADGEN_OTP_CODE")).flatten();
        let file = problems
            .absorb(env.var("LOADGEN_REFRESH_TOKEN_FILE"))
            .flatten();
        if let Some(code) = &code
            && !(code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()))
        {
            problems.push("LOADGEN_OTP_CODE must be six digits");
        }
        if phone.is_some() != code.is_some() {
            problems.push("LOADGEN_PHONE and LOADGEN_OTP_CODE go together");
        }
        let sign_in = match (phone, code, file) {
            (Some(_), _, Some(_)) | (_, Some(_), Some(_)) => {
                problems.push(
                    "set either LOADGEN_PHONE and LOADGEN_OTP_CODE or LOADGEN_REFRESH_TOKEN_FILE, not both",
                );
                None
            }
            (Some(phone), Some(code), None) => Some(SignIn::FixedCode { phone, code }),
            (None, None, Some(file)) => Some(SignIn::RefreshTokenFile(PathBuf::from(file))),
            (None, None, None) => {
                problems
                    .push("set LOADGEN_PHONE and LOADGEN_OTP_CODE, or LOADGEN_REFRESH_TOKEN_FILE");
                None
            }
            _ => None,
        };

        let organization = match problems
            .absorb(env.var("LOADGEN_ORGANIZATION_ID"))
            .flatten()
        {
            None => None,
            Some(raw) => match raw.trim().parse() {
                Ok(id) => Some(id),
                Err(_) => {
                    problems.push("LOADGEN_ORGANIZATION_ID must be a UUID");
                    None
                }
            },
        };

        let terminals = ranged(env, &mut problems, "LOADGEN_TERMINALS", 4, 1, 20);
        let cycles = ranged(env, &mut problems, "LOADGEN_CYCLES", 25, 1, 10_000);
        let interval = ranged(
            env,
            &mut problems,
            "LOADGEN_INTERVAL_MS",
            flow.default_interval_ms(),
            500,
            600_000,
        );
        let out = problems
            .absorb(env.var("LOADGEN_OUT"))
            .flatten()
            .map_or_else(|| PathBuf::from("target/perf/baseline.md"), PathBuf::from);

        let config = match (base_url, sign_in, terminals, cycles, interval) {
            (Some(base_url), Some(sign_in), Some(terminals), Some(cycles), Some(interval)) => {
                Some(LoadConfig {
                    flow,
                    base_url,
                    sign_in,
                    organization,
                    terminals,
                    cycles,
                    interval: Duration::from_millis(u64::from(interval)),
                    out,
                })
            }
            _ => None,
        };
        if let Some(config) = &config {
            let (terminal, organization) = config.planned_rates();
            if terminal > MAX_PER_TERMINAL_PER_MINUTE {
                problems.push(format!(
                    "a terminal would send {terminal:.0} requests a minute; keep it at most \
                     {MAX_PER_TERMINAL_PER_MINUTE:.0} (raise LOADGEN_INTERVAL_MS)"
                ));
            }
            if organization > MAX_PER_ORGANIZATION_PER_MINUTE {
                problems.push(format!(
                    "the organization would send {organization:.0} requests a minute; keep it at \
                     most {MAX_PER_ORGANIZATION_PER_MINUTE:.0} (fewer terminals or a longer interval)"
                ));
            }
        }
        match config {
            Some(config) if problems.is_empty() => Ok(config),
            _ => Err(problems),
        }
    }

    /// Planned requests a minute: (the busiest terminal, the organization).
    pub fn planned_rates(&self) -> (f64, f64) {
        let cycles_per_minute = 60_000.0 / self.interval.as_millis() as f64;
        let terminal = self.flow.requests_per_cycle() * cycles_per_minute;
        let organization = terminal * f64::from(self.terminals) + STEADY_READS_PER_MINUTE;
        // The kitchen screen reads with the first terminal's token.
        let busiest = match self.flow {
            Flow::Retail => terminal,
            Flow::Restaurant => terminal + STEADY_READS_PER_MINUTE,
        };
        (busiest, organization)
    }
}

/// A whole number in `min..=max`, or `default` when unset.
fn ranged(
    env: &impl Env,
    problems: &mut ConfigError,
    key: &str,
    default: u32,
    min: u32,
    max: u32,
) -> Option<u32> {
    let expected = format!("a whole number from {min} to {max}");
    match problems.absorb(scanpay_config::optional(env, key, default, &expected)) {
        Some(n) if (min..=max).contains(&n) => Some(n),
        Some(_) => {
            problems.push(format!("{key} must be {expected}"));
            None
        }
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn local() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("LOADGEN_BASE_URL", "http://127.0.0.1:3100/"),
            ("LOADGEN_PHONE", "+260970099001"),
            ("LOADGEN_OTP_CODE", "123456"),
        ])
    }

    fn problems(env: HashMap<&'static str, &'static str>) -> Vec<String> {
        LoadConfig::from_env(&env).unwrap_err().problems().to_vec()
    }

    #[test]
    fn defaults_are_four_terminals_25_cycles_every_two_seconds() {
        let config = LoadConfig::from_env(&local()).unwrap();
        assert_eq!(
            config,
            LoadConfig {
                flow: Flow::Retail,
                base_url: "http://127.0.0.1:3100".to_owned(),
                sign_in: SignIn::FixedCode {
                    phone: "+260970099001".to_owned(),
                    code: "123456".to_owned(),
                },
                organization: None,
                terminals: 4,
                cycles: 25,
                interval: Duration::from_secs(2),
                out: PathBuf::from("target/perf/baseline.md"),
            }
        );
    }

    #[test]
    fn a_refresh_token_file_and_an_organization_can_be_given() {
        let env = HashMap::from([
            ("LOADGEN_BASE_URL", "https://staging.example"),
            ("LOADGEN_REFRESH_TOKEN_FILE", "C:/tmp/owner.refresh"),
            (
                "LOADGEN_ORGANIZATION_ID",
                "0193f6a0-0000-7000-8000-000000000001",
            ),
            ("LOADGEN_TERMINALS", "2"),
            ("LOADGEN_CYCLES", "10"),
            ("LOADGEN_INTERVAL_MS", "3000"),
            ("LOADGEN_OUT", "out.md"),
        ]);
        let config = LoadConfig::from_env(&env).unwrap();
        assert_eq!(
            config.sign_in,
            SignIn::RefreshTokenFile("C:/tmp/owner.refresh".into())
        );
        assert_eq!(
            config.organization,
            Some("0193f6a0-0000-7000-8000-000000000001".parse().unwrap())
        );
        assert_eq!((config.terminals, config.cycles), (2, 10));
        assert_eq!(config.interval, Duration::from_secs(3));
        assert_eq!(config.out, PathBuf::from("out.md"));
    }

    #[test]
    fn a_restaurant_run_keeps_its_own_pace_under_the_quotas() {
        let mut env = local();
        env.insert("LOADGEN_FLOW", "restaurant");
        let config = LoadConfig::from_env(&env).unwrap();
        assert_eq!(config.flow, Flow::Restaurant);
        assert_eq!(config.interval, Duration::from_secs(5));
        // 7.3 a cycle, 12 cycles a minute, and the kitchen screen's 12 reads.
        let (terminal, organization) = config.planned_rates();
        assert!((terminal - 99.6).abs() < 1e-9, "{terminal}");
        assert!((organization - 362.4).abs() < 1e-9, "{organization}");

        env.insert("LOADGEN_INTERVAL_MS", "4000");
        assert!(
            problems(env.clone())
                .iter()
                .any(|p| p.starts_with("a terminal would send 122 requests"))
        );
        env.insert("LOADGEN_FLOW", "transit");
        assert!(problems(env).contains(&"LOADGEN_FLOW must be retail or restaurant".to_owned()));
    }

    #[test]
    fn every_problem_is_reported_together() {
        let env = HashMap::from([
            ("LOADGEN_BASE_URL", "ftp://x"),
            ("LOADGEN_OTP_CODE", "12345"),
            ("LOADGEN_ORGANIZATION_ID", "nope"),
            ("LOADGEN_TERMINALS", "0"),
            ("LOADGEN_CYCLES", "many"),
            ("LOADGEN_INTERVAL_MS", "10"),
        ]);
        let problems = problems(env);
        for expected in [
            "LOADGEN_BASE_URL must start with http:// or https://",
            "LOADGEN_OTP_CODE must be six digits",
            "LOADGEN_PHONE and LOADGEN_OTP_CODE go together",
            "LOADGEN_ORGANIZATION_ID must be a UUID",
            "LOADGEN_TERMINALS must be a whole number from 1 to 20",
            "LOADGEN_CYCLES must be a whole number from 1 to 10000",
            "LOADGEN_INTERVAL_MS must be a whole number from 500 to 600000",
        ] {
            assert!(
                problems.iter().any(|p| p == expected),
                "{expected} in {problems:?}"
            );
        }
    }

    #[test]
    fn exactly_one_way_to_sign_in() {
        let mut env = local();
        env.insert("LOADGEN_REFRESH_TOKEN_FILE", "x");
        assert!(problems(env).contains(
            &"set either LOADGEN_PHONE and LOADGEN_OTP_CODE or LOADGEN_REFRESH_TOKEN_FILE, not both"
                .to_owned()
        ));
        let none = HashMap::from([("LOADGEN_BASE_URL", "http://x")]);
        assert!(problems(none).contains(
            &"set LOADGEN_PHONE and LOADGEN_OTP_CODE, or LOADGEN_REFRESH_TOKEN_FILE".to_owned()
        ));
    }

    #[test]
    fn the_planned_rate_stays_under_the_accepted_quotas() {
        let config = LoadConfig::from_env(&local()).unwrap();
        assert_eq!(config.planned_rates(), (96.0, 396.0));

        let mut fast = local();
        fast.insert("LOADGEN_INTERVAL_MS", "1000");
        assert!(
            problems(fast).contains(
                &"a terminal would send 192 requests a minute; keep it at most 100 \
              (raise LOADGEN_INTERVAL_MS)"
                    .to_owned()
            )
        );

        let mut wide = local();
        wide.insert("LOADGEN_TERMINALS", "20");
        wide.insert("LOADGEN_INTERVAL_MS", "3500");
        assert!(problems(wide).iter().any(|p| p.starts_with(
            "the organization would send 1109 requests a minute; keep it at most 1000"
        )));
    }
}
