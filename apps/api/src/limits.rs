//! Request limits per user, per device and per organization (05 §1, §4).
//!
//! Every authenticated request counts once against each of its keys, in a
//! fixed window: a user's access token against the user and, once an
//! organization is selected, the organization; a cashier token against its
//! device and its organization. A request over any one quota is refused with
//! `429 rate_limited` and a `Retry-After`, and a refused request counts
//! against nothing, so one runaway device can't use up its organization's
//! quota for everyone else.
//!
//! Sign-in (`POST /v1/auth/otp`, `/v1/auth/otp/verify`,
//! `/v1/sessions/refresh`) has no token yet, so it is counted per client
//! address (`crate::client`) and per step, in its own window: every request,
//! before its body is read. An IPv6 client counts by its /64, which one
//! client can fill with addresses at will.
//!
//! The counts are kept in this process's memory: each API instance counts
//! on its own, and a restart starts them again. They protect the service
//! from runaway clients; they are not a security boundary.
//! Ids and addresses are never logged; a refusal logs only which kind of
//! limit it hit.

use std::{
    collections::HashMap,
    hash::Hash,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    http::{HeaderMap, HeaderValue, StatusCode, header::RETRY_AFTER},
    response::Response,
};
use scanpay_tx::{Cashier, SignedIn};
use tracing::info;
use uuid::Uuid;

use crate::error::refuse;

/// Requests allowed per key in each window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quotas {
    pub per_user: u32,
    pub per_device: u32,
    pub per_organization: u32,
    pub window: Duration,
}

impl Quotas {
    /// Accepted by Mwapsam (owner), 19 Dec 2026.
    pub const ACCEPTED: Quotas = Quotas {
        per_user: 120,
        per_device: 120,
        per_organization: 1_200,
        window: Duration::from_secs(60),
    };
}

/// Past this many tracked keys, finished windows are dropped.
const PRUNE_ABOVE: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    User(Uuid),
    Device(Uuid),
    Organization(Uuid),
}

impl Key {
    fn kind(self) -> &'static str {
        match self {
            Key::User(_) => "user",
            Key::Device(_) => "device",
            Key::Organization(_) => "organization",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Window {
    started: Instant,
    count: u32,
}

/// A quota and its window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rule {
    limit: u32,
    window: Duration,
}

/// Fixed-window counts per key.
#[derive(Debug)]
struct Counts<K>(Mutex<HashMap<K, Window>>);

impl<K: Copy + Eq + Hash> Counts<K> {
    fn new() -> Self {
        Counts(Mutex::new(HashMap::new()))
    }

    /// Counts one request against every key, or none if any is at its
    /// quota; then the refusing key with the longest wait, and that wait.
    fn admit(&self, keys: &[(K, Rule)], now: Instant) -> Result<(), (K, Duration)> {
        // A panic elsewhere while holding the lock leaves only counts behind.
        let mut windows = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let elapsed = |window: &Window| now.saturating_duration_since(window.started);
        let mut refused: Option<(K, Duration)> = None;
        for &(key, rule) in keys {
            let Some(window) = windows.get(&key).filter(|w| elapsed(w) < rule.window) else {
                continue;
            };
            if window.count >= rule.limit {
                let wait = rule.window - elapsed(window);
                if refused.is_none_or(|(_, earlier)| wait > earlier) {
                    refused = Some((key, wait));
                }
            }
        }
        if let Some(refused) = refused {
            return Err(refused);
        }
        if windows.len() > PRUNE_ABOVE {
            // Every window here is at most an hour long.
            windows.retain(|_, window| elapsed(window) < Duration::from_secs(3_600));
        }
        for &(key, rule) in keys {
            let window = windows.entry(key).or_insert(Window {
                started: now,
                count: 0,
            });
            if elapsed(window) >= rule.window {
                *window = Window {
                    started: now,
                    count: 0,
                };
            }
            window.count += 1;
        }
        Ok(())
    }
}

/// Shared by every route; cloning shares the counts.
#[derive(Debug, Clone)]
pub struct Limits(Arc<Inner>);

#[derive(Debug)]
struct Inner {
    quotas: Quotas,
    counts: Counts<Key>,
}

/// Which limit refused a request, and how long until it admits one again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refused {
    kind: &'static str,
    retry_after: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits::new(Quotas::ACCEPTED)
    }
}

