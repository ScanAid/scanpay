//! Device enrollment rules with no I/O (04 §8.0.2–8.0.3; R-06, decided 17 Dec
//! 2026; choices by Mwapsam 18 Dec 2026; slice 2b decided by Mwapsam 27 Dec
//! 2026): the branch's connect reference, the 6-digit enrollment code and
//! its keyed hash, the keyed hash of a client address, the terminal's proof
//! that it holds its key, and a device's name and kind.
//!
//! The code is derived from the server key and the code's id, so it is never
//! stored: the database keeps only its hash, over the connect reference and
//! the code, and a retried issue shows the same code again. Codes last 10
//! minutes.

use std::{fmt, net::IpAddr, str::FromStr, time::Duration};

use uuid::Uuid;

use super::auth::{AuthKey, DeviceKey, DeviceKeyError};

pub const ENROLLMENT_CODE_VALID_FOR: Duration = Duration::from_secs(10 * 60);

const CODE_DIGITS: usize = 6;

/// A branch's connect reference: no 0, O, 1 or I, so it is hard to misread.
/// The database generates it (`shared.new_connect_ref`); its CHECK says the
/// same.
const REF_ALPHABET: &[u8; 32] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const REF_LENGTH: usize = 5;

/// Strips the spaces and hyphens a person may type.
fn typed(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars().filter(|c| !matches!(c, ' ' | '-'))
}

/// A branch's 5-character connect reference, typed beside the code. Not a
/// secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectRef(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a connect reference is 5 letters or digits, with no 0, O, 1 or I")]
pub struct MalformedConnectRef;

impl ConnectRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ConnectRef {
    type Err = MalformedConnectRef;

    /// As typed: case, spaces and hyphens are ignored.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let r: String = typed(s).map(|c| c.to_ascii_uppercase()).collect();
        (r.len() == REF_LENGTH && r.bytes().all(|b| REF_ALPHABET.contains(&b)))
            .then_some(Self(r))
            .ok_or(MalformedConnectRef)
    }
}

/// A 6-digit enrollment code. Never printed or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrollmentCode(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("an enrollment code is 6 digits")]
pub struct MalformedEnrollmentCode;

impl EnrollmentCode {
    /// The code for enrollment code `id`, from an HMAC under the server key.
    pub fn derive(key: &AuthKey, id: Uuid) -> Self {
        let mac = key.mac(&[b"device-enroll-code-v2:", id.as_bytes()]);
        let n = u64::from_be_bytes(mac[..8].try_into().expect("8 bytes")) % 1_000_000;
        Self(format!("{n:06}"))
    }

    /// `device_enrollment_codes.code_hash`: over the connect reference and
    /// the code, so a code is good only at its branch's reference.
    pub fn hash(&self, key: &AuthKey, connect_ref: &ConnectRef) -> [u8; 32] {
        key.mac(&[
            b"device-enroll-v2:",
            connect_ref.0.as_bytes(),
            b":",
            self.0.as_bytes(),
        ])
    }

    /// For the administrator's screen only.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What the terminal signs to prove it holds its key, bound to this code
    /// at this connect reference.
    pub fn enrollment_message(&self, connect_ref: &ConnectRef) -> Vec<u8> {
        format!("scanpay-device-enroll-v2:{}:{}", connect_ref.0, self.0).into_bytes()
    }

    /// Checks the terminal's DER signature of [`Self::enrollment_message`].
    pub fn verify_proof(
        &self,
        connect_ref: &ConnectRef,
        device: &DeviceKey,
        der: &[u8],
    ) -> Result<(), DeviceKeyError> {
        device.verify(&self.enrollment_message(connect_ref), der)
    }
}

impl FromStr for EnrollmentCode {
    type Err = MalformedEnrollmentCode;

    /// As typed: spaces and hyphens are ignored.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let code: String = typed(s).collect();
        (code.len() == CODE_DIGITS && code.bytes().all(|b| b.is_ascii_digit()))
            .then_some(Self(code))
            .ok_or(MalformedEnrollmentCode)
    }
}

