//! `create_till` and `list_tills` (04 §8.4; POS-01) against real PostgreSQL
//! with the real roles: `till.manage` to create (DEC-31), any active member
//! to list (05 §2), retail's command keys, the stored `till_code_taken`
//! refusal and organization isolation.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_tills_test`. Each
//! test seeds its own users and organization, so the tests run in parallel.

use scanpay_retail::{db, domain::till::NewTill};
use scanpay_tx::{
    CommandError, Completed, Outcome, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_retail_tills_test"))
        .await
        .clone()
}

async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

async fn pool() -> PgPool {
    testing::app_pool(&options().await, 2).await
}

async fn user(n: u32) -> SeededUser {
    testing::seed_user(&options().await, n).await
}

async fn organization(owner: &SeededUser) -> OrganizationId {
    testing::seed_organization(&options().await, owner.user_id, "active").await
}

async fn bound(pool: &PgPool, user: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, user, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

fn till(code: &str, name: &str) -> NewTill {
    NewTill::parse(code, name).unwrap()
}

async fn create(
    pool: &PgPool,
    caller: &SignedIn,
    n: u32,
    request: &NewTill,
) -> Result<Completed, CommandError> {
    db::create_till(pool, caller, key(n), "req-tills", request, None).await
}

fn succeeded(done: &Completed) -> &serde_json::Value {
    match &done.outcome {
        Outcome::Succeeded(result) => result,
        other => panic!("expected success, got {other:?}"),
    }
}

#[tokio::test]
async fn pos01_an_owner_creates_an_active_till_with_its_audit_record() {
    let pool = pool().await;
    let owner = user(1).await;
    let org = organization(&owner).await;
    let caller = bound(&pool, &owner, org).await;

    let done = create(&pool, &caller, 1, &till("t01", "Front counter"))
        .await
        .unwrap();
    assert!(!done.replayed);
    let result = succeeded(&done);
    assert_eq!(result["code"], "T01");
    assert_eq!(result["name"], "Front counter");
    assert_eq!(result["status"], "active");
    let id: Uuid = result["till_id"].as_str().unwrap().parse().unwrap();

    let (seq, creator): (i64, Uuid) = sqlx::query_as(
        "SELECT next_receipt_seq, created_by_user_id FROM retail.tills WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!((seq, creator), (1, owner.user_id));
    let audits: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM shared.audit_records \
         WHERE action = 'create_till' AND target_id = $1 AND producer = 'retail' \
           AND actor_ref = $2",
    )
    .bind(id)
    .bind(owner.user_id)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn a_retry_replays_and_the_same_key_with_another_body_conflicts() {
    let pool = pool().await;
    let owner = user(2).await;
    let org = organization(&owner).await;
    let caller = bound(&pool, &owner, org).await;

    let first = create(&pool, &caller, 2, &till("T01", "Front"))
        .await
        .unwrap();
    let again = create(&pool, &caller, 2, &till("t01", " Front "))
        .await
        .unwrap();
    assert!(again.replayed);
    assert_eq!(succeeded(&first), succeeded(&again));

    let other = create(&pool, &caller, 2, &till("T02", "Back")).await;
    assert!(matches!(other, Err(CommandError::IdempotencyConflict)));
}

#[tokio::test]
async fn a_taken_code_is_refused_and_the_refusal_is_stored() {
    let pool = pool().await;
    let owner = user(3).await;
    let org = organization(&owner).await;
    let caller = bound(&pool, &owner, org).await;
    create(&pool, &caller, 3, &till("T01", "Front"))
        .await
        .unwrap();

    let taken = create(&pool, &caller, 4, &till("t01", "Other"))
        .await
        .unwrap();
    assert_eq!(taken.outcome, Outcome::Refused("till_code_taken".into()));
    let replay = create(&pool, &caller, 4, &till("T01", "Other"))
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, Outcome::Refused("till_code_taken".into()));
}

#[tokio::test]
async fn dec31_a_manager_may_and_a_cashier_may_not_manage_tills_but_every_role_reads_them() {
    let pool = pool().await;
    let (owner, manager, cashier) = (user(4).await, user(5).await, user(6).await);
    let org = organization(&owner).await;
    let options = options().await;
    testing::seed_member(&options, org, manager.user_id, "manager", "active").await;
    testing::seed_member(&options, org, cashier.user_id, "cashier", "active").await;

    let as_manager = bound(&pool, &manager, org).await;
    create(&pool, &as_manager, 5, &till("T01", "Front"))
        .await
        .unwrap();

    let as_cashier = bound(&pool, &cashier, org).await;
    let refused = create(&pool, &as_cashier, 6, &till("T02", "Back")).await;
    assert!(matches!(
        refused,
        Err(CommandError::Refused("not_permitted"))
    ));
    let listed = db::list_tills(&pool, &as_cashier).await.unwrap();
    assert_eq!(listed.len(), 1, "05 §2: all roles read tills");
}

#[tokio::test]
async fn r08_tills_are_listed_by_code_and_only_in_their_organization() {
    let pool = pool().await;
    let (a, b) = (user(7).await, user(8).await);
    let (org_a, org_b) = (organization(&a).await, organization(&b).await);
    let (caller_a, caller_b) = (bound(&pool, &a, org_a).await, bound(&pool, &b, org_b).await);
    create(&pool, &caller_a, 7, &till("T02", "Back"))
        .await
        .unwrap();
    create(&pool, &caller_a, 8, &till("T01", "Front"))
        .await
        .unwrap();
    create(&pool, &caller_b, 9, &till("T01", "Other shop"))
        .await
        .unwrap();

    let tills = db::list_tills(&pool, &caller_a).await.unwrap();
    let codes: Vec<_> = tills
        .iter()
        .map(|t| (t.code.as_str(), t.name.as_str()))
        .collect();
    assert_eq!(codes, [("T01", "Front"), ("T02", "Back")]);
    assert!(tills.iter().all(|t| t.status == "active"));

    let tills_b = db::list_tills(&pool, &caller_b).await.unwrap();
    assert_eq!(tills_b.len(), 1);
    assert_eq!(tills_b[0].name, "Other shop");
}

#[tokio::test]
async fn a_session_with_no_organization_is_refused() {
    let pool = pool().await;
    let someone = user(9).await;
    let caller = authenticate(&pool, &someone.token).await.unwrap().unwrap();
    let refused = create(&pool, &caller, 10, &till("T01", "Front")).await;
    assert!(matches!(
        refused,
        Err(CommandError::Refused("organization_not_selected"))
    ));
}
