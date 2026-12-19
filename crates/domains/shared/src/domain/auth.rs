//! Sign-in rules with no I/O (05 §4 authentication protocol): OTP codes,
//! tokens, keyed hashes and device keys.
//!
//! Values are Proposed (17 Dec 2026, to confirm with security before G0):
//! codes valid 5 minutes, access tokens 15 minutes, refresh tokens 30 days
//! from sign-in. Five attempts per code, 60 s between codes and five codes an
//! hour per phone are enforced by the database (`shared.verify_otp`,
//! `shared.request_otp`).

use std::{fmt, str::FromStr, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use p256::{
    ecdsa::{DerSignature, Signature, VerifyingKey, signature::Verifier},
    pkcs8::DecodePublicKey,
};
use scanpay_types::PhoneE164;
use sha2::Sha256;
use uuid::Uuid;

pub const OTP_VALID_FOR: Duration = Duration::from_secs(5 * 60);
pub const ACCESS_VALID_FOR: Duration = Duration::from_secs(15 * 60);
pub const REFRESH_VALID_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The server-held key for phone and code hashes. Never printed.
#[derive(Clone)]
pub struct AuthKey(Vec<u8>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the auth key must be at least 32 bytes")]
pub struct AuthKeyTooShort;

impl AuthKey {
    pub fn new(bytes: &[u8]) -> Result<Self, AuthKeyTooShort> {
        if bytes.len() < 32 {
            return Err(AuthKeyTooShort);
        }
        Ok(Self(bytes.to_vec()))
    }

    /// `otp_challenges.identifier_hash`: who a code is for, without storing
    /// the number in the challenge.
    pub fn phone_hash(&self, phone: &PhoneE164) -> [u8; 32] {
        self.mac(&[b"phone:", phone.as_str().as_bytes()])
    }

    /// `otp_challenges.code_hash`, bound to its challenge.
    pub fn code_hash(&self, challenge_id: Uuid, code: &OtpCode) -> [u8; 32] {
        self.mac(&[b"otp:", challenge_id.as_bytes(), b":", code.0.as_bytes()])
    }

    /// HMAC-SHA-256 of the parts in order. Each caller starts with its own
    /// prefix, so hashes for different purposes never coincide.
    pub(crate) fn mac(&self, parts: &[&[u8]]) -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&self.0)
            .expect("HMAC takes a key of any length");
        for part in parts {
            mac.update(part);
        }
        mac.finalize().into_bytes().into()
    }
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthKey(..)")
    }
}

/// A six-digit one-time code. Never printed or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct OtpCode(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a code is six digits")]
pub struct MalformedOtpCode;

impl OtpCode {
    /// The largest multiple of 10^6 up to 2^32: random values at or above
    /// it would make some codes likelier than others.
    const LIMIT: u64 = (1 << 32) - (1 << 32) % 1_000_000;

    /// Uniform over 000000 to 999999, from the operating system's generator.
    pub fn generate() -> Self {
        loop {
            let mut bytes = [0; 4];
            getrandom::fill(&mut bytes).expect("the operating system's random source");
            let n = u64::from(u32::from_le_bytes(bytes));
            if n < Self::LIMIT {
                return Self(format!("{:06}", n % 1_000_000));
            }
        }
    }

    /// For the code sender only.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for OtpCode {
    type Err = MalformedOtpCode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        (s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| Self(s.to_owned()))
            .ok_or(MalformedOtpCode)
    }
}

impl fmt::Debug for OtpCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OtpCode(..)")
    }
}

/// A new access or refresh token: 32 random bytes, URL-safe base64.
pub fn new_token() -> String {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).expect("the operating system's random source");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// What the device signs at enrollment to prove it holds the private key:
/// bound to one challenge, so a signature can't be replayed elsewhere.
pub fn enrollment_message(challenge_id: Uuid) -> Vec<u8> {
    format!("scanpay-enroll-v1:{challenge_id}").into_bytes()
}

/// An app's ECDSA P-256 public key (decided 17 Dec 2026).
#[derive(Debug, Clone)]
pub struct DeviceKey {
    spki_der: Vec<u8>,
    key: VerifyingKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DeviceKeyError {
    #[error("not a P-256 public key")]
    BadKey,
    #[error("the signature does not verify")]
    BadSignature,
}

impl DeviceKey {
    pub fn from_spki_der(der: &[u8]) -> Result<Self, DeviceKeyError> {
        let key = VerifyingKey::from_public_key_der(der).map_err(|_| DeviceKeyError::BadKey)?;
        Ok(Self {
            spki_der: der.to_vec(),
            key,
        })
    }

    /// Stored as `user_credentials.public_key`.
    pub fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    /// Checks a DER signature of [`enrollment_message`]. Platform keystores
    /// don't normalize S, so either form is accepted.
    pub fn verify_enrollment(&self, challenge_id: Uuid, der: &[u8]) -> Result<(), DeviceKeyError> {
        self.verify(&enrollment_message(challenge_id), der)
    }