impl fmt::Debug for EnrollmentCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EnrollmentCode(..)")
    }
}

/// `device_enrollment_failures.address_hash`: the client address, keyed, so
/// the table never holds an address.
pub fn address_hash(key: &AuthKey, address: IpAddr) -> [u8; 32] {
    key.mac(&[b"address:", address.to_string().as_bytes()])
}

/// The longest device name, in characters (Proposed; the table's CHECK).
const NAME_MAX_CHARS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceNameError {
    #[error("a device name is required")]
    Required,
    #[error("a device name is at most 40 characters")]
    TooLong,
    #[error("the device name contains a control character")]
    ControlCharacter,
}

impl DeviceNameError {
    /// The API refusal code (400).
    pub fn code(self) -> &'static str {
        match self {
            Self::Required => "device_name_required",
            Self::TooLong => "device_name_too_long",
            Self::ControlCharacter => "name_has_control_character",
        }
    }
}

/// A terminal's name, such as "Counter 1", trimmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceName(String);

impl DeviceName {
    pub fn parse(name: &str) -> Result<Self, DeviceNameError> {
        let name = name.trim();
        if name.chars().any(char::is_control) {
            return Err(DeviceNameError::ControlCharacter);
        }
        if name.is_empty() {
            return Err(DeviceNameError::Required);
        }
        if name.chars().count() > NAME_MAX_CHARS {
            return Err(DeviceNameError::TooLong);
        }
        Ok(Self(name.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// What sort of terminal it is (decided 27 Dec 2026: phones are tills too).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    Countertop,
    Handheld,
    Phone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a terminal is a countertop, a handheld or a phone")]
pub struct UnknownTerminalKind;

impl TerminalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Countertop => "countertop",
            Self::Handheld => "handheld",
            Self::Phone => "phone",
        }
    }
}

impl FromStr for TerminalKind {
    type Err = UnknownTerminalKind;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "countertop" => Ok(Self::Countertop),
            "handheld" => Ok(Self::Handheld),
            "phone" => Ok(Self::Phone),
            _ => Err(UnknownTerminalKind),
        }
    }
}

#[cfg(test)]
mod tests {
    use p256::{
        ecdsa::{DerSignature, SigningKey, signature::Signer},
        pkcs8::EncodePublicKey,
    };

    use super::*;

    fn key() -> AuthKey {
        AuthKey::new(&[7; 32]).unwrap()
    }

    fn r(s: &str) -> ConnectRef {
        s.parse().unwrap()
    }

