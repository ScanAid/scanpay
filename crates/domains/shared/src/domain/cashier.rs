//! Cashier sign-in rules with no I/O (04 §8.0.3; decided by Mwapsam 18 Dec
//! 2026; ADR-018 stays Open, so no PIN): the challenge a terminal signs, and
//! the cashier token.
//!
//! The challenge is stateless: its id, its device and its expiry, sealed with
//! an HMAC under the server key, so issuing one writes nothing. It is used
//! once because a cashier session records the challenge id, uniquely.
//!
//! The token is derived from the server key and the session id, so it is
//! never stored: the database keeps only its SHA-256 hash, and a retried
//! start shows the same token again (as for enrollment codes).
//!
//! Proposed: a challenge lasts 2 minutes.

use std::{fmt, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use scanpay_types::new_id;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::auth::{AuthKey, DeviceKey};

pub const CHALLENGE_VALID_FOR: Duration = Duration::from_secs(2 * 60);

/// 16 bytes of id, 8 of expiry, 32 of HMAC.
const CHALLENGE_BYTES: usize = 56;

/// A challenge for one device, as the server issues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CashierChallenge {
    id: Uuid,
    expires_at_unix: i64,
    text: String,
}

/// Why a challenge was refused, with its API code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ChallengeError {
    /// Malformed, sealed for another device or another key, or the
    /// signature doesn't verify.
    #[error("challenge_invalid")]
    Invalid,
    #[error("challenge_expired")]
    Expired,
}

impl ChallengeError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Invalid => "challenge_invalid",
            Self::Expired => "challenge_expired",
        }
    }
}

fn seal(key: &AuthKey, id: Uuid, device_id: Uuid, expires_at_unix: i64) -> [u8; 32] {
    key.mac(&[
        b"cashier-challenge:",
        id.as_bytes(),
        device_id.as_bytes(),
        &expires_at_unix.to_be_bytes(),
    ])
}

/// Compares in time that doesn't depend on where the bytes differ.
pub(super) fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl CashierChallenge {
    /// A new challenge for `device_id`, valid for [`CHALLENGE_VALID_FOR`]
    /// from `now_unix`.
    pub fn issue(key: &AuthKey, device_id: Uuid, now_unix: i64) -> Self {
        let id = new_id();
        let expires_at_unix = now_unix + CHALLENGE_VALID_FOR.as_secs() as i64;
        let mut bytes = Vec::with_capacity(CHALLENGE_BYTES);
        bytes.extend_from_slice(id.as_bytes());
        bytes.extend_from_slice(&expires_at_unix.to_be_bytes());
        bytes.extend_from_slice(&seal(key, id, device_id, expires_at_unix));
        Self {
            id,
            expires_at_unix,
            text: URL_SAFE_NO_PAD.encode(bytes),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn expires_at_unix(&self) -> i64 {
        self.expires_at_unix
    }

    /// What the terminal signs: bound to this challenge, so to its device
    /// and expiry.
    pub fn signed_message(text: &str) -> Vec<u8> {
        format!("scanpay-cashier-session-v1:{text}").into_bytes()
    }

    /// Checks a challenge as presented with the terminal's DER signature:
    /// sealed by this server for `device_id`, unexpired at `now_unix`, and
    /// signed by the device's key. Returns the challenge id, which a
    /// session records so the challenge is used once.
    pub fn verify(
        key: &AuthKey,
        text: &str,
        device_id: Uuid,
        device: &DeviceKey,
        signature: &[u8],
        now_unix: i64,
    ) -> Result<Uuid, ChallengeError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| ChallengeError::Invalid)?;
        if bytes.len() != CHALLENGE_BYTES {
            return Err(ChallengeError::Invalid);
        }
        let id = Uuid::from_slice(&bytes[..16]).map_err(|_| ChallengeError::Invalid)?;
        let expires_at_unix = i64::from_be_bytes(bytes[16..24].try_into().expect("8 bytes"));
        if !same(&bytes[24..], &seal(key, id, device_id, expires_at_unix)) {
            return Err(ChallengeError::Invalid);
        }
        if expires_at_unix <= now_unix {
            return Err(ChallengeError::Expired);
        }
        device
            .verify(&Self::signed_message(text), signature)
            .map_err(|_| ChallengeError::Invalid)?;
        Ok(id)
    }
}

/// A cashier token: 43 URL-safe characters, presented as a bearer token on
/// POS requests. Never printed or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct CashierToken(String);

impl fmt::Debug for CashierToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CashierToken(..)")
    }
}

impl CashierToken {
    /// The token for cashier session `id`: URL-safe base64 of an HMAC under
    /// the server key.
    pub fn derive(key: &AuthKey, cashier_session_id: Uuid) -> Self {
        let mac = key.mac(&[b"cashier-token:", cashier_session_id.as_bytes()]);
        Self(URL_SAFE_NO_PAD.encode(mac))
    }