impl Limits {
    /// For tests of other behaviour: no request is ever refused.
    #[cfg(test)]
    pub fn unlimited() -> Self {
        Limits::new(Quotas {
            per_user: u32::MAX,
            per_device: u32::MAX,
            per_organization: u32::MAX,
            window: Duration::from_secs(60),
        })
    }

    pub fn new(quotas: Quotas) -> Self {
        Limits(Arc::new(Inner {
            quotas,
            counts: Counts::new(),
        }))
    }

    /// A request made with a user's access token.
    pub fn member(&self, headers: &HeaderMap, signed_in: &SignedIn) -> Result<(), Box<Response>> {
        let user = Key::User(signed_in.user_id());
        let result = match signed_in.organization() {
            Some(member) => self.admit(
                &[user, Key::Organization(member.organization_id().as_uuid())],
                Instant::now(),
            ),
            None => self.admit(&[user], Instant::now()),
        };
        result.map_err(|refused| Box::new(too_many(headers, refused)))
    }

    /// A POS request made with a cashier token.
    pub fn cashier(&self, headers: &HeaderMap, cashier: &Cashier) -> Result<(), Box<Response>> {
        self.admit(
            &[
                Key::Device(cashier.device_id()),
                Key::Organization(cashier.organization_id().as_uuid()),
            ],
            Instant::now(),
        )
        .map_err(|refused| Box::new(too_many(headers, refused)))
    }

    fn rule(&self, key: Key) -> Rule {
        let quotas = &self.0.quotas;
        let limit = match key {
            Key::User(_) => quotas.per_user,
            Key::Device(_) => quotas.per_device,
            Key::Organization(_) => quotas.per_organization,
        };
        Rule {
            limit,
            window: quotas.window,
        }
    }

    /// Counts one request against every key, or none if any is at its quota.
    fn admit(&self, keys: &[Key], now: Instant) -> Result<(), Refused> {
        let keys: Vec<(Key, Rule)> = keys.iter().map(|&key| (key, self.rule(key))).collect();
        self.0
            .counts
            .admit(&keys, now)
            .map_err(|(key, retry_after)| Refused {
                kind: key.kind(),
                retry_after,
            })
    }
}

/// A sign-in step, counted separately per client address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignInStep {
    RequestCode,
    VerifyCode,
    Refresh,
    /// A shared till with no token: a challenge, its sign-in list, or a
    /// PIN sign-in (slice 1).
    Till,
}

/// Sign-in requests allowed per client address in each window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignInQuotas {
    pub request_code: u32,
    pub verify_code: u32,
    pub refresh: u32,
    pub till: u32,
    pub window: Duration,
}

impl SignInQuotas {
    /// Accepted by Mwapsam (owner), 19 Dec 2026.
    pub const ACCEPTED: SignInQuotas = SignInQuotas {
        request_code: 30,
        verify_code: 60,
        refresh: 120,
        // Proposed (slice 1, 27 Dec 2026): a PIN sign-in is three requests,
        // and a shop's tills may share one address.
        till: 240,
        window: Duration::from_secs(600),
    };
}

/// Sign-in limits per client address; cloning shares the counts.
#[derive(Debug, Clone)]
pub struct SignInLimits(Arc<SignInInner>);

#[derive(Debug)]
struct SignInInner {
    quotas: SignInQuotas,
    counts: Counts<(SignInStep, IpAddr)>,
}

impl Default for SignInLimits {
    fn default() -> Self {
        SignInLimits::new(SignInQuotas::ACCEPTED)
    }
}

impl SignInLimits {
    pub fn new(quotas: SignInQuotas) -> Self {
        SignInLimits(Arc::new(SignInInner {
            quotas,
            counts: Counts::new(),
        }))
    }