    #[test]
    fn slice_2b_a_code_is_six_digits_fixed_by_key_and_id() {
        let id = Uuid::now_v7();
        let code = EnrollmentCode::derive(&key(), id);
        assert_eq!(code.as_str().len(), 6);
        assert!(code.as_str().bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(
            code,
            EnrollmentCode::derive(&key(), id),
            "a retry shows it again"
        );
        assert_ne!(code, EnrollmentCode::derive(&key(), Uuid::now_v7()));
        let other = AuthKey::new(&[8; 32]).unwrap();
        assert_ne!(code, EnrollmentCode::derive(&other, id));
    }

    #[test]
    fn slice_2b_codes_spread_over_every_digit_including_leading_zeros() {
        let mut seen = std::collections::HashSet::new();
        let mut leading_zero = false;
        for _ in 0..300 {
            let code = EnrollmentCode::derive(&key(), Uuid::now_v7());
            leading_zero |= code.as_str().starts_with('0');
            seen.extend(code.0.into_bytes());
        }
        assert_eq!(seen.len(), 10);
        assert!(leading_zero, "zero-padded");
    }

    #[test]
    fn slice_2b_a_typed_code_ignores_spaces_and_hyphens() {
        let code: EnrollmentCode = "123 456".parse().unwrap();
        assert_eq!(code.as_str(), "123456");
        assert_eq!(
            "012-345".parse::<EnrollmentCode>().unwrap().as_str(),
            "012345"
        );
        for bad in ["", "12345", "1234567", "12345A", "12_456", "ABCDEFGHJK"] {
            assert!(bad.parse::<EnrollmentCode>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn slice_2b_a_connect_reference_is_five_unambiguous_characters() {
        assert_eq!(r("k7m2q").as_str(), "K7M2Q");
        assert_eq!(r(" K7-M2Q ").as_str(), "K7M2Q");
        for bad in [
            "", "K7M2", "K7M2QA", "K0M2Q", "KOM2Q", "K1M2Q", "KIM2Q", "K7M_Q",
        ] {
            assert!(bad.parse::<ConnectRef>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn slice_2b_the_hash_binds_the_code_to_its_connect_reference() {
        let code: EnrollmentCode = "123456".parse().unwrap();
        let other = AuthKey::new(&[8; 32]).unwrap();
        assert_ne!(
            code.hash(&key(), &r("K7M2Q")),
            code.hash(&other, &r("K7M2Q"))
        );
        assert_ne!(
            code.hash(&key(), &r("K7M2Q")),
            code.hash(&key(), &r("K7M2R"))
        );
        let address: IpAddr = "10.0.0.1".parse().unwrap();
        assert_ne!(address_hash(&key(), address), address_hash(&other, address));
        assert_ne!(
            address_hash(&key(), address),
            address_hash(&key(), "10.0.0.2".parse().unwrap())
        );
    }

    #[test]
    fn a_code_is_never_printed() {
        let code = EnrollmentCode::derive(&key(), Uuid::now_v7());
        assert!(!format!("{code:?}").contains(code.as_str()));
    }

    #[test]
    fn slice_2b_the_proof_is_a_signature_of_this_code_at_this_reference() {
        let signing = SigningKey::from_slice(&[9; 32]).unwrap();
        let spki = signing.verifying_key().to_public_key_der().unwrap();
        let device = DeviceKey::from_spki_der(spki.as_bytes()).unwrap();
        let code: EnrollmentCode = "123456".parse().unwrap();
        let signature: DerSignature = signing.sign(&code.enrollment_message(&r("K7M2Q")));
        assert!(
            code.verify_proof(&r("K7M2Q"), &device, signature.as_bytes())
                .is_ok()
        );
        assert_eq!(
            code.verify_proof(&r("K7M2R"), &device, signature.as_bytes()),
            Err(DeviceKeyError::BadSignature)
        );
        let other: EnrollmentCode = "123457".parse().unwrap();
        assert_eq!(
            other.verify_proof(&r("K7M2Q"), &device, signature.as_bytes()),
            Err(DeviceKeyError::BadSignature)
        );
        assert_eq!(
            code.enrollment_message(&r("K7M2Q")),
            b"scanpay-device-enroll-v2:K7M2Q:123456"
        );
    }

    #[test]
    fn slice_2b_a_device_has_a_name_and_one_of_three_kinds() {
        let named = DeviceName::parse("  Counter 1 ").unwrap();
        assert_eq!(named.as_str(), "Counter 1");
        assert_eq!(DeviceName::parse(""), Err(DeviceNameError::Required));
        assert_eq!(
            DeviceName::parse(&"x".repeat(41)),
            Err(DeviceNameError::TooLong)
        );
        assert!(
            DeviceName::parse(&"é".repeat(40)).is_ok(),
            "characters, not bytes"
        );
        assert_eq!(
            DeviceName::parse("a\nb"),
            Err(DeviceNameError::ControlCharacter)
        );
        for (s, kind) in [
            ("countertop", TerminalKind::Countertop),
            ("handheld", TerminalKind::Handheld),
            ("phone", TerminalKind::Phone),
        ] {
            assert_eq!(s.parse::<TerminalKind>(), Ok(kind));
            assert_eq!(kind.as_str(), s);
        }
        assert!("tablet".parse::<TerminalKind>().is_err());
    }
}