    /// For the response that starts the session only.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `cashier_sessions.token_hash`: SHA-256, as for access tokens, so the
    /// lookup takes the hash of whatever bearer token a request presents.
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.0.as_bytes()).into()
    }
}

#[cfg(test)]
mod tests {
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer};
    use p256::pkcs8::EncodePublicKey;

    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn key() -> AuthKey {
        AuthKey::new(&[3; 32]).unwrap()
    }

    fn terminal(seed: u8) -> (SigningKey, DeviceKey) {
        let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
        let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
        (signing, DeviceKey::from_spki_der(spki.as_bytes()).unwrap())
    }

    fn sign(signing: &SigningKey, text: &str) -> Vec<u8> {
        let signature: Signature = signing.sign(&CashierChallenge::signed_message(text));
        signature.to_der().as_bytes().to_vec()
    }

    #[test]
    fn a_challenge_signed_by_its_device_verifies_once_issued() {
        let (signing, device) = terminal(1);
        let device_id = Uuid::now_v7();
        let challenge = CashierChallenge::issue(&key(), device_id, NOW);
        assert_eq!(challenge.expires_at_unix(), NOW + 120);
        let signature = sign(&signing, challenge.as_str());
        let id = CashierChallenge::verify(
            &key(),
            challenge.as_str(),
            device_id,
            &device,
            &signature,
            NOW + 119,
        );
        assert_eq!(id, Ok(challenge.id));
    }

    #[test]
    fn a_challenge_expires_after_two_minutes() {
        let (signing, device) = terminal(2);
        let device_id = Uuid::now_v7();
        let challenge = CashierChallenge::issue(&key(), device_id, NOW);
        let signature = sign(&signing, challenge.as_str());
        let late = CashierChallenge::verify(
            &key(),
            challenge.as_str(),
            device_id,
            &device,
            &signature,
            NOW + 120,
        );
        assert_eq!(late, Err(ChallengeError::Expired));
        assert_eq!(ChallengeError::Expired.code(), "challenge_expired");
    }

    #[test]
    fn a_challenge_is_bound_to_its_device_key_and_server() {
        let (signing, device) = terminal(3);
        let (other_signing, _) = terminal(4);
        let device_id = Uuid::now_v7();
        let challenge = CashierChallenge::issue(&key(), device_id, NOW);
        let text = challenge.as_str();
        let check = |key: &AuthKey, device_id: Uuid, signature: &[u8]| {
            CashierChallenge::verify(key, text, device_id, &device, signature, NOW)
        };
        let signature = sign(&signing, text);
        assert_eq!(
            check(&key(), Uuid::now_v7(), &signature),
            Err(ChallengeError::Invalid),
            "another device"
        );
        assert_eq!(
            check(&AuthKey::new(&[9; 32]).unwrap(), device_id, &signature),
            Err(ChallengeError::Invalid),
            "another server key"
        );
        assert_eq!(
            check(&key(), device_id, &sign(&other_signing, text)),
            Err(ChallengeError::Invalid),
            "signed by another key"
        );
        assert_eq!(
            check(&key(), device_id, b"junk"),
            Err(ChallengeError::Invalid)
        );
    }

    #[test]
    fn a_tampered_or_malformed_challenge_is_invalid() {
        let (signing, device) = terminal(5);
        let device_id = Uuid::now_v7();
        let challenge = CashierChallenge::issue(&key(), device_id, NOW);
        let mut bytes = URL_SAFE_NO_PAD.decode(challenge.as_str()).unwrap();
        bytes[20] ^= 1; // a later expiry
        let tampered = URL_SAFE_NO_PAD.encode(bytes);
        for text in [tampered.as_str(), "", "not base64!", "AAAA"] {
            let signature = sign(&signing, text);
            let result =
                CashierChallenge::verify(&key(), text, device_id, &device, &signature, NOW);
            assert_eq!(result, Err(ChallengeError::Invalid), "{text}");
        }
    }

    #[test]
    fn a_cashier_token_is_derived_from_its_session_and_never_shared() {
        let id = Uuid::now_v7();
        let token = CashierToken::derive(&key(), id);
        assert_eq!(token, CashierToken::derive(&key(), id));
        assert_ne!(token, CashierToken::derive(&key(), Uuid::now_v7()));
        assert_ne!(
            token,
            CashierToken::derive(&AuthKey::new(&[9; 32]).unwrap(), id)
        );
        assert_eq!(token.as_str().len(), 43);
        let presented: scanpay_tx::AccessToken = token.as_str().parse().unwrap();
        assert_eq!(
            presented.hash(),
            token.hash(),
            "the lookup finds it by the bearer's hash"
        );
        assert_eq!(format!("{token:?}"), "CashierToken(..)");
    }
}
