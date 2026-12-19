//! Database access for `organization`. Reads and writes only the `organization` schema,
//! always through a `scanpay-tx` handle.

pub mod team;

use scanpay_tx::{
    Audit, CommandError, CommandTx, Completed, Decision, Event, Fingerprint, SystemCommand,
    domain::Organization,
};
use scanpay_types::new_id;
use serde_json::json;
use sqlx::PgPool;

use crate::domain::OrganizationCreated;

/// Create founding membership (Organization 0.4 §5.1; CR-3): a system
/// command, run when organization consumes `organization.created`, keyed by
/// that event's id so a redelivery replays. The founder becomes the active
/// Owner, with `founding` set. Refused `already_founded` if the organization
/// has any membership.
pub async fn activate_founding_membership(
    pool: &PgPool,
    created: &OrganizationCreated,
) -> Result<Completed, CommandError> {
    let command = SystemCommand::new(
        "activate_founding_membership",
        created.event_id(),
        Fingerprint::new(1, &created.canonical()),
        created.correlation_id(),
    );
    let organization = created.organization_id().as_uuid();
    let founder = created.founding_user_id();
    CommandTx::run_system(
        pool,
        created.organization_id(),
        command,
        move |tx: &mut CommandTx<Organization>| {
            Box::pin(async move {
                // Lock the access head first (0.4 §5.0), creating it if this
                // is the organization's first access command.
                tx.execute(
                    sqlx::query(
                        "INSERT INTO organization.org_access_heads \
                         (organization_id, aggregate_version, created_at) \
                         VALUES ($1, 0, clock_timestamp()) ON CONFLICT DO NOTHING",
                    )
                    .bind(organization),
                )
                .await?;
                let _version: i64 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT aggregate_version FROM organization.org_access_heads \
                             WHERE organization_id = $1 FOR UPDATE",
                        )
                        .bind(organization),
                    )
                    .await?;

                let founded: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM organization.memberships \
                             WHERE organization_id = $1)",
                        )
                        .bind(organization),
                    )
                    .await?;
                if founded {
                    return Ok(Decision::Refuse {
                        code: "already_founded",
                    });
                }

                // One evaluation instant, taken after the lock, for the
                // membership and its history row.
                let membership = new_id();
                tx.execute(
                    sqlx::query(
                        "WITH t AS (SELECT clock_timestamp() AS at), \
                              m AS (INSERT INTO organization.memberships \
                                    (id, organization_id, user_id, role_code, status, joined_at, \
                                     founding, version) \
                                    SELECT $1, $2, $3, 'owner', 'active', at, true, 1 FROM t) \
                         INSERT INTO organization.membership_transitions \
                             (id, organization_id, membership_id, membership_version, \
                              transition_type, to_status, to_role_code, reason_code, actor_kind, \
                              occurred_at) \
                         SELECT $4, $2, $1, 1, 'activated', 'active', 'owner', 'founded', \
                                'system', at FROM t",
                    )
                    .bind(membership)
                    .bind(organization)
                    .bind(founder)
                    .bind(new_id()),
                )
                .await?;
                let version: i64 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "UPDATE organization.org_access_heads \
                             SET aggregate_version = aggregate_version + 1 \
                             WHERE organization_id = $1 RETURNING aggregate_version",
                        )
                        .bind(organization),
                    )
                    .await?;

                Ok(Decision::Commit {
                    result: json!({ "membership_id": membership }),
                    audit: Audit::new("activate_founding_membership", "membership", membership),
                    events: vec![Event::new(
                        "membership.activated",
                        1,
                        "org_access",
                        organization,
                        version,
                        json!({
                            "membership_id": membership,
                            "user_id": founder,
                            "role_code": "owner",
                            "founding": true,
                            "invitation_id": null,
                        }),
                    )],
                })
            })
        },
    )
    .await
}
