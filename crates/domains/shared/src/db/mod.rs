//! Database access for `shared`. Reads and writes only the `shared` schema,
//! always through a `scanpay-tx` handle.

pub mod auth;
pub mod branch;
pub mod business_lookup;
pub mod cashier;
pub mod device;
pub mod outbox;
pub mod owner_action;
pub mod pin;
pub mod registration;
pub mod review_alert;
pub mod staff;
pub mod step_up;

pub use business_lookup::{FoundBusiness, FoundBusinesses, FoundOwner, look_up_business};
pub use owner_action::{
    OrganizationOwner, OrganizationOwners, OwnerAction, approve_owner_action, co_owner_phones,
    moved_numbers, organization_owners, owner_actions, reject_owner_action, request_owner_action,
    withdraw_owner_action,
};
pub use registration::{
    ClaimRecord, FoundingClaim, MyOrganization, RegisteredBusiness, RegisteredBusinessDetail,
    RegisteredBusinessPage, SEARCH_MAX, accept_founding_claim, cancel_founding_claim,
    correct_registration, issue_founding_claim, my_founding_claims, my_organizations,
    registered_business, registered_businesses,
};
pub use staff::{
    MyStaffInvitation, StaffGrant, StaffInvitation, accept_staff_invitation, invite_staff,
    my_staff_invitations, revoke_staff_grant, revoke_staff_invitation, staff_grants,
    staff_invitations,
};

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, ReadTx,
    SignedIn, domain::Shared,
};
use scanpay_types::IdempotencyKey;
use serde_json::json;
use sqlx::PgPool;

use crate::domain::{branch::ContactChange, registration::Registration};

/// The staff scope that registers businesses (decided by Mwapsam 27 Dec 2026).
pub(crate) const REGISTER_BUSINESS: &str = "register_business";

/// Whether the context user holds an active staff grant for `scope`.
pub(crate) const HOLDS_GRANT: &str = "SELECT shared.holds_staff_scope($1)";

/// `create_organization` (04 §8.0.4; decided by Mwapsam 27 Dec 2026: ScanPay
/// registers businesses, nobody signs up alone): only a staff member holding
/// `register_business`, else `not_permitted`; refused `user_held` while the
/// caller is held. The organization starts `active` with its TPIN, its
/// default branch (by trigger) and a founding claim for the owner's phone,
/// valid 30 days, and no member: the staff member never becomes one.
/// `organization.created` v2 names the claim, not a founder; the owner
/// becomes Owner by accepting the claim (`accept_founding_claim`).
pub async fn create_organization(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &Registration,
) -> Result<Completed, CommandError> {
    // Checked before the key, so a refusal keeps nothing; rechecked inside.
    let mut read = ReadTx::<Shared>::begin_user(pool, signed_in).await?;
    let staff: bool = read
        .fetch_scalar(sqlx::query_scalar(HOLDS_GRANT).bind(REGISTER_BUSINESS))
        .await?;
    read.finish().await?;
    if !staff {
        return Err(CommandError::Refused("not_permitted"));
    }
    let command = Command::new(
        "create_organization",
        key,
        Fingerprint::new(2, &request.canonical()),
        correlation_id,
    );
    let staff_id = signed_in.user_id();
    CommandTx::run_before_organization(pool, signed_in, command, |tx: &mut CommandTx<Shared>| {
        // The handler owns its inputs (HandlerFuture), and reruns on a
        // retry, so it takes a fresh copy each time.
        let request = request.clone();
        Box::pin(async move {
            let still_staff: bool = tx
                .fetch_scalar(sqlx::query_scalar(HOLDS_GRANT).bind(REGISTER_BUSINESS))
                .await?;
            if !still_staff {
                return Ok(Decision::Refuse {
                    code: "not_permitted",
                });
            }
            let id = tx.organization_id().as_uuid();
            let organization = request.organization();
            let product = organization.product().as_str();
            tx.execute(
                sqlx::query(
                    "INSERT INTO shared.organizations \
                     (id, legal_name, trading_name, status, created_by_user_id, created_at, \
                      version, tpin) \
                     VALUES ($1, $2, $3, 'active', $4, clock_timestamp(), 1, $5)",
                )
                .bind(id)
                .bind(organization.legal_name())
                .bind(organization.trading_name())
                .bind(staff_id)
                .bind(request.tpin().as_str()),
            )
            .await?;
            registration::set_first_branch(
                tx,
                &ContactChange {
                    phone: request.branch_phone().cloned().map(Some),
                    address: request.branch_address().cloned().map(Some),
                },
            )
            .await?;
            let (claim, expires_at) = registration::insert_claim(
                tx,
                registration::NewClaim {
                    phone: request.owner_phone().as_str(),
                    legal_name: organization.legal_name(),
                    trading_name: organization.trading_name(),
                    tpin: request.tpin().as_str(),
                    product,
                    staff: staff_id,
                },
            )
            .await?;
            Ok(Decision::Commit {
                result: json!({
                    "organization_id": id,
                    "founding_claim_id": claim,
                    "claim_expires_at": expires_at,
                }),
                audit: Audit::new("create_organization", "organization", id),
                events: vec![Event::new(
                    "organization.created",
                    2,
                    "organization",
                    id,
                    1,
                    json!({
                        "organization_id": id,
                        "founding_claim_id": claim,
                        "product": product,
                    }),
                )],
            })
        })
    })
    .await
}
