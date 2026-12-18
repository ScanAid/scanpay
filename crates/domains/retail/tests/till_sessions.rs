//! Till sessions (04 §8.4; POS-01; R-10; DEC-37's safe default) against real
//! PostgreSQL with the real roles: `open_till_session` and
//! `close_till_session` through the POS runner, and the device's current
//! session.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_till_sessions_test`.
//! Each test seeds its own users, organization, till and devices.

use scanpay_retail::{db, domain::till_session::cash_amount};
use scanpay_tx::{
    Cashier, CommandError, Completed, Outcome, authenticate_cashier,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| testing::database("scanpay_retail_till_sessions_test"))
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

async fn member(org: OrganizationId, n: u32, role: &str) -> SeededUser {
    let seeded = user(n).await;
    testing::seed_member(&options().await, org, seeded.user_id, role, "active").await;
    seeded
}

/// An organization founded by `owner` and a till for it.
async fn shop(owner: &SeededUser) -> (OrganizationId, Uuid) {
    let options = options().await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    (org, testing::seed_till(&options, org).await)
}

/// `who` signed in as cashier on a new terminal for `till`.
async fn at_till(
    pool: &PgPool,
    who: &SeededUser,
    org: OrganizationId,
    till: Uuid,
    seed: u8,
) -> Cashier {
    let options = options().await;
    let device = testing::seed_device(&options, org, till, &[seed; 8]).await;
    let seeded = testing::seed_cashier_session(&options, who, org, device).await;
    authenticate_cashier(pool, &seeded.token)
        .await
        .unwrap()
        .unwrap()
}

fn key(n: u32) -> IdempotencyKey {
    format!("0193b3a0-0000-7000-8000-{n:012}").parse().unwrap()
}

async fn open(
    pool: &PgPool,
    cashier: &Cashier,
    n: u32,
    till: Uuid,
    float: i64,
) -> Result<Completed, CommandError> {
    db::open_till_session(
        pool,
        cashier,
        key(n),
        "req-open",
        till,
        cash_amount(float, "ZMW").unwrap(),
    )
    .await
}

async fn close(
    pool: &PgPool,
    cashier: &Cashier,
    n: u32,
    session: Uuid,
    counted: i64,
) -> Result<Completed, CommandError> {
    db::close_till_session(
        pool,
        cashier,
        key(n),
        "req-close",
        session,
        cash_amount(counted, "ZMW").unwrap(),
    )
    .await
}

fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn id_of(value: &Value) -> Uuid {
    value["till_session_id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn pos01_a_cashier_opens_a_session_with_a_float_and_closes_it_when_the_count_matches() {
    let pool = pool().await;
    let owner = user(1).await;
    let (org, till) = shop(&owner).await;
    let cashier_user = member(org, 2, "cashier").await;
    let cashier = at_till(&pool, &cashier_user, org, till, 1).await;

    let opened = succeeded(open(&pool, &cashier, 1, till, 50_000).await);
    assert_eq!(opened["state"], "open");
    assert_eq!(opened["float_minor"], 50_000);
    assert_eq!(opened["currency"], "ZMW");
    let session = id_of(&opened);
    let replay = open(&pool, &cashier, 1, till, 50_000).await.unwrap();
    assert!(replay.replayed);

    let current = db::current_till_session(&pool, &cashier)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (current.till_session_id, current.state.as_str()),
        (session, "open")
    );
    assert_eq!(current.expected_cash_minor, 50_000);

    let closed = succeeded(close(&pool, &cashier, 2, session, 50_000).await);
    assert_eq!(closed["state"], "closed");
    assert_eq!(
        (
            closed["expected_cash_minor"].as_i64(),
            closed["variance_minor"].as_i64()
        ),
        (Some(50_000), Some(0))
    );
    assert!(
        db::current_till_session(&pool, &cashier)
            .await
            .unwrap()
            .is_none()
    );

    let next = succeeded(open(&pool, &cashier, 3, till, 0).await);
    assert_ne!(id_of(&next), session, "a closed till takes a new session");

    let (device_ref, session_ref): (Uuid, Uuid) = sqlx::query_as(
        "SELECT device_ref, session_ref FROM shared.audit_records \
         WHERE organization_id = $1 AND action = 'open_till_session' AND target_id = $2",
    )
    .bind(org.as_uuid())
    .bind(session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        (device_ref, session_ref),
        (cashier.device_id(), cashier.cashier_session_id())
    );
}

