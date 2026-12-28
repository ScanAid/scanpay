//! Closed sign-up (slice 1a; ScanPay registers businesses, decided by
//! Mwapsam 27 Dec 2026), against real PostgreSQL with the real roles:
//! `shared.phone_may_sign_in` answers whether a number may get a sign-in
//! code and become a user: a registered user, or a pending, unexpired
//! organization invitation, staff invitation or founding claim. The
//! organization invitations come through organization's
//! `pending_invitation_phones_v1`, which only `shared_auth` reads. The
//! endpoints are tested in `apps/api/src/sign_in.rs`.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_sign_in_eligibility_test`. Each test uses its own ids and phones.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_sign_in_eligibility_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}
fn org(n: u32) -> String {
    id(0x0100_0000 + n)
}
fn user(n: u32) -> String {
    id(0x0200_0000 + n)
}
fn phone(n: u32) -> String {
    format!("+2609744{n:05}")
}

/// Logs in as `scanpay_app` and acts as `role` with no context, as sign-in's
/// `AuthTx` does.
async fn acting_as(role: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(role)
        .execute(&mut conn)
        .await
        .unwrap();
    conn
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

async fn may_sign_in(n: u32) -> bool {
    let mut conn = acting_as("shared_producer").await;
    sqlx::query_scalar("SELECT shared.phone_may_sign_in($1)")
        .bind(phone(n))
        .fetch_one(&mut conn)
        .await
        .unwrap()
}

/// User `n`, with phone `n` unless `phone_n` is `None`.
async fn seed_user(n: u32, phone_n: Option<u32>, verified: bool) {
    let mut db = superuser().await;
    sqlx::query(
        "INSERT INTO shared.users (id, display_name, status, created_at, version) \
         VALUES ($1::uuid, 'Test', 'active', clock_timestamp(), 1)",
    )
    .bind(user(n))
    .execute(&mut db)
    .await
    .unwrap();
    if let Some(p) = phone_n {
        sqlx::query(
            "INSERT INTO shared.user_identifiers \
             (user_id, kind, value_e164, verified_at, created_at) \
             VALUES ($1::uuid, 'phone', $2, CASE WHEN $3 THEN clock_timestamp() END, \
                     clock_timestamp())",
        )
        .bind(user(n))
        .bind(phone(p))
        .bind(verified)
        .execute(&mut db)
        .await
        .unwrap();
    }
}

/// How an invitation or claim stands: pending, pending but past its expiry,
/// or ended.
#[derive(Clone, Copy)]
enum Standing {
    Pending,
    Lapsed,
    Ended,
}

impl Standing {
    /// `created_at`, `expires_at` and, when ended, `ended_at`.
    fn times(self) -> (&'static str, &'static str) {
        match self {
            Self::Pending => ("clock_timestamp()", "clock_timestamp() + interval '7 days'"),
            Self::Lapsed | Self::Ended => (
                "clock_timestamp() - interval '10 days'",
                "clock_timestamp() - interval '1 day'",
            ),
        }
    }
}

/// An organization invitation to phone `n`, by user `by`.
async fn seed_invitation(n: u32, by: u32, standing: Standing) {
    let (created, expires) = standing.times();
    let (status, ended_at, ended_by) = match standing {
        Standing::Ended => ("revoked", "clock_timestamp()", "$4::uuid"),
        _ => ("pending", "NULL", "NULL"),
    };
    let sql = format!(
        "INSERT INTO organization.invitations \
         (id, organization_id, organization_name, phone_e164, role_code, status, \
          invited_by_user_id, created_at, expires_at, ended_at, ended_by_user_id, version) \
         VALUES ($1::uuid, $2::uuid, 'Shop', $3, 'cashier', '{status}', $4::uuid, \
                 {created}, {expires}, {ended_at}, {ended_by}, 1)"
    );
    let mut db = superuser().await;
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id(n))
        .bind(org(n))
        .bind(phone(n))
        .bind(user(by))
        .execute(&mut db)
        .await
        .unwrap();
}

