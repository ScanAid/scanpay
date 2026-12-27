//! Database access for `shared`. Reads and writes only the `shared` schema,
//! always through a `scanpay-tx` handle.

pub mod auth;
pub mod branch;
pub mod cashier;
pub mod device;
pub mod outbox;
pub mod step_up;

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, SignedIn,
    domain::Shared,
};
use scanpay_types::IdempotencyKey;
use serde_json::json;
use sqlx::PgPool;

use crate::domain::NewOrganization;

/// `create_organization` (04 §8.0.4): any signed-in user, refused
/// `user_held` while the user is held. The organization starts `active`,
/// founded by the user, and `organization.created` names the founder (CR-3).
/// The founder's Owner membership is organization's to write when it
/// consumes that event.
pub async fn create_organization(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &NewOrganization,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "create_organization",
        key,
        Fingerprint::new(1, &request.canonical()),
        correlation_id,
    );
    let founder = signed_in.user_id();
    let product = request.product().as_str();
    CommandTx::run_before_organization(pool, signed_in, command, |tx: &mut CommandTx<Shared>| {
        // The handler owns its inputs (HandlerFuture), and reruns on a
        // retry, so it takes a fresh copy each time.
        let request = request.clone();
        Box::pin(async move {
            let id = tx.organization_id().as_uuid();
            tx.execute(
                sqlx::query(
                    "INSERT INTO shared.organizations \
                 (id, legal_name, trading_name, status, created_by_user_id, created_at, version) \
                 VALUES ($1, $2, $3, 'active', $4, clock_timestamp(), 1)",
                )
                .bind(id)
                .bind(request.legal_name())
                .bind(request.trading_name())
                .bind(founder),
            )
            .await?;
            Ok(Decision::Commit {
                result: json!({ "organization_id": id }),
                audit: Audit::new("create_organization", "organization", id),
                events: vec![Event::new(
                    "organization.created",
                    1,
                    "organization",
                    id,
                    1,
                    json!({
                        "organization_id": id,
                        "founding_user_id": founder,
                        "product": product,
                    }),
                )],
            })
        })
    })
    .await
}
