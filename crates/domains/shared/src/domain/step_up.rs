//! Step-up rules with no I/O (TEAM-05 and CR-5; decided by Mwapsam 19 Dec
//! 2026): a fresh signature from the session's sign-in device key over a
//! one-time server challenge, bound to one command and consumed by it once.
//!
//! As for cashier challenges, the challenge is stateless: its id and expiry,
//! sealed with an HMAC under the server key over everything it is bound to
//! (the session, the session's organization, the command kind and that
//! command's idempotency key), so issuing one writes nothing. The app signs
//! the action, the idempotency key and the challenge together, so the device
//! signs what it approves. Signing makes one step-up result, which takes the
//! challenge's id (so a challenge is used once) and expires with it.
//!
//! A challenge lasts 2 minutes (decided by Mwapsam 19 Dec 2026).

use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use scanpay_types::new_id;
use uuid::Uuid;

use super::auth::{AuthKey, DeviceKey};
use super::cashier::{ChallengeError, same};

pub const CHALLENGE_VALID_FOR: Duration = Duration::from_secs(2 * 60);

/// 16 bytes of id, 8 of expiry, 32 of HMAC.
const CHALLENGE_BYTES: usize = 56;

/// The commands that take a step-up: each value is the command's kind, as
/// its command key records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpAction {
    /// Promoting a member to Owner or Finance (TEAM-05).
    ChangeMemberRole,
    /// Inviting someone as Owner or Finance (TEAM-05).
    InviteMember,
    /// Deciding a request to promote or invite as Owner or Finance (TEAM-05).
    DecideApproval,
    /// Suspending or removing an Owner, or an Owner removing themselves
    /// (TEAM-05, decided by Mwapsam 25 Dec 2026).
    ChangeMemberStatus,
    /// Deciding an offline sale that waits for review, on the reviewer's own
    /// phone (slice 2f): accepting, rejecting or resolving one.
    AcceptHeldSale,
    RejectHeldSale,
    ResolveHeldSale,
    AcceptHeldTicketSale,
    RejectHeldTicketSale,
    /// Closing a till whose device is lost, on the manager's own phone, and
    /// voiding what it left open (slice 2c).
    CloseDisconnectedTill,
    VoidDisconnectedSale,
    VoidDisconnectedBill,
    VoidDisconnectedTicketSale,
}

impl StepUpAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChangeMemberRole => "change_member_role",
            Self::InviteMember => "invite_member",
            Self::DecideApproval => "decide_approval",
            Self::ChangeMemberStatus => "change_member_status",
            Self::AcceptHeldSale => "accept_held_sale",
            Self::RejectHeldSale => "reject_held_sale",
            Self::ResolveHeldSale => "resolve_held_sale",
            Self::AcceptHeldTicketSale => "accept_held_ticket_sale",
            Self::RejectHeldTicketSale => "reject_held_ticket_sale",
            Self::CloseDisconnectedTill => "close_disconnected_till",
            Self::VoidDisconnectedSale => "void_disconnected_sale",
            Self::VoidDisconnectedBill => "void_disconnected_bill",
            Self::VoidDisconnectedTicketSale => "void_disconnected_ticket_sale",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::ChangeMemberRole,
            Self::InviteMember,
            Self::DecideApproval,
            Self::ChangeMemberStatus,
            Self::AcceptHeldSale,
            Self::RejectHeldSale,
            Self::ResolveHeldSale,
            Self::AcceptHeldTicketSale,
            Self::RejectHeldTicketSale,
            Self::CloseDisconnectedTill,
            Self::VoidDisconnectedSale,
            Self::VoidDisconnectedBill,
            Self::VoidDisconnectedTicketSale,
        ]
        .into_iter()
        .find(|action| action.as_str() == value)
    }
}

/// What a step-up is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepUpRequest {
    pub session_id: Uuid,
    pub organization_id: Uuid,
    pub action: StepUpAction,
    /// The idempotency key of the command the step-up is for.
    pub request_key: Uuid,
}

fn seal(key: &AuthKey, id: Uuid, request: &StepUpRequest, expires_at_unix: i64) -> [u8; 32] {
    key.mac(&[
        b"step-up-challenge-v2:",
        id.as_bytes(),
        request.session_id.as_bytes(),
        request.organization_id.as_bytes(),
        request.action.as_str().as_bytes(),
        b":",
        request.request_key.as_bytes(),
        &expires_at_unix.to_be_bytes(),
    ])
}