    /// For tests of other behaviour: no request is ever refused.
    #[cfg(test)]
    pub fn unlimited() -> Self {
        SignInLimits::new(SignInQuotas {
            request_code: u32::MAX,
            verify_code: u32::MAX,
            refresh: u32::MAX,
            till: u32::MAX,
            window: Duration::from_secs(600),
        })
    }

    /// One sign-in request from `address`.
    pub fn admit(
        &self,
        headers: &HeaderMap,
        step: SignInStep,
        address: IpAddr,
    ) -> Result<(), Box<Response>> {
        self.check(step, address, Instant::now())
            .map_err(|retry_after| {
                Box::new(too_many(
                    headers,
                    Refused {
                        kind: "address",
                        retry_after,
                    },
                ))
            })
    }

    fn check(&self, step: SignInStep, address: IpAddr, now: Instant) -> Result<(), Duration> {
        let quotas = &self.0.quotas;
        let limit = match step {
            SignInStep::RequestCode => quotas.request_code,
            SignInStep::VerifyCode => quotas.verify_code,
            SignInStep::Refresh => quotas.refresh,
            SignInStep::Till => quotas.till,
        };
        let rule = Rule {
            limit,
            window: quotas.window,
        };
        self.0
            .counts
            .admit(&[((step, counted_as(address)), rule)], now)
            .map_err(|(_, retry_after)| retry_after)
    }
}

/// What a guest's request counts against (V32, M3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum GuestKey {
    Address(IpAddr),
    Code(Uuid),
    Phone(Uuid),
}

/// Guests' requests allowed per key in each window. A venue's guests may all
/// share its Wi-Fi's one address, and a table's its code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestQuotas {
    pub per_address: u32,
    pub per_code: u32,
    pub per_phone: u32,
    pub window: Duration,
}

impl GuestQuotas {
    /// M3, approved by Mwapsam 2 Jan 2027.
    pub const APPROVED: GuestQuotas = GuestQuotas {
        per_address: 600,
        per_code: 120,
        per_phone: 30,
        window: Duration::from_secs(60),
    };
}

/// Guests' limits; cloning shares the counts.
#[derive(Debug, Clone)]
pub struct GuestLimits(Arc<GuestInner>);

#[derive(Debug)]
struct GuestInner {
    quotas: GuestQuotas,
    counts: Counts<GuestKey>,
}

impl Default for GuestLimits {
    fn default() -> Self {
        GuestLimits::new(GuestQuotas::APPROVED)
    }
}

impl GuestLimits {
    pub fn new(quotas: GuestQuotas) -> Self {
        GuestLimits(Arc::new(GuestInner {
            quotas,
            counts: Counts::new(),
        }))
    }

    /// Any request, before its code or token is looked up.
    pub fn address(&self, headers: &HeaderMap, address: IpAddr) -> Result<(), Box<Response>> {
        self.admit(headers, GuestKey::Address(counted_as(address)))
    }

    /// One that presented a working code.
    pub fn code(&self, headers: &HeaderMap, code: Uuid) -> Result<(), Box<Response>> {
        self.admit(headers, GuestKey::Code(code))
    }

    /// One from a phone that has ordered.
    pub fn phone(&self, headers: &HeaderMap, phone: Uuid) -> Result<(), Box<Response>> {
        self.admit(headers, GuestKey::Phone(phone))
    }

    fn admit(&self, headers: &HeaderMap, key: GuestKey) -> Result<(), Box<Response>> {
        let quotas = &self.0.quotas;
        let (limit, kind) = match key {
            GuestKey::Address(_) => (quotas.per_address, "guest_address"),
            GuestKey::Code(_) => (quotas.per_code, "guest_code"),
            GuestKey::Phone(_) => (quotas.per_phone, "guest_phone"),
        };
        let rule = Rule {
            limit,
            window: quotas.window,
        };
        self.0
            .counts
            .admit(&[(key, rule)], Instant::now())
            .map_err(|(_, retry_after)| Box::new(too_many(headers, Refused { kind, retry_after })))
    }
}

