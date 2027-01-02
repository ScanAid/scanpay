//! `shared.owner_actions` and its two functions (20270104000008; slice S)
//! against real PostgreSQL with the real roles: two staff members for every
//! action, one ending, and a number moved only by the second of them.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_owner_action_test`.

mod common;

use scanpay_tx::testing::{seed_organization, seed_staff_grant, seed_user, seeded_phone};
use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;
use uuid::Uuid;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn options() -> PgConnectOptions {
    PREPARED
        .get_or_init(|| common::migrated_database("scanpay_owner_action_test"))
        .await
        .clone()
}

/// Logs in as `scanpay_app` and acts as `role` with the given context.
async fn acting_as(role: &str, user: Option<Uuid>, org: Option<Uuid>) -> PgConnection {
    let mut conn = PgConnection::connect_with(&options().await).await.unwrap();
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), set_config('app.user_id', $2, false), \
         set_config('app.organization_id', $3, false)",
    )
    .bind(role)
    .bind(user.map(|u| u.to_string()).unwrap_or_default())
    .bind(org.map(|o| o.to_string()).unwrap_or_default())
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

struct Setup {
    org: Uuid,
    owner: Uuid,
    one: Uuid,
    two: Uuid,
}

/// A business with one Owner, and two staff members who manage Owners.
async fn setup(n: u32) -> Setup {
    let options = options().await;
    let owner = seed_user(&options, n).await.user_id;
    let org = seed_organization(&options, owner, "active").await.as_uuid();
    let (one, two) = (
        seed_user(&options, n + 1).await.user_id,
        seed_user(&options, n + 2).await.user_id,
    );
    for staff in [one, two] {
        seed_staff_grant(&options, staff, "manage_owners").await;
    }
    Setup {
        org,
        owner,
        one,
        two,
    }
}

/// `by` asks to move the Owner from number `old` to `new`.
async fn ask(s: &Setup, by: Uuid, old: u32, new: u32) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO shared.owner_actions \
         (id, organization_id, kind, owner_user_id, old_phone_e164, new_phone_e164, \
          identity_check, reason, requested_by_user_id, status, created_at, version) \
         VALUES (gen_random_uuid(), $1, 'move_number', $2, $3, $4, 'document_in_person', \
                 'lost', $5, 'pending', clock_timestamp(), 1) RETURNING id",
    )
    .bind(s.org)
    .bind(s.owner)
    .bind(seeded_phone(old))
    .bind(seeded_phone(new))
    .bind(s.one)
    .fetch_one(&mut acting_as("shared_producer", Some(by), Some(s.org)).await)
    .await
}

async fn end(s: &Setup, by: Uuid, action: Uuid, to: &str) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE shared.owner_actions SET status = $2, decided_by_user_id = $3, \
         decided_at = clock_timestamp(), \
         ended_at = CASE WHEN $2 <> 'approved' THEN clock_timestamp() END, \
         version = version + 1 WHERE id = $1",
    )
    .bind(action)
    .bind(to)
    .bind(by)
    .execute(&mut acting_as("shared_producer", Some(by), Some(s.org)).await)
    .await
    .map(|done| done.rows_affected())
}

async fn moves(s: &Setup, by: Uuid, action: Uuid) -> String {
    sqlx::query_scalar("SELECT shared.move_owner_number($1)")
        .bind(action)
        .fetch_one(&mut acting_as("shared_producer", Some(by), Some(s.org)).await)
        .await
        .unwrap()
}

#[tokio::test]
async fn slice_s_only_staff_who_manage_owners_see_or_write_actions() {
    let s = setup(10).await;
    let action = ask(&s, s.one, 10, 19).await.unwrap();
    let registrar = seed_user(&options().await, 14).await.user_id;
    seed_staff_grant(&options().await, registrar, "register_business").await;
    for (user, sees) in [(s.two, 1), (registrar, 0), (s.owner, 0)] {
        let mut conn = acting_as("shared_producer", Some(user), Some(s.org)).await;
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM shared.owner_actions WHERE id = $1")
                .bind(action)
                .fetch_one(&mut conn)
                .await
                .unwrap();
        let owners: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.organization_owners()")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!((count, owners), (sees, sees));
    }
    for by in [registrar, s.owner, s.two] {
        // `two` holds the scope, but the request names `one` as asking.
        assert_eq!(code(ask(&s, by, 10, 19).await).as_deref(), Some("42501"));
    }
    let mut org = acting_as("organization_producer", Some(s.two), Some(s.org)).await;
    for sql in [
        "SELECT count(*) FROM shared.owner_actions",
        "SELECT count(*) FROM shared.organization_owners()",
    ] {
        let read = sqlx::query(sql).fetch_one(&mut org).await;
        assert_eq!(code(read).as_deref(), Some("42501"), "{sql}");
    }
}

#[tokio::test]
async fn slice_s_an_action_takes_two_people_and_ends_once() {
    let s = setup(20).await;
    let action = ask(&s, s.one, 20, 29).await.unwrap();
    let open = ask(&s, s.one, 20, 28).await;
    assert_eq!(code(open).as_deref(), Some("23505"), "one at a time");
    let own = end(&s, s.one, action, "rejected").await;
    assert_eq!(code(own).as_deref(), Some("23514"), "never one's own");
    let skipped = end(&s, s.two, action, "approved").await;
    assert_eq!(code(skipped).as_deref(), Some("23514"), "a move is applied");
    assert_eq!(end(&s, s.two, action, "rejected").await.unwrap(), 1);
    assert_eq!(end(&s, s.two, action, "applied").await.unwrap(), 0, "final");
    let same = ask(&s, s.one, 20, 20).await;
    assert_eq!(code(same).as_deref(), Some("23514"), "the same number");
}

#[tokio::test]
async fn slice_s_the_function_itself_needs_the_second_person() {
    let s = setup(30).await;
    let action = ask(&s, s.one, 30, 39).await.unwrap();
    assert_eq!(moves(&s, s.one, action).await, "self_approval");
    assert_eq!(moves(&s, s.owner, action).await, "not_permitted");
    let elsewhere = setup(35).await;
    assert_eq!(
        moves(&elsewhere, elsewhere.two, action).await,
        "owner_action_not_pending",
        "another business's"
    );
    assert_eq!(moves(&s, s.two, action).await, "moved");
    assert_eq!(moves(&s, s.two, action).await, "phone_in_use", "only once");
}