    /// Checks a DER signature of `message`, either form of S.
    pub(crate) fn verify(&self, message: &[u8], der: &[u8]) -> Result<(), DeviceKeyError> {
        let signature = DerSignature::try_from(der)
            .ok()
            .and_then(|der| Signature::try_from(der).ok())
            .ok_or(DeviceKeyError::BadSignature)?;
        let signature = signature.normalize_s();
        self.key
            .verify(message, &signature)
            .map_err(|_| DeviceKeyError::BadSignature)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a display name is at most 100 characters, with no control characters")]
pub struct BadDisplayName;

/// A new user's display name: trimmed, `None` if blank (04: 1 to 100).
pub fn display_name(raw: Option<&str>) -> Result<Option<String>, BadDisplayName> {
    let Some(trimmed) = raw.map(str::trim) else {
        return Ok(None);
    };
    if trimmed.chars().count() > 100 || trimmed.chars().any(char::is_control) {
        return Err(BadDisplayName);
    }
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

#[cfg(test)]
mod tests {
    use p256::ecdsa::{Signature, SigningKey, signature::Signer};
    use p256::pkcs8::EncodePublicKey;
    use scanpay_types::PhoneE164;
    use uuid::Uuid;

    use super::*;

    fn key() -> AuthKey {
        AuthKey::new(&[7; 32]).unwrap()
    }

    fn signing_key() -> SigningKey {
        SigningKey::from_slice(&[9; 32]).unwrap()
    }

    fn spki(signing: &SigningKey) -> Vec<u8> {
        signing
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes()
            .to_vec()
    }

    #[test]
    fn an_auth_key_is_at_least_32_bytes_and_never_printed() {
        assert!(AuthKey::new(&[1; 31]).is_err());
        let key = AuthKey::new(&[0xAB; 32]).unwrap();
        assert!(!format!("{key:?}").to_lowercase().contains("ab"));
    }

    #[test]
    fn phone_and_code_hashes_are_keyed_and_bound_to_their_challenge() {
        let phone = PhoneE164::parse("+260971234567").unwrap();
        let other_key = AuthKey::new(&[8; 32]).unwrap();
        assert_ne!(key().phone_hash(&phone), other_key.phone_hash(&phone));

        let code: OtpCode = "123456".parse().unwrap();
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        assert_ne!(key().code_hash(a, &code), key().code_hash(b, &code));
        assert_eq!(key().code_hash(a, &code), key().code_hash(a, &code));
    }

    #[test]
    fn the_rejection_limit_is_the_largest_multiple_of_a_million_in_32_bits() {
        assert_eq!(OtpCode::LIMIT, 4_294_000_000);
    }

    #[test]
    fn codes_are_six_digits_and_never_printed() {
        for _ in 0..100 {
            let code = OtpCode::generate();
            assert_eq!(code.as_str().len(), 6);
            assert!(code.as_str().bytes().all(|b| b.is_ascii_digit()));
        }
        for bad in ["12345", "1234567", "12345a", " 123456", ""] {
            assert!(bad.parse::<OtpCode>().is_err(), "{bad:?}");
        }
        let code: OtpCode = "654321".parse().unwrap();
        assert!(!format!("{code:?}").contains("654321"));
    }

    #[test]
    fn tokens_are_43_url_safe_characters_and_all_different() {
        let a = new_token();
        let b = new_token();
        assert_eq!(a.len(), 43);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        );
        assert_ne!(a, b);
        a.parse::<scanpay_tx::AccessToken>()
            .expect("an issued token is a valid access token");
    }

    #[test]
    fn a_device_key_proves_possession_by_signing_the_challenge() {
        let signing = signing_key();
        let challenge = Uuid::now_v7();
        let signature: Signature = signing.sign(&enrollment_message(challenge));
        let device = DeviceKey::from_spki_der(&spki(&signing)).unwrap();
        assert!(
            device
                .verify_enrollment(challenge, &signature.to_der().to_bytes())
                .is_ok()
        );

        let other: Signature = signing.sign(&enrollment_message(Uuid::now_v7()));
        assert_eq!(
            device.verify_enrollment(challenge, &other.to_der().to_bytes()),
            Err(DeviceKeyError::BadSignature),
            "a signature for another challenge"
        );
        assert_eq!(
            device.verify_enrollment(challenge, b"not a signature"),
            Err(DeviceKeyError::BadSignature)
        );
    }

    #[test]
    fn high_s_signatures_from_platform_keystores_are_accepted() {
        let signing = signing_key();
        let challenge = Uuid::now_v7();
        let low: Signature = signing.sign(&enrollment_message(challenge));
        let (r, s) = low.split_scalars();
        let high = Signature::from_scalars(r, -*s).unwrap();
        let device = DeviceKey::from_spki_der(&spki(&signing)).unwrap();
        assert!(
            device
                .verify_enrollment(challenge, &high.to_der().to_bytes())
                .is_ok()
        );
    }

    #[test]
    fn only_p256_public_keys_are_accepted() {
        assert_eq!(
            DeviceKey::from_spki_der(b"garbage").err(),
            Some(DeviceKeyError::BadKey)
        );
        let device = DeviceKey::from_spki_der(&spki(&signing_key())).unwrap();
        assert_eq!(device.spki_der(), spki(&signing_key()).as_slice());
    }

    #[test]
    fn a_display_name_is_trimmed_and_at_most_100_characters() {
        assert_eq!(display_name(Some("  Mwila ")), Ok(Some("Mwila".to_owned())));
        assert_eq!(display_name(Some("   ")), Ok(None));
        assert_eq!(display_name(None), Ok(None));
        assert!(display_name(Some(&"a".repeat(101))).is_err());
        assert!(display_name(Some("a\u{0}b")).is_err());
    }
}