/// A step-up challenge for one request, as the server issues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepUpChallenge {
    id: Uuid,
    expires_at_unix: i64,
    text: String,
}

impl StepUpChallenge {
    /// A new challenge for `request`, valid for [`CHALLENGE_VALID_FOR`] from
    /// `now_unix`.
    pub fn issue(key: &AuthKey, request: &StepUpRequest, now_unix: i64) -> Self {
        let id = new_id();
        let expires_at_unix = now_unix + CHALLENGE_VALID_FOR.as_secs() as i64;
        let mut bytes = Vec::with_capacity(CHALLENGE_BYTES);
        bytes.extend_from_slice(id.as_bytes());
        bytes.extend_from_slice(&expires_at_unix.to_be_bytes());
        bytes.extend_from_slice(&seal(key, id, request, expires_at_unix));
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

    /// What the app signs with its sign-in key: the action and idempotency
    /// key it approves, and the challenge.
    pub fn signed_message(action: StepUpAction, request_key: Uuid, text: &str) -> Vec<u8> {
        format!(
            "scanpay-step-up-v2:{}:{request_key}:{text}",
            action.as_str()
        )
        .into_bytes()
    }

    /// Checks a challenge as presented with the app's DER signature: sealed
    /// by this server for exactly `request`, unexpired at `now_unix`, and
    /// signed by the session's device key over the request and challenge.
    /// Returns the challenge's id and expiry: the step-up result takes both.
    pub fn verify(
        key: &AuthKey,
        text: &str,
        request: &StepUpRequest,
        device: &DeviceKey,
        signature: &[u8],
        now_unix: i64,
    ) -> Result<(Uuid, i64), ChallengeError> {
        let bytes = URL_SAFE_NO_PAD
            .decode(text)
            .map_err(|_| ChallengeError::Invalid)?;
        if bytes.len() != CHALLENGE_BYTES {
            return Err(ChallengeError::Invalid);
        }
        let id = Uuid::from_slice(&bytes[..16]).map_err(|_| ChallengeError::Invalid)?;
        let expires_at_unix = i64::from_be_bytes(bytes[16..24].try_into().expect("8 bytes"));
        if !same(&bytes[24..], &seal(key, id, request, expires_at_unix)) {
            return Err(ChallengeError::Invalid);
        }
        if expires_at_unix <= now_unix {
            return Err(ChallengeError::Expired);
        }
        device
            .verify(
                &Self::signed_message(request.action, request.request_key, text),
                signature,
            )
            .map_err(|_| ChallengeError::Invalid)?;
        Ok((id, expires_at_unix))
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

    fn request() -> StepUpRequest {
        StepUpRequest {
            session_id: Uuid::now_v7(),
            organization_id: Uuid::now_v7(),
            action: StepUpAction::ChangeMemberRole,
            request_key: Uuid::now_v7(),
        }
    }

    fn signed(signing: &SigningKey, request: &StepUpRequest, text: &str) -> Vec<u8> {
        sign(
            signing,
            &StepUpChallenge::signed_message(request.action, request.request_key, text),
        )
    }

    #[test]
    fn the_actions_are_the_commands_that_take_a_step_up() {
        for (action, kind) in [
            (StepUpAction::ChangeMemberRole, "change_member_role"),
            (StepUpAction::InviteMember, "invite_member"),
            (StepUpAction::DecideApproval, "decide_approval"),
            (StepUpAction::ChangeMemberStatus, "change_member_status"),
            (StepUpAction::AcceptHeldSale, "accept_held_sale"),
            (StepUpAction::RejectHeldSale, "reject_held_sale"),
            (StepUpAction::ResolveHeldSale, "resolve_held_sale"),
            (
                StepUpAction::AcceptHeldTicketSale,
                "accept_held_ticket_sale",
            ),
            (
                StepUpAction::RejectHeldTicketSale,
                "reject_held_ticket_sale",
            ),
        ] {
            assert_eq!(action.as_str(), kind);
            assert_eq!(StepUpAction::parse(kind), Some(action));
        }
        assert_eq!(StepUpAction::parse("void_sale"), None);
    }

    #[test]
    fn a_challenge_signed_for_its_request_verifies_until_it_expires() {
        let (signing, device) = app(1);
        let request = request();
        let challenge = StepUpChallenge::issue(&key(), &request, NOW);
        assert_eq!(challenge.expires_at_unix(), NOW + 120);
        let text = challenge.as_str();
        let signature = signed(&signing, &request, text);
        let check = |now| StepUpChallenge::verify(&key(), text, &request, &device, &signature, now);
        assert_eq!(check(NOW + 119), Ok((challenge.id, NOW + 120)));
        assert_eq!(check(NOW + 120), Err(ChallengeError::Expired));
    }

    #[test]
    fn a_challenge_is_bound_to_its_session_organization_action_and_request() {
        let (signing, device) = app(2);
        let request = request();
        let text = StepUpChallenge::issue(&key(), &request, NOW)
            .as_str()
            .to_owned();
        let others = [
            (
                StepUpRequest {
                    session_id: Uuid::now_v7(),
                    ..request
                },
                "another session",
            ),
            (
                StepUpRequest {
                    organization_id: Uuid::now_v7(),
                    ..request
                },
                "another organization",
            ),
            (
                StepUpRequest {
                    action: StepUpAction::InviteMember,
                    ..request
                },
                "another action",
            ),
            (
                StepUpRequest {
                    request_key: Uuid::now_v7(),
                    ..request
                },
                "another request",
            ),
        ];
        for (other, why) in others {
            // Signed honestly for the other request: the seal still refuses it.
            let signature = signed(&signing, &other, &text);
            assert_eq!(
                StepUpChallenge::verify(&key(), &text, &other, &device, &signature, NOW),
                Err(ChallengeError::Invalid),
                "{why}"
            );
        }
        for (other, why) in [
            (
                StepUpRequest {
                    action: StepUpAction::InviteMember,
                    ..request
                },
                "signed for another action",
            ),
            (
                StepUpRequest {
                    request_key: Uuid::now_v7(),
                    ..request
                },
                "signed for another request",
            ),
        ] {
            let signature = signed(&signing, &other, &text);
            assert_eq!(
                StepUpChallenge::verify(&key(), &text, &request, &device, &signature, NOW),
                Err(ChallengeError::Invalid),
                "{why}"
            );
        }
    }

    #[test]
    fn a_challenge_is_bound_to_the_sessions_key_and_this_server() {
        let (signing, device) = app(3);
        let (other, _) = app(4);
        let request = request();
        let text = StepUpChallenge::issue(&key(), &request, NOW)
            .as_str()
            .to_owned();
        let good = signed(&signing, &request, &text);
        let check = |key: &AuthKey, signature: &[u8]| {
            StepUpChallenge::verify(key, &text, &request, &device, signature, NOW)
        };
        assert!(check(&key(), &good).is_ok());
        assert_eq!(
            check(&AuthKey::new(&[9; 32]).unwrap(), &good),
            Err(ChallengeError::Invalid),
            "another server key"
        );
        assert_eq!(
            check(&key(), &signed(&other, &request, &text)),
            Err(ChallengeError::Invalid),
            "another device's key"
        );
        assert_eq!(check(&key(), b"junk"), Err(ChallengeError::Invalid));
        assert_eq!(
            check(
                &key(),
                &sign(&signing, &CashierChallenge::signed_message(&text))
            ),
            Err(ChallengeError::Invalid),
            "a cashier-session signature is not a step-up"
        );
    }

    #[test]
    fn a_cashier_challenge_is_not_a_step_up_challenge() {
        let (signing, device) = app(5);
        let request = request();
        let cashier = CashierChallenge::issue(&key(), request.session_id, NOW);
        let text = cashier.as_str();
        let signature = signed(&signing, &request, text);
        assert_eq!(
            StepUpChallenge::verify(&key(), text, &request, &device, &signature, NOW),
            Err(ChallengeError::Invalid)
        );
    }

    #[test]
    fn a_tampered_or_malformed_challenge_is_invalid() {
        let (signing, device) = app(6);
        let request = request();
        let text = StepUpChallenge::issue(&key(), &request, NOW)
            .as_str()
            .to_owned();
        let mut bytes = URL_SAFE_NO_PAD.decode(&text).unwrap();
        bytes[16..24].copy_from_slice(&(NOW + 10_000).to_be_bytes());
        for bad in [
            URL_SAFE_NO_PAD.encode(&bytes),
            "not base64!".to_owned(),
            "AAAA".to_owned(),
        ] {
            let signature = signed(&signing, &request, &bad);
            assert_eq!(
                StepUpChallenge::verify(&key(), &bad, &request, &device, &signature, NOW),
                Err(ChallengeError::Invalid),
                "{bad}"
            );
        }
    }
}
