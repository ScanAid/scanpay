//! A shop with one member of each role, for the commerce tests. Each test
//! binary has its own database, `scanpay_commerce_<test>_test`.

// Each test binary uses its own part of this module.
#![allow(dead_code)]

use scanpay_tx::{
    CommandError, Completed, Outcome, SignedIn, authenticate,
    testing::{self, SeededUser},
};
use scanpay_types::{IdempotencyKey, OrganizationId};
use serde_json::Value;
use sqlx::{Connection, PgConnection, PgPool, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

pub async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| {
            testing::database(concat!(
                "scanpay_commerce_",
                env!("CARGO_CRATE_NAME"),
                "_test"
            ))
        })
        .await
        .clone()
}

pub async fn superuser() -> PgConnection {
    PgConnection::connect_with(&options().await).await.unwrap()
}

pub async fn pool() -> PgPool {
    testing::app_pool(&options().await, 4).await
}

pub fn key() -> IdempotencyKey {
    Uuid::now_v7().to_string().parse().unwrap()
}

pub fn succeeded(result: Result<Completed, CommandError>) -> Value {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Succeeded(value)) => value,
        other => panic!("expected success, got {other:?}"),
    }
}

pub fn refused(result: Result<Completed, CommandError>) -> String {
    match result.map(|c| c.outcome) {
        Ok(Outcome::Refused(code)) => code,
        Err(CommandError::Refused(code)) => code.to_owned(),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

pub fn uuid(value: &Value, field: &str) -> Uuid {
    value[field].as_str().unwrap().parse().unwrap()
}

/// An organization with an Owner, a Manager, a Finance member, a Cashier and
/// a Viewer, each signed in to it.
pub struct Shop {
    pub org: OrganizationId,
    pub owner: SignedIn,
    pub manager: SignedIn,
    pub finance: SignedIn,
    pub cashier: SignedIn,
    pub viewer: SignedIn,
}

async fn signed_in(pool: &PgPool, who: &SeededUser, org: OrganizationId) -> SignedIn {
    let token = testing::seed_bound_session(&options().await, who, org).await;
    authenticate(pool, &token).await.unwrap().unwrap()
}

/// `n` makes the members' phones unique: give each test its own, 10 apart.
pub async fn shop(n: u32) -> Shop {
    let pool = pool().await;
    let options = options().await;
    let owner = testing::seed_user(&options, n).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    let mut signed = vec![signed_in(&pool, &owner, org).await];
    for (offset, role) in [
        (1, "manager"),
        (2, "finance"),
        (3, "cashier"),
        (4, "viewer"),
    ] {
        let who = testing::seed_user(&options, n + offset).await;
        testing::seed_member(&options, org, who.user_id, role, "active").await;
        signed.push(signed_in(&pool, &who, org).await);
    }
    let mut signed = signed.into_iter();
    Shop {
        org,
        owner: signed.next().unwrap(),
        manager: signed.next().unwrap(),
        finance: signed.next().unwrap(),
        cashier: signed.next().unwrap(),
        viewer: signed.next().unwrap(),
    }
}
