//! ScanPay staff's approved suspension or removal of an Owner (slice S),
//! carried out by organization, against real PostgreSQL with the real roles:
//! only with exactly two active Owners, so the last one always stays.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_organization_owner_actions_test`.

use scanpay_organization::db::team::{OwnerActionApproved, apply_owner_action};
use scanpay_tx::{CommandError, Completed, Outcome, testing};
use scanpay_types::OrganizationId;
use serde_json::{Value, json};
use sqlx::{Connection, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_organization_owner_actions_test"))
        .await
        .clone()
}

/// An organization with `count` active Owners, users `n` onwards.
async fn shop(n: u32, count: u32) -> (OrganizationId, Vec<Uuid>) {
    let options = options().await;
    let first = testing::seed_user(&options, n).await.user_id;
    let org = testing::seed_organization(&options, first, "active").await;
    let mut owners = vec![first];
    for offset in 1..count {
        let owner = testing::seed_user(&options, n + offset).await.user_id;
        testing::seed_member(&options, org, owner, "owner", "active").await;
        owners.push(owner);
    }
    (org, owners)
}

async fn apply(
    org: OrganizationId,
    event: Uuid,
    owner: Uuid,
    remove: bool,
) -> Result<Completed, CommandError> {
    let pool = testing::app_pool(&options().await, 2).await;
    let approved = OwnerActionApproved {
        owner_action_id: event,
        owner_user_id: owner,
        remove,
        version: 2,
    };
    apply_owner_action(&pool, org, event, "req", approved).await
}

fn lapse_reason(result: Result<Completed, CommandError>) -> Value {
    match result.unwrap().outcome {
        Outcome::Succeeded(value) => value["lapse_reason"].clone(),
        Outcome::Refused(code) => panic!("refused {code}"),
    }
}

async fn statuses(org: OrganizationId) -> Vec<String> {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    sqlx::query_scalar(
        "SELECT status FROM organization.memberships WHERE organization_id = $1 ORDER BY status",
    )
    .bind(org.as_uuid())
    .fetch_all(&mut conn)
    .await
    .unwrap()
}

#[tokio::test]
async fn slice_s_one_of_two_owners_is_suspended_or_removed_once() {
    for (n, remove, ended) in [(10, false, "suspended"), (20, true, "revoked")] {
        let (org, owners) = shop(n, 2).await;
        let event = Uuid::now_v7();
        assert_eq!(
            lapse_reason(apply(org, event, owners[0], remove).await),
            Value::Null
        );
        assert_eq!(statuses(org).await, ["active", ended]);
        let again = apply(org, event, owners[0], remove).await.unwrap();
        assert!(again.replayed, "a redelivery changes nothing");

        // The other is now the last active Owner, and stays.
        let last = apply(org, Uuid::now_v7(), owners[1], remove).await;
        assert_eq!(lapse_reason(last), json!("not_two_owners"));
        assert_eq!(statuses(org).await, ["active", ended]);
    }
}

#[tokio::test]
async fn slice_s_an_action_lapses_when_the_owners_changed() {
    let (org, owners) = shop(30, 3).await;
    let three = apply(org, Uuid::now_v7(), owners[0], true).await;
    assert_eq!(lapse_reason(three), json!("not_two_owners"));
    let (org, owners) = shop(40, 2).await;
    testing::set_member_status(&options().await, org, owners[0], "suspended").await;
    let changed = apply(org, Uuid::now_v7(), owners[0], true).await;
    assert_eq!(lapse_reason(changed), json!("owner_changed"));
    assert_eq!(statuses(org).await, ["active", "suspended"]);
}

/// Two approved for the same business at once: one is carried out, the other
/// finds a single Owner left.
#[tokio::test]
async fn slice_s_two_at_once_never_end_both_owners() {
    let (org, owners) = shop(50, 2).await;
    let (one, two) = tokio::join!(
        apply(org, Uuid::now_v7(), owners[0], true),
        apply(org, Uuid::now_v7(), owners[1], true),
    );
    let mut reasons = [lapse_reason(one), lapse_reason(two)];
    reasons.sort_by_key(Value::is_null);
    assert_eq!(reasons, [json!("not_two_owners"), Value::Null]);
    assert_eq!(statuses(org).await, ["active", "revoked"]);
}
