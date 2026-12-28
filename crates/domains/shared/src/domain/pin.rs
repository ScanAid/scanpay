//! PIN rules with no I/O (slice 1; ADR-018 decided by Mwapsam 26 Dec 2026,
//! security design in `docs/decisions/2026-12-27-android-design-alignment.md`
//! §3): a PIN is 4 digits, never an easy one, one per person, stored only as
//! an argon2id hash keyed with a pepper held outside the database
//! (`PIN_PEPPER`). A PIN, its hash and the pepper are never printed or
//! logged.
//!
//! Proposed: a PIN is set within 15 minutes of a full sign-in.

use std::{fmt, str::FromStr, time::Duration};

use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};

use super::{auth::AuthKey, cashier::same};

/// How recent the full sign-in (a verified code) must be to set a PIN.
pub const FRESH_SIGN_IN: Duration = Duration::from_secs(15 * 60);

/// A 4-digit PIN.
#[derive(Clone, PartialEq, Eq)]
pub struct Pin(String);

impl fmt::Debug for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pin(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid_pin")]
pub struct InvalidPin;

impl FromStr for Pin {
    type Err = InvalidPin;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) {
            Ok(Self(s.to_owned()))
        } else {
            Err(InvalidPin)
        }
    }
}

impl Pin {
    /// One digit four times, or a straight run up or down (0123, 9876):
    /// refused when a person sets their PIN (`pin_too_easy`).
    pub fn is_easy(&self) -> bool {
        let d: Vec<i8> = self.0.bytes().map(|b| (b - b'0') as i8).collect();
        let steps: Vec<i8> = d.windows(2).map(|w| w[1] - w[0]).collect();
        steps.iter().all(|&s| s == 0)
            || steps.iter().all(|&s| s == 1)
            || steps.iter().all(|&s| s == -1)
    }

    /// What a command fingerprint takes instead of the PIN: an HMAC under
    /// the server key, so a stored fingerprint can't be turned back into
    /// one of 10,000 PINs without the key.
    pub fn fingerprint(&self, key: &AuthKey) -> [u8; 32] {
        key.mac(&[b"pin-fingerprint:", self.0.as_bytes()])
    }
}

/// The pepper every PIN hash is keyed with (argon2's secret). Never printed.
#[derive(Clone)]
pub struct PinPepper(Vec<u8>);

impl fmt::Debug for PinPepper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PinPepper(..)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the PIN pepper must be 32 to 64 bytes")]
pub struct BadPinPepper;

const SALT_BYTES: usize = 16;
const HASH_BYTES: usize = 32;
const PREFIX: &str = "$argon2id$v=19$";

impl PinPepper {
    pub fn new(bytes: &[u8]) -> Result<Self, BadPinPepper> {
        if !(32..=64).contains(&bytes.len()) {
            return Err(BadPinPepper);
        }
        Ok(Self(bytes.to_vec()))
    }

    fn hasher(&self, params: Params) -> Argon2<'_> {
        Argon2::new_with_secret(&self.0, Algorithm::Argon2id, Version::V0x13, params)
            .expect("the pepper is at most 64 bytes")
    }

    /// A new PHC-format hash of `pin` with a random salt and argon2's
    /// recommended costs: `$argon2id$v=19$m=…,t=…,p=…$<salt>$<hash>`.
    pub fn hash(&self, pin: &Pin) -> String {
        let mut salt = [0u8; SALT_BYTES];
        getrandom::fill(&mut salt).expect("the operating system's random source");
        let params = Params::DEFAULT;
        let mut out = [0u8; HASH_BYTES];
        self.hasher(params.clone())
            .hash_password_into(pin.0.as_bytes(), &salt, &mut out)
            .expect("valid salt and output lengths");
        format!(
            "{PREFIX}m={},t={},p={}${}${}",
            params.m_cost(),
            params.t_cost(),
            params.p_cost(),
            STANDARD_NO_PAD.encode(salt),
            STANDARD_NO_PAD.encode(out),
        )
    }

    /// Whether `pin` matches a hash made by [`PinPepper::hash`] with this
    /// pepper. Anything malformed is a mismatch. Compares in constant time.
    pub fn verify(&self, pin: &Pin, stored: &str) -> bool {
        let Some(rest) = stored.strip_prefix(PREFIX) else {
            return false;
        };
        let mut parts = rest.split('$');
        let (Some(costs), Some(salt), Some(hash), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        let (Some(params), Ok(salt), Ok(hash)) = (
            parse_costs(costs),
            STANDARD_NO_PAD.decode(salt),
            STANDARD_NO_PAD.decode(hash),
        ) else {
            return false;
        };
        if hash.len() != HASH_BYTES {
            return false;
        }
        let mut out = [0u8; HASH_BYTES];
        if self
            .hasher(params)
            .hash_password_into(pin.0.as_bytes(), &salt, &mut out)
            .is_err()
        {
            return false;
        }
        same(&out, &hash)
    }
}

