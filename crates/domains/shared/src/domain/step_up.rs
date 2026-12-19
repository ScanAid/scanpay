//! Step-up rules with no I/O (TEAM-05; decided by Mwapsam 19 Dec 2026): a
//! fresh signature from the session's sign-in device key over a one-time
//! server challenge.
//!
//! As for cashier challenges, the challenge is stateless: its id, its
//! session and its expiry, sealed with an HMAC under the server key, so
//! issuing one writes nothing. It is used once because the step-up it makes
//! takes the challenge's id as its own, uniquely.
//!
//! Proposed: a challenge lasts 2 minutes, a step-up 5.

use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use scanpay_types::new_id;
use uuid::Uuid;

use super::auth::{AuthKey, DeviceKey};
use super::cashier::{ChallengeError, same};

pub const CHALLENGE_VALID_FOR: Duration = Duration::from_secs(2 * 60);
pub const STEP_UP_LASTS: Duration = Duration::from_secs(5 * 60);

/// 16 bytes of id, 8 of expiry, 32 of HMAC.
const CHALLENGE_BYTES: usize = 56;

/// A step-up challenge for one session, as the server issues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepUpChallenge {
    id: Uuid,
    expires_at_unix: i64,
    text: String,
}

fn seal(key: &AuthKey, id: Uuid, session_id: Uuid, expires_at_unix: i64) -> [u8; 32] {
    key.mac(&[
        b"step-up-challenge:",
        id.as_bytes(),
        session_id.as_bytes(),
        &expires_at_unix.to_be_bytes(),
    ])
}

impl StepUpChallenge {
    /// A new challenge for `session_id`, valid for [`CHALLENGE_VALID_FOR`]
    /// from `now_unix`.
    pub fn issue(key: &AuthKey, session_id: Uuid, now_unix: i64) -> Self {
        let id = new_id();
        let expires_at_unix = now_unix + CHALLENGE_VALID_FOR.as_secs() as i64;
        let mut bytes = Vec::with_capacity(CHALLENGE_BYTES);
        bytes.extend_from_slice(id.as_bytes());
        bytes.extend_from_slice(&expires_at_unix.to_be_bytes());
        bytes.extend_from_slice(&seal(key, id, session_id, expires_at_unix));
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

    /// What the app signs with its sign-in key.
    pub fn signed_message(text: &str) -> Vec<u8> {
        format!("scanpay-step-up-v1:{text}").into_bytes()
    }

    /// Checks a challenge as presented with the app's DER signature: sealed
    /// by this server for `session_id`, unexpired at `now_unix`, and signed
    /// by the session's device key. Returns the challenge id, which the
    /// step-up takes as its own, so the challenge is used once.
    pub fn verify(
        key: &AuthKey,
        text: &str,
        session_id: Uuid,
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
        if !same(&bytes[24..], &seal(key, id, session_id, expires_at_unix)) {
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

#[cfg(test)]
mod tests {
    use p256::ecdsa::{Signature, SigningKey, VerifyingKey, signature::Signer};
    use p256::pkcs8::EncodePublicKey;

    use super::*;
    use crate::domain::cashier::CashierChallenge;

    const NOW: i64 = 1_800_000_000;

    fn key() -> AuthKey {
        AuthKey::new(&[3; 32]).unwrap()
    }

    fn app(seed: u8) -> (SigningKey, DeviceKey) {
        let signing = SigningKey::from_slice(&[seed; 32]).unwrap();
        let spki = VerifyingKey::from(&signing).to_public_key_der().unwrap();
        (signing, DeviceKey::from_spki_der(spki.as_bytes()).unwrap())
    }

    fn sign(signing: &SigningKey, message: &[u8]) -> Vec<u8> {
        let signature: Signature = signing.sign(message);
        signature.to_der().as_bytes().to_vec()
    }

    #[test]
    fn a_challenge_signed_with_the_sessions_key_verifies_until_it_expires() {
        let (signing, device) = app(1);
        let session = Uuid::now_v7();
        let challenge = StepUpChallenge::issue(&key(), session, NOW);
        assert_eq!(challenge.expires_at_unix(), NOW + 120);
        let text = challenge.as_str();
        let signature = sign(&signing, &StepUpChallenge::signed_message(text));
        let check = |now| StepUpChallenge::verify(&key(), text, session, &device, &signature, now);
        assert_eq!(check(NOW + 119), Ok(challenge.id));
        assert_eq!(check(NOW + 120), Err(ChallengeError::Expired));
    }

    #[test]
    fn a_challenge_is_bound_to_its_session_key_and_server() {
        let (signing, device) = app(2);
        let (other, _) = app(3);
        let session = Uuid::now_v7();
        let challenge = StepUpChallenge::issue(&key(), session, NOW);
        let text = challenge.as_str();
        let good = sign(&signing, &StepUpChallenge::signed_message(text));
        let check = |key: &AuthKey, session: Uuid, signature: &[u8]| {
            StepUpChallenge::verify(key, text, session, &device, signature, NOW)
        };
        assert_eq!(
            check(&key(), Uuid::now_v7(), &good),
            Err(ChallengeError::Invalid),
            "another session"
        );
        assert_eq!(
            check(&AuthKey::new(&[9; 32]).unwrap(), session, &good),
            Err(ChallengeError::Invalid),
            "another server key"
        );
        assert_eq!(
            check(
                &key(),
                session,
                &sign(&other, &StepUpChallenge::signed_message(text))
            ),
            Err(ChallengeError::Invalid),
            "another device's key"
        );
        assert_eq!(
            check(&key(), session, b"junk"),
            Err(ChallengeError::Invalid)
        );
        assert_eq!(
            check(
                &key(),
                session,
                &sign(&signing, &CashierChallenge::signed_message(text))
            ),
            Err(ChallengeError::Invalid),
            "a cashier-session signature is not a step-up"
        );
    }

    #[test]
    fn a_cashier_challenge_is_not_a_step_up_challenge() {
        let (signing, device) = app(4);
        let id = Uuid::now_v7();
        let cashier = CashierChallenge::issue(&key(), id, NOW);
        let text = cashier.as_str();
        let signature = sign(&signing, &StepUpChallenge::signed_message(text));
        assert_eq!(
            StepUpChallenge::verify(&key(), text, id, &device, &signature, NOW),
            Err(ChallengeError::Invalid)
        );
    }

    #[test]
    fn a_tampered_or_malformed_challenge_is_invalid() {
        let (signing, device) = app(5);
        let session = Uuid::now_v7();
        let text = StepUpChallenge::issue(&key(), session, NOW)
            .as_str()
            .to_owned();
        let mut bytes = URL_SAFE_NO_PAD.decode(&text).unwrap();
        bytes[16..24].copy_from_slice(&(NOW + 10_000).to_be_bytes());
        for bad in [
            URL_SAFE_NO_PAD.encode(&bytes),
            "not base64!".to_owned(),
            "AAAA".to_owned(),
        ] {
            let signature = sign(&signing, &StepUpChallenge::signed_message(&bad));
            assert_eq!(
                StepUpChallenge::verify(&key(), &bad, session, &device, &signature, NOW),
                Err(ChallengeError::Invalid),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_step_up_lasts_five_minutes() {
        assert_eq!(STEP_UP_LASTS, Duration::from_secs(300));
    }
}