/// The address a client is counted as: IPv4 as it is, IPv6 by its /64.
fn counted_as(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & (u128::MAX << 64))),
        v4 => v4,
    }
}

fn too_many(headers: &HeaderMap, refused: Refused) -> Response {
    info!(
        refusal = "rate_limited",
        limit = refused.kind,
        "request refused"
    );
    let mut response = refuse(
        headers,
        StatusCode::TOO_MANY_REQUESTS,
        "rate_limited",
        "too many requests; try again later",
    );
    // Whole seconds, rounded up, and never 0.
    let seconds = refused.retry_after.as_secs() + u64::from(refused.retry_after.subsec_nanos() > 0);
    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from(seconds.max(1)));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Quotas = Quotas {
        per_user: 3,
        per_device: 2,
        per_organization: 5,
        window: Duration::from_secs(60),
    };

    fn ids() -> (Key, Key, Key) {
        (
            Key::User(Uuid::now_v7()),
            Key::Device(Uuid::now_v7()),
            Key::Organization(Uuid::now_v7()),
        )
    }

    #[test]
    fn each_key_is_admitted_up_to_its_quota_then_refused() {
        let limits = Limits::new(SMALL);
        let (user, device, organization) = ids();
        let now = Instant::now();
        for _ in 0..3 {
            assert_eq!(limits.admit(&[user], now), Ok(()));
        }
        assert_eq!(limits.admit(&[user], now).unwrap_err().kind, "user");
        for _ in 0..2 {
            assert_eq!(limits.admit(&[device], now), Ok(()));
        }
        assert_eq!(limits.admit(&[device], now).unwrap_err().kind, "device");
        for _ in 0..5 {
            assert_eq!(limits.admit(&[organization], now), Ok(()));
        }
        assert_eq!(
            limits.admit(&[organization], now).unwrap_err().kind,
            "organization"
        );
    }

    #[test]
    fn a_refusal_says_how_long_until_the_window_ends() {
        let limits = Limits::new(SMALL);
        let (_, device, _) = ids();
        let start = Instant::now();
        limits.admit(&[device], start).unwrap();
        limits.admit(&[device], start).unwrap();
        let refused = limits
            .admit(&[device], start + Duration::from_secs(45))
            .unwrap_err();
        assert_eq!(refused.retry_after, Duration::from_secs(15));
    }

    #[test]
    fn a_new_window_admits_again() {
        let limits = Limits::new(SMALL);
        let (_, device, _) = ids();
        let start = Instant::now();
        limits.admit(&[device], start).unwrap();
        limits.admit(&[device], start).unwrap();
        assert!(limits.admit(&[device], start).is_err());
        assert_eq!(limits.admit(&[device], start + SMALL.window), Ok(()));
    }

    #[test]
    fn keys_are_counted_separately() {
        let limits = Limits::new(SMALL);
        let (_, first, _) = ids();
        let (_, second, _) = ids();
        let now = Instant::now();
        limits.admit(&[first], now).unwrap();
        limits.admit(&[first], now).unwrap();
        assert!(limits.admit(&[first], now).is_err());
        assert_eq!(limits.admit(&[second], now), Ok(()), "another device");
    }

    #[test]
    fn a_refused_request_counts_against_none_of_its_keys() {
        let limits = Limits::new(SMALL);
        let (_, device, organization) = ids();
        let (_, other_device, _) = ids();
        let now = Instant::now();
        limits.admit(&[device, organization], now).unwrap();
        limits.admit(&[device, organization], now).unwrap();
        // The device is at its quota: these are refused and leave the
        // organization's count at 2.
        for _ in 0..10 {
            assert_eq!(
                limits.admit(&[device, organization], now).unwrap_err().kind,
                "device"
            );
        }
        // Had the refusals counted, the organization would be at 12 of 5
        // and these would be refused too.
        for _ in 0..2 {
            assert_eq!(limits.admit(&[other_device, organization], now), Ok(()));
        }
        assert_eq!(
            limits
                .admit(&[other_device, organization], now)
                .unwrap_err()
                .kind,
            "device",
            "the other device is at its own quota; the organization is at 4 of 5"
        );
    }

    #[test]
    fn a_request_is_refused_when_any_one_of_its_keys_is_at_quota() {
        let limits = Limits::new(SMALL);
        let (user, _, organization) = ids();
        let (other_user, _, _) = ids();
        let now = Instant::now();
        for _ in 0..3 {
            limits.admit(&[user, organization], now).unwrap();
        }
        limits.admit(&[other_user, organization], now).unwrap();
        limits.admit(&[other_user, organization], now).unwrap();
        // The organization is at 5 now; the other user is only at 2.
        assert_eq!(
            limits
                .admit(&[other_user, organization], now)
                .unwrap_err()
                .kind,
            "organization"
        );
    }

    const FEW: SignInQuotas = SignInQuotas {
        request_code: 2,
        verify_code: 3,
        refresh: 4,
        till: 5,
        window: Duration::from_secs(600),
    };

    fn address(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn each_sign_in_step_has_its_own_quota_per_address() {
        let limits = SignInLimits::new(FEW);
        let now = Instant::now();
        let client = address("203.0.113.7");
        for (step, quota) in [
            (SignInStep::RequestCode, 2),
            (SignInStep::VerifyCode, 3),
            (SignInStep::Refresh, 4),
            (SignInStep::Till, 5),
        ] {
            for _ in 0..quota {
                assert_eq!(limits.check(step, client, now), Ok(()), "{step:?}");
            }
            assert!(limits.check(step, client, now).is_err(), "{step:?}");
        }
        assert_eq!(
            limits.check(SignInStep::RequestCode, address("203.0.113.8"), now),
            Ok(()),
            "another address"
        );
    }

    #[test]
    fn a_sign_in_refusal_waits_until_the_window_ends_and_a_new_window_admits() {
        let limits = SignInLimits::new(FEW);
        let start = Instant::now();
        let client = address("203.0.113.7");
        limits
            .check(SignInStep::RequestCode, client, start)
            .unwrap();
        limits
            .check(SignInStep::RequestCode, client, start)
            .unwrap();
        assert_eq!(
            limits.check(
                SignInStep::RequestCode,
                client,
                start + Duration::from_secs(100)
            ),
            Err(Duration::from_secs(500))
        );
        assert_eq!(
            limits.check(SignInStep::RequestCode, client, start + FEW.window),
            Ok(())
        );
    }

    #[test]
    fn an_ipv6_client_counts_by_its_64() {
        let limits = SignInLimits::new(FEW);
        let now = Instant::now();
        limits
            .check(SignInStep::RequestCode, address("2001:db8:1:2::1"), now)
            .unwrap();
        limits
            .check(
                SignInStep::RequestCode,
                address("2001:db8:1:2:ffff::9"),
                now,
            )
            .unwrap();
        assert!(
            limits
                .check(
                    SignInStep::RequestCode,
                    address("2001:db8:1:2:abcd::5"),
                    now
                )
                .is_err(),
            "the same /64"
        );
        assert_eq!(
            limits.check(SignInStep::RequestCode, address("2001:db8:1:3::1"), now),
            Ok(()),
            "another /64"
        );
    }

    #[test]
    fn the_accepted_sign_in_quotas_are_30_60_and_120_in_ten_minutes_and_240_proposed_for_tills() {
        assert_eq!(
            SignInQuotas::ACCEPTED,
            SignInQuotas {
                request_code: 30,
                verify_code: 60,
                refresh: 120,
                till: 240,
                window: Duration::from_secs(600),
            }
        );
    }

    #[test]
    fn the_accepted_quotas_are_120_120_and_1200_a_minute() {
        assert_eq!(
            Quotas::ACCEPTED,
            Quotas {
                per_user: 120,
                per_device: 120,
                per_organization: 1_200,
                window: Duration::from_secs(60),
            }
        );
    }
}
