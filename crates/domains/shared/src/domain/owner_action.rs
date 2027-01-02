//! ScanPay staff actions on Owners (slice S; decided by Mwapsam 27 Dec 2026):
//! what may be asked and with which identity check. Pure rules only.

use scanpay_types::PhoneE164;
use serde::Serialize;
use uuid::Uuid;

use super::registration::EndReason;

/// How staff checked who they are dealing with. Only that it was done, and
/// how, is kept: no copy and no number of a document. The business name, shop
/// phone and TPIN never count: they are printed on every receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityCheck {
    /// An ID document matching the registered owner, and a call back to the
    /// number on record.
    DocumentAndCallBack,
    /// The same document, seen in person: the only check when the number on
    /// record is the lost one.
    DocumentInPerson,
}

impl IdentityCheck {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DocumentAndCallBack => "document_and_call_back",
            Self::DocumentInPerson => "document_in_person",
        }
    }
}

/// What staff ask for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OwnerChange {
    Suspend,
    Remove,
    MoveNumber { new_phone: PhoneE164 },
}

impl OwnerChange {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Suspend => "suspend",
            Self::Remove => "remove",
            Self::MoveNumber { .. } => "move_number",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidOwnerAction {
    #[error("the kind is suspend, remove or move_number")]
    Kind,
    #[error("the identity check is document_and_call_back or document_in_person")]
    Check,
    #[error("a new phone number is for move_number, which needs one")]
    NewPhone,
    #[error("a lost number can't be called back: check the document in person")]
    LostNumber,
}

impl InvalidOwnerAction {
    /// The API refusal code (400), stable for clients.
    pub fn code(self) -> &'static str {
        match self {
            Self::Kind => "invalid_kind",
            Self::Check => "invalid_identity_check",
            Self::NewPhone => "invalid_new_phone",
            Self::LostNumber => "identity_check_in_person",
        }
    }
}

/// A validated request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerActionRequest {
    owner_user_id: Uuid,
    change: OwnerChange,
    identity_check: IdentityCheck,
    reason: String,
}

impl OwnerActionRequest {
    pub fn new(
        owner_user_id: Uuid,
        kind: &str,
        new_phone: Option<PhoneE164>,
        identity_check: &str,
        reason: &EndReason,
    ) -> Result<Self, InvalidOwnerAction> {
        let change = match (kind, new_phone) {
            ("suspend", None) => OwnerChange::Suspend,
            ("remove", None) => OwnerChange::Remove,
            ("move_number", Some(new_phone)) => OwnerChange::MoveNumber { new_phone },
            ("suspend" | "remove" | "move_number", _) => return Err(InvalidOwnerAction::NewPhone),
            _ => return Err(InvalidOwnerAction::Kind),
        };
        let identity_check = match identity_check {
            "document_and_call_back" => IdentityCheck::DocumentAndCallBack,
            "document_in_person" => IdentityCheck::DocumentInPerson,
            _ => return Err(InvalidOwnerAction::Check),
        };
        if matches!(change, OwnerChange::MoveNumber { .. })
            && identity_check != IdentityCheck::DocumentInPerson
        {
            return Err(InvalidOwnerAction::LostNumber);
        }
        Ok(Self {
            owner_user_id,
            change,
            identity_check,
            reason: reason.as_str().to_owned(),
        })
    }

    pub fn owner_user_id(&self) -> Uuid {
        self.owner_user_id
    }

    pub fn change(&self) -> &OwnerChange {
        &self.change
    }

    pub fn identity_check(&self) -> IdentityCheck {
        self.identity_check
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// The fingerprint's input.
    pub fn canonical(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a request always serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(
        kind: &str,
        phone: Option<&str>,
        check: &str,
    ) -> Result<OwnerActionRequest, InvalidOwnerAction> {
        OwnerActionRequest::new(
            Uuid::nil(),
            kind,
            phone.map(|p| PhoneE164::parse(p).unwrap()),
            check,
            &EndReason::parse("left the business").unwrap(),
        )
    }

    #[test]
    fn slice_s_only_a_move_names_a_new_number() {
        let new = Some("+260971234567");
        for check in ["document_and_call_back", "document_in_person"] {
            assert!(request("suspend", None, check).is_ok());
            assert!(request("remove", None, check).is_ok());
        }
        assert!(request("move_number", new, "document_in_person").is_ok());
        for (kind, phone) in [("suspend", new), ("remove", new), ("move_number", None)] {
            let refused = request(kind, phone, "document_in_person");
            assert_eq!(refused, Err(InvalidOwnerAction::NewPhone), "{kind}");
        }
        let refused = request("close", None, "document_in_person");
        assert_eq!(refused, Err(InvalidOwnerAction::Kind));
    }

    #[test]
    fn slice_s_a_lost_number_is_checked_in_person() {
        let refused = request(
            "move_number",
            Some("+260971234567"),
            "document_and_call_back",
        );
        assert_eq!(refused, Err(InvalidOwnerAction::LostNumber));
        let refused = request("suspend", None, "tpin");
        assert_eq!(refused, Err(InvalidOwnerAction::Check));
    }
}
