//! `activate_founding_membership` (Organization 0.4 §5.1, §6.2; CR-3) against
//! real PostgreSQL with the real roles: the founder of a new organization
//! becomes its active Owner when organization consumes `organization.created`.
//!
//! The event is delivered by the worker once it exists; these tests call the
//! command as that consumer will. Needs `SCANPAY_TEST_ADMIN_URL`. Uses
//! `scanpay_organization_founding_test`. Each test uses its own organization.

use scanpay_organization::{db, domain::OrganizationCreated};
use scanpay_tx::{Authenticated, Outcome, ReadTx, domain::Retail, testing};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_organization_founding_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

fn id(n: u32) -> Uuid {
    format!("0193b3a0-0000-7000-8000-{n:012x}").parse().unwrap()
}

fn org(n: u32) -> OrganizationId {
    OrganizationId::try_from(id(0x0100_0000 + n)).unwrap()
}

fn founder(n: u32) -> Uuid {
    id(0x0200_0000 + n)
}

/// `organization.created` as shared writes it (04 §8.0.4).
fn created(event_n: u32, org_n: u32, founder_n: u32) -> OrganizationCreated {
    let payload = json!({
        "organization_id": org(org_n).as_uuid(),
        "founding_user_id": founder(founder_n),
    });
    OrganizationCreated::from_event(id(0x0400_0000 + event_n), &payload, "req-founding").unwrap()
}

#[tokio::test]
async fn org_founding_the_founder_becomes_the_active_owner() {
    let pool = pool().await;
    let completed = db::activate_founding_membership(&pool, &created(1, 1, 1))
        .await
        .unwrap();
    let Outcome::Succeeded(result) = &completed.outcome else {
        panic!("{completed:?}")
    };
    let membership: Uuid = result["membership_id"].as_str().unwrap().parse().unwrap();

    let mut su = superuser().await;
    let row: (Uuid, Uuid, String, String, bool, i32) = sqlx::query_as(
        "SELECT organization_id, user_id, role_code, status, founding, version \
         FROM organization.memberships WHERE id = $1",
    )
    .bind(membership)
    .fetch_one(&mut su)
    .await
    .unwrap();
    assert_eq!(
        row,
        (
            org(1).as_uuid(),
            founder(1),
            "owner".into(),
            "active".into(),
            true,
            1
        )
    );

    let transition: (i32, String, Option<String>, String, String, String) = sqlx::query_as(
        "SELECT membership_version, transition_type, from_status, to_status, to_role_code, \
                actor_kind \
         FROM organization.membership_transitions WHERE membership_id = $1",
    )
    .bind(membership)
    .fetch_one(&mut su)
    .await
    .unwrap();
    assert_eq!(
        transition,
        (
            1,
            "activated".into(),
            None,
            "active".into(),
            "owner".into(),
            "system".into()
        )
    );

    let head: i64 = sqlx::query_scalar(
        "SELECT aggregate_version FROM organization.org_access_heads WHERE organization_id = $1",
    )
    .bind(org(1).as_uuid())
    .fetch_one(&mut su)
    .await
    .unwrap();
    assert_eq!(head, 1);
}

#[tokio::test]
async fn org_founding_publishes_membership_activated_at_the_new_head_version() {
    let pool = pool().await;
    let completed = db::activate_founding_membership(&pool, &created(2, 2, 2))
        .await
        .unwrap();
    let Outcome::Succeeded(result) = &completed.outcome else {
        panic!("{completed:?}")
    };
    let (event_type, aggregate_type, aggregate_id, version, payload): (
        String,
        String,
        Uuid,
        i64,
        Value,
    ) = sqlx::query_as(
        "SELECT event_type, aggregate_type, aggregate_id, aggregate_version, payload \
         FROM shared.outbox_events WHERE organization_id = $1",
    )
    .bind(org(2).as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (
            event_type.as_str(),
            aggregate_type.as_str(),
            aggregate_id,
            version
        ),
        ("membership.activated", "org_access", org(2).as_uuid(), 1)
    );
    assert_eq!(
        payload,
        json!({
            "membership_id": result["membership_id"],
            "user_id": founder(2),
            "role_code": "owner",
            "founding": true,
            "invitation_id": null,
        })
    );
}

#[tokio::test]
async fn org_founding_a_redelivered_event_changes_nothing() {
    let pool = pool().await;
    let first = db::activate_founding_membership(&pool, &created(3, 3, 3))
        .await
        .unwrap();
    let again = db::activate_founding_membership(&pool, &created(3, 3, 3))
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(again.outcome, first.outcome);
    let memberships: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization.memberships WHERE organization_id = $1",
    )
    .bind(org(3).as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(memberships, 1);
}

#[tokio::test]
async fn org_founding_a_second_founding_event_is_refused_already_founded() {
    let pool = pool().await;
    db::activate_founding_membership(&pool, &created(4, 4, 4))
        .await
        .unwrap();
    let second = db::activate_founding_membership(&pool, &created(5, 4, 5))
        .await
        .unwrap();
    assert_eq!(second.outcome, Outcome::Refused("already_founded".into()));
    let owners: Vec<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM organization.memberships WHERE organization_id = $1",
    )
    .bind(org(4).as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(owners, [founder(4)]);
}