/// `m=…,t=…,p=…`, within argon2's limits.
fn parse_costs(costs: &str) -> Option<Params> {
    let mut values = costs.split(',').map(|kv| kv.split_once('='));
    let (Some(Some(("m", m))), Some(Some(("t", t))), Some(Some(("p", p))), None) =
        (values.next(), values.next(), values.next(), values.next())
    else {
        return None;
    };
    Params::new(
        m.parse().ok()?,
        t.parse().ok()?,
        p.parse().ok()?,
        Some(HASH_BYTES),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(s: &str) -> Pin {
        s.parse().unwrap()
    }

    fn pepper(seed: u8) -> PinPepper {
        PinPepper::new(&[seed; 32]).unwrap()
    }

    #[test]
    fn a_pin_is_exactly_four_digits() {
        for bad in ["", "123", "12345", "12a4", " 123", "１２３４"] {
            assert_eq!(bad.parse::<Pin>(), Err(InvalidPin), "{bad:?}");
        }
        assert!("0371".parse::<Pin>().is_ok());
    }

    #[test]
    fn repeats_and_straight_runs_are_easy() {
        for easy in ["0000", "7777", "1234", "0123", "6789", "9876", "3210"] {
            assert!(pin(easy).is_easy(), "{easy}");
        }
        for fine in ["1357", "2580", "1243", "8901", "1122", "0371"] {
            assert!(!pin(fine).is_easy(), "{fine}");
        }
    }

    #[test]
    fn a_hash_verifies_only_its_pin_with_its_pepper() {
        let hash = pepper(1).hash(&pin("2580"));
        assert!(
            hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "{hash}"
        );
        assert!(pepper(1).verify(&pin("2580"), &hash));
        assert!(!pepper(1).verify(&pin("2581"), &hash));
        assert!(!pepper(2).verify(&pin("2580"), &hash), "another pepper");
        assert_ne!(hash, pepper(1).hash(&pin("2580")), "a new salt each time");
    }

    #[test]
    fn a_malformed_hash_never_verifies() {
        let good = pepper(1).hash(&pin("2580"));
        let costs_cut = good.replacen("m=19456,", "", 1);
        let extra = format!("{good}$x");
        for bad in [
            "",
            "2580",
            "$argon2i$v=19$m=19456,t=2,p=1$AA$AA",
            &costs_cut,
            &extra,
        ] {
            assert!(!pepper(1).verify(&pin("2580"), bad), "{bad}");
        }
    }

    #[test]
    fn the_pepper_is_32_to_64_bytes_and_nothing_prints() {
        assert_eq!(PinPepper::new(&[0; 31]).err(), Some(BadPinPepper));
        assert_eq!(PinPepper::new(&[0; 65]).err(), Some(BadPinPepper));
        assert_eq!(format!("{:?}", pepper(1)), "PinPepper(..)");
        assert_eq!(format!("{:?}", pin("2580")), "Pin(..)");
    }

    #[test]
    fn a_fingerprint_hides_the_pin_and_depends_on_it() {
        let key = AuthKey::new(&[9; 32]).unwrap();
        assert_ne!(pin("2580").fingerprint(&key), pin("2581").fingerprint(&key));
        assert_eq!(pin("2580").fingerprint(&key), pin("2580").fingerprint(&key));
    }
}