#[tokio::test]
async fn dec37_a_count_with_a_variance_holds_the_session_in_counting() {
    let pool = pool().await;
    let owner = user(3).await;
    let (org, till) = shop(&owner).await;
    let cashier = at_till(&pool, &owner, org, till, 3).await;
    let session = id_of(&succeeded(open(&pool, &cashier, 4, till, 20_000).await));

    let short = succeeded(close(&pool, &cashier, 5, session, 19_000).await);
    assert_eq!(short["state"], "counting");
    assert_eq!(short["variance_minor"], -1_000);
    let current = db::current_till_session(&pool, &cashier)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.state, "counting");
    assert_eq!(
        refused(open(&pool, &cashier, 6, till, 0).await),
        "session_already_open"
    );

    let recount = succeeded(close(&pool, &cashier, 7, session, 20_000).await);
    assert_eq!(recount["state"], "closed");
    let counts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM retail.till_session_counts WHERE till_session_id = $1",
    )
    .bind(session)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(counts, 2, "every count is kept");
    assert_eq!(
        refused(close(&pool, &cashier, 8, session, 20_000).await),
        "session_closed"
    );
}

#[tokio::test]
async fn a_till_has_one_live_session_and_a_device_opens_only_its_own_till() {
    let pool = pool().await;
    let owner = user(4).await;
    let (org, till) = shop(&owner).await;
    let cashier = at_till(&pool, &owner, org, till, 4).await;
    succeeded(open(&pool, &cashier, 9, till, 0).await);
    assert_eq!(
        refused(open(&pool, &cashier, 10, till, 0).await),
        "session_already_open"
    );

    let other_till = testing::seed_till(&options().await, org).await;
    assert_eq!(
        refused(open(&pool, &cashier, 11, other_till, 0).await),
        "till_not_found"
    );
}

#[tokio::test]
async fn r10_only_the_opener_or_an_owner_or_manager_closes_a_session() {
    let pool = pool().await;
    let owner = user(5).await;
    let (org, till) = shop(&owner).await;
    let opener = member(org, 6, "cashier").await;
    let other = member(org, 7, "cashier").await;
    let manager = member(org, 8, "manager").await;
    let opening = at_till(&pool, &opener, org, till, 5).await;
    let session = id_of(&succeeded(open(&pool, &opening, 12, till, 1_000).await));

    let other_cashier = at_till(&pool, &other, org, till, 6).await;
    assert_eq!(
        refused(close(&pool, &other_cashier, 13, session, 1_000).await),
        "not_permitted"
    );
    let managing = at_till(&pool, &manager, org, till, 7).await;
    let closed = succeeded(close(&pool, &managing, 14, session, 1_000).await);
    assert_eq!(closed["state"], "closed");
}

#[tokio::test]
async fn r08_another_organizations_session_is_not_found() {
    let pool = pool().await;
    let owner = user(9).await;
    let (org, till) = shop(&owner).await;
    let stranger = user(10).await;
    let (elsewhere, foreign_till) = shop(&stranger).await;
    let mine = at_till(&pool, &owner, org, till, 9).await;
    let theirs = at_till(&pool, &stranger, elsewhere, foreign_till, 10).await;
    let foreign = id_of(&succeeded(open(&pool, &theirs, 15, foreign_till, 0).await));

    assert_eq!(
        refused(close(&pool, &mine, 16, foreign, 0).await),
        "till_session_not_found"
    );
    assert_eq!(
        refused(close(&pool, &mine, 17, Uuid::now_v7(), 0).await),
        "till_session_not_found"
    );
    assert_eq!(
        refused(open(&pool, &mine, 18, foreign_till, 0).await),
        "till_not_found"
    );
}

#[tokio::test]
async fn dec31_a_viewer_neither_opens_nor_reads_a_till_session() {
    let pool = pool().await;
    let owner = user(11).await;
    let (org, till) = shop(&owner).await;
    let viewer = member(org, 12, "viewer").await;
    let viewing = at_till(&pool, &viewer, org, till, 11).await;
    assert_eq!(
        refused(open(&pool, &viewing, 19, till, 0).await),
        "not_permitted"
    );
    assert!(matches!(
        db::current_till_session(&pool, &viewing).await,
        Err(CommandError::Refused("not_permitted"))
    ));
}