#[tokio::test]
async fn org_founding_the_owner_holds_every_owner_permission_in_the_contract_view() {
    let pool = pool().await;
    db::activate_founding_membership(&pool, &created(6, 6, 6))
        .await
        .unwrap();
    let mut read = ReadTx::<Retail>::begin(&pool, &Authenticated::for_tests(org(6), founder(6)))
        .await
        .unwrap();
    let permissions: i64 = read
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT count(*) FROM organization.member_permissions_v1 \
                 WHERE user_id = $1 AND role_code = 'owner' AND membership_status = 'active'",
            )
            .bind(founder(6)),
        )
        .await
        .unwrap();
    read.finish().await.unwrap();
    assert_eq!(
        permissions, 26,
        "the Owner's twenty-six permissions (DEC-31, with return.authorize, refund.request, \
         team.approve, data.export, stock.manage, branch.manage, customer.manage, \
         customer.read, tax.manage, tax.read, report.rebuild, sync.review, table.manage and transit.manage)"
    );

    let mut other = ReadTx::<Retail>::begin(&pool, &Authenticated::for_tests(org(7), founder(6)))
        .await
        .unwrap();
    let elsewhere: i64 = other
        .fetch_scalar(sqlx::query_scalar(
            "SELECT count(*) FROM organization.member_permissions_v1",
        ))
        .await
        .unwrap();
    assert_eq!(elsewhere, 0, "another organization's session sees nothing");
}

/// `organization.created` as the dispatcher hands it over.
fn outbox_event(event_n: u32, payload: Value) -> scanpay_tx::OutboxEvent {
    scanpay_tx::OutboxEvent {
        event_id: id(0x0400_0000 + event_n),
        event_type: "organization.created".into(),
        event_version: 1,
        producer: "shared".into(),
        organization_id: payload["organization_id"]
            .as_str()
            .and_then(|s| s.parse::<Uuid>().ok())
            .and_then(|u| OrganizationId::try_from(u).ok()),
        aggregate_type: "organization".into(),
        aggregate_id: Uuid::now_v7(),
        aggregate_version: 1,
        correlation_id: "req-consumer".into(),
        payload,
        attempts: 0,
    }
}

#[tokio::test]
async fn the_consumer_activates_the_founder_and_replays_on_redelivery() {
    let pool = pool().await;
    let event = outbox_event(
        8,
        json!({ "organization_id": org(8).as_uuid(), "founding_user_id": founder(8) }),
    );
    scanpay_organization::consumers::organization_created(&pool, &event)
        .await
        .unwrap();
    scanpay_organization::consumers::organization_created(&pool, &event)
        .await
        .unwrap();
    let owners: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT user_id, role_code FROM organization.memberships WHERE organization_id = $1",
    )
    .bind(org(8).as_uuid())
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(owners, [(founder(8), "owner".to_owned())]);
}

#[tokio::test]
async fn the_consumer_reports_a_malformed_event_and_writes_nothing() {
    let pool = pool().await;
    let event = outbox_event(9, json!({ "organization_id": org(9).as_uuid() }));
    let result = scanpay_organization::consumers::organization_created(&pool, &event).await;
    assert!(
        matches!(result, Err(scanpay_tx::ConsumeError::Malformed)),
        "{result:?}"
    );
    let keys: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization.command_keys WHERE organization_id = $1",
    )
    .bind(org(9).as_uuid())
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(keys, 0);
}

#[tokio::test]
async fn usr_01_an_accepted_founding_claim_makes_its_owner_the_founder_with_the_product() {
    let pool = pool().await;
    let mut event = outbox_event(
        20,
        json!({
            "organization_id": org(20).as_uuid(),
            "founding_claim_id": Uuid::now_v7(),
            "founding_user_id": founder(20),
            "product": "restaurant",
        }),
    );
    event.event_type = "founding_claim.accepted".into();
    event.aggregate_type = "founding_claim".into();
    event.aggregate_version = 2;
    scanpay_organization::consumers::founding_claim_accepted(&pool, &event)
        .await
        .unwrap();
    scanpay_organization::consumers::founding_claim_accepted(&pool, &event)
        .await
        .unwrap();
    let mut admin = superuser().await;
    let owners: Vec<(Uuid, String, bool)> = sqlx::query_as(
        "SELECT user_id, role_code, founding FROM organization.memberships \
         WHERE organization_id = $1",
    )
    .bind(org(20).as_uuid())
    .fetch_all(&mut admin)
    .await
    .unwrap();
    assert_eq!(owners, [(founder(20), "owner".to_owned(), true)]);
    let product: String = sqlx::query_scalar(
        "SELECT product FROM organization.business_settings WHERE organization_id = $1",
    )
    .bind(org(20).as_uuid())
    .fetch_one(&mut admin)
    .await
    .unwrap();
    assert_eq!(product, "restaurant");
}

#[tokio::test]
async fn an_accepted_claim_for_another_organization_than_its_envelope_is_malformed() {
    let pool = pool().await;
    let mut event = outbox_event(
        21,
        json!({
            "organization_id": org(21).as_uuid(),
            "founding_claim_id": Uuid::now_v7(),
            "founding_user_id": founder(21),
            "product": "retail",
        }),
    );
    event.event_type = "founding_claim.accepted".into();
    event.organization_id = Some(org(22));
    let result = scanpay_organization::consumers::founding_claim_accepted(&pool, &event).await;
    assert!(
        matches!(result, Err(scanpay_tx::ConsumeError::Malformed)),
        "{result:?}"
    );
}