/// A staff invitation to phone `n`, by user `by`.
async fn seed_staff_invitation(n: u32, by: u32, standing: Standing) {
    let (created, expires) = standing.times();
    let (status, ended_at, ended_by) = match standing {
        Standing::Ended => ("revoked", "clock_timestamp()", "$3::uuid"),
        _ => ("pending", "NULL", "NULL"),
    };
    let sql = format!(
        "INSERT INTO shared.staff_invitations \
         (id, phone_e164, scope, status, invited_by_user_id, created_at, expires_at, \
          ended_at, ended_by_user_id, version) \
         VALUES ($1::uuid, $2, 'register_business', '{status}', $3::uuid, \
                 {created}, {expires}, {ended_at}, {ended_by}, 1)"
    );
    let mut db = superuser().await;
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id(n))
        .bind(phone(n))
        .bind(user(by))
        .execute(&mut db)
        .await
        .unwrap();
}

/// A founding claim for phone `n` on its own organization, by user `by`.
async fn seed_claim(n: u32, by: u32, standing: Standing) {
    let mut db = superuser().await;
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, status, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, 'Shop Ltd', 'active', $2::uuid, clock_timestamp(), 1)",
    )
    .bind(org(n))
    .bind(user(by))
    .execute(&mut db)
    .await
    .unwrap();
    let (created, expires) = standing.times();
    let (status, ended_at, ended_by, reason) = match standing {
        Standing::Ended => (
            "cancelled",
            "clock_timestamp()",
            "$4::uuid",
            "'wrong number'",
        ),
        _ => ("pending", "NULL", "NULL", "NULL"),
    };
    let sql = format!(
        "INSERT INTO shared.founding_claims \
         (id, organization_id, phone_e164, legal_name, tpin, product, status, \
          created_by_user_id, created_at, expires_at, ended_at, ended_by_user_id, end_reason, \
          version) \
         VALUES ($1::uuid, $2::uuid, $3, 'Shop Ltd', '1002003004', 'retail', '{status}', \
                 $4::uuid, {created}, {expires}, {ended_at}, {ended_by}, {reason}, 1)"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id(n))
        .bind(org(n))
        .bind(phone(n))
        .bind(user(by))
        .execute(&mut db)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_user_or_a_pending_invitation_staff_invitation_or_claim_may_sign_in() {
    seed_user(1, Some(1), true).await;
    seed_user(2, None, true).await; // the inviter, with no phone
    seed_invitation(3, 2, Standing::Pending).await;
    seed_staff_invitation(4, 2, Standing::Pending).await;
    seed_claim(5, 2, Standing::Pending).await;

    for n in [1, 3, 4, 5] {
        assert!(may_sign_in(n).await, "phone {n}");
    }
    assert!(!may_sign_in(6).await, "a number nobody knows");
}

#[tokio::test]
async fn an_unverified_number_or_a_lapsed_or_ended_invitation_or_claim_does_not() {
    seed_user(11, Some(11), false).await;
    seed_user(12, None, true).await;
    seed_invitation(13, 12, Standing::Lapsed).await;
    seed_invitation(14, 12, Standing::Ended).await;
    seed_staff_invitation(15, 12, Standing::Lapsed).await;
    seed_staff_invitation(16, 12, Standing::Ended).await;
    seed_claim(17, 12, Standing::Lapsed).await;
    seed_claim(18, 12, Standing::Ended).await;

    for n in [11, 13, 14, 15, 16, 17, 18] {
        assert!(!may_sign_in(n).await, "phone {n}");
    }
}

#[tokio::test]
async fn only_shared_producer_may_ask() {
    for role in [
        "organization_producer",
        "retail_producer",
        "workflow_producer",
    ] {
        let mut conn = acting_as(role).await;
        let asked = sqlx::query_scalar::<_, bool>("SELECT shared.phone_may_sign_in($1)")
            .bind(phone(21))
            .fetch_one(&mut conn)
            .await;
        assert_eq!(code(asked).as_deref(), Some("42501"), "{role}");
    }
}

#[tokio::test]
async fn only_shared_auth_reads_the_pending_invitation_phones() {
    seed_user(32, None, true).await;
    seed_invitation(31, 32, Standing::Pending).await;
    for role in [
        "shared_producer",
        "organization_producer",
        "retail_producer",
    ] {
        let mut conn = acting_as(role).await;
        let read = sqlx::query_scalar::<_, String>(
            "SELECT phone_e164 FROM organization.pending_invitation_phones_v1",
        )
        .fetch_all(&mut conn)
        .await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{role}");
    }
}
