//! Device enrollment rules with no I/O (04 §8.0.2–8.0.3; R-06, decided 17 Dec
//! 2026; choices by Mwapsam 18 Dec 2026): the enrollment code, its keyed
//! hash, the keyed hash of a client address, and the terminal's proof that it
//! holds its key.
//!
//! The code is derived from the server key and the code's id, so it is never
//! stored: the database keeps only its hash, and a retried issue shows the
//! same code again. Proposed: codes last 10 minutes.

use std::{fmt, net::IpAddr, str::FromStr, time::Duration};

use uuid::Uuid;

use super::auth::{AuthKey, DeviceKey, DeviceKeyError};

pub const ENROLLMENT_CODE_VALID_FOR: Duration = Duration::from_secs(10 * 60);

/// Crockford base32: no I, L, O or U, so a code typed from a screen is
/// hard to get wrong.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const LENGTH: usize = 10;

/// A 10-character enrollment code (about 50 bits). Never printed or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct EnrollmentCode(String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("an enrollment code is 10 letters or digits")]
pub struct MalformedEnrollmentCode;

impl EnrollmentCode {
    /// The code for enrollment code `id`: the first 50 bits of an HMAC under
    /// the server key.
    pub fn derive(key: &AuthKey, id: Uuid) -> Self {
        let mac = key.mac(&[b"device-enroll-code:", id.as_bytes()]);
        let bits = u64::from_be_bytes(mac[..8].try_into().expect("8 bytes"));
        let code = (0..LENGTH)
            .map(|i| ALPHABET[((bits >> (59 - 5 * i)) & 31) as usize] as char)
            .collect();
        Self(code)
    }

    /// `device_enrollment_codes.code_hash`.
    pub fn hash(&self, key: &AuthKey) -> [u8; 32] {
        key.mac(&[b"device-enroll:", self.0.as_bytes()])
    }

    /// For the administrator's screen only.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// What the terminal signs to prove it holds its key, bound to this code.
    pub fn enrollment_message(&self) -> Vec<u8> {
        format!("scanpay-device-enroll-v1:{}", self.0).into_bytes()
    }

    /// Checks the terminal's DER signature of [`Self::enrollment_message`].
    pub fn verify_proof(&self, device: &DeviceKey, der: &[u8]) -> Result<(), DeviceKeyError> {
        device.verify(&self.enrollment_message(), der)
    }
}

impl FromStr for EnrollmentCode {
    type Err = MalformedEnrollmentCode;

    /// As typed: case, spaces and hyphens are ignored, and I, L and O are
    /// read as 1, 1 and 0 (Crockford).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let code: String = s
            .chars()
            .filter(|c| !matches!(c, ' ' | '-'))
            .map(|c| match c.to_ascii_uppercase() {
                'I' | 'L' => '1',
                'O' => '0',
                c => c,
            })
            .collect();
        (code.len() == LENGTH && code.bytes().all(|b| ALPHABET.contains(&b)))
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

    #[test]
    fn a_code_is_ten_crockford_characters_fixed_by_key_and_id() {
        let id = Uuid::now_v7();
        let code = EnrollmentCode::derive(&key(), id);
        assert_eq!(code.as_str().len(), 10);
        assert!(code.as_str().bytes().all(|b| ALPHABET.contains(&b)));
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
    fn codes_spread_over_the_alphabet() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            seen.extend(
                EnrollmentCode::derive(&key(), Uuid::now_v7())
                    .0
                    .into_bytes(),
            );
        }
        assert_eq!(seen.len(), 32);
    }

    #[test]
    fn a_typed_code_ignores_case_spaces_and_hyphens_and_reads_i_l_o_as_digits() {
        let code: EnrollmentCode = "abcde-fghjk".parse().unwrap();
        assert_eq!(code.as_str(), "ABCDEFGHJK");
        let lookalike: EnrollmentCode = "o0iL1 23456".parse().unwrap();
        assert_eq!(lookalike.as_str(), "0011123456");
        for bad in ["", "ABCDEFGHJ", "ABCDEFGHJKM", "ABCDEFGHJU", "ABCDE_GHJK"] {
            assert!(bad.parse::<EnrollmentCode>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn hashes_are_keyed_and_never_coincide_with_other_purposes() {
        let code: EnrollmentCode = "ABCDEFGHJK".parse().unwrap();
        let other = AuthKey::new(&[8; 32]).unwrap();
        assert_ne!(code.hash(&key()), code.hash(&other));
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
    fn the_proof_is_a_signature_of_this_code_only() {
        let signing = SigningKey::from_slice(&[9; 32]).unwrap();
        let spki = signing.verifying_key().to_public_key_der().unwrap();
        let device = DeviceKey::from_spki_der(spki.as_bytes()).unwrap();
        let code: EnrollmentCode = "ABCDEFGHJK".parse().unwrap();
        let signature: DerSignature = signing.sign(&code.enrollment_message());
        assert!(code.verify_proof(&device, signature.as_bytes()).is_ok());

        let other: EnrollmentCode = "ABCDEFGHJM".parse().unwrap();
        assert_eq!(
            other.verify_proof(&device, signature.as_bytes()),
            Err(DeviceKeyError::BadSignature)
        );
        assert_eq!(
            code.enrollment_message(),
            b"scanpay-device-enroll-v1:ABCDEFGHJK"
        );
    }
}
