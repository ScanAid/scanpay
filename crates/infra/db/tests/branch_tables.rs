//! U6 slice 1 (decided 23 Dec 2026): shared `branches`, the default branch
//! every organization has, the `branch_v1` contract view, and retail tills
//! attributed to a branch (04 §8.0.2, §8.4). Against real PostgreSQL with the
//! real roles. Needs `SCANPAY_TEST_ADMIN_URL`; uses `scanpay_branch_test`.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_branch_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}

async fn producer(domain: &str, org: &str) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(format!("{domain}_producer"))
        .execute(&mut conn)
        .await
        .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(org)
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

async fn seed_organization(n: u32) -> String {
    let org = id(n);
    sqlx::query(
        "INSERT INTO shared.organizations \
         (id, legal_name, trading_name, status, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, 'Test Ltd', 'Test', 'active', $1::uuid, clock_timestamp(), 1)",
    )
    .bind(&org)
    .execute(&mut superuser().await)
    .await
    .unwrap();
    org
}

async fn insert_branch(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    branch_code: &str,
    is_default: bool,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO shared.branches \
         (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3, 'Branch', 'active', $4, $2::uuid, clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(branch_code)
    .bind(is_default)
    .execute(conn)
    .await
}

async fn default_branch(org: &str) -> (String, String) {
    sqlx::query_as(
        "SELECT id::text, code FROM shared.branches WHERE organization_id = $1::uuid AND is_default",
    )
    .bind(org)
    .fetch_one(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn shr_10_a_new_organization_gets_a_default_branch() {
    let org = seed_organization(9_100).await;
    let (_, branch_code) = default_branch(&org).await;
    assert_eq!(branch_code, "B01");
}

#[tokio::test]
async fn shr_10_one_default_branch_an_organization() {
    let org = seed_organization(9_101).await;
    let mut conn = producer("shared", &org).await;
    let second_default = insert_branch(&mut conn, 9_102, &org, "B02", true).await;
    assert_eq!(code(second_default).as_deref(), Some("23505"));
    let ordinary = insert_branch(&mut conn, 9_103, &org, "B03", false).await;
    assert!(ordinary.is_ok());
}

#[tokio::test]
async fn shr_10_branch_code_is_unique_in_an_organization_not_across() {
    let one = seed_organization(9_104).await;
    let two = seed_organization(9_105).await;
    let mut conn = producer("shared", &one).await;
    let duplicate = insert_branch(&mut conn, 9_106, &one, "B01", false).await;
    assert_eq!(code(duplicate).as_deref(), Some("23505"));
    // Another organization has its own B01.
    assert_eq!(default_branch(&two).await.1, "B01");
}

#[tokio::test]
async fn shr_10_branch_cannot_move_organization() {
    let one = seed_organization(9_107).await;
    let two = seed_organization(9_108).await;
    let mut conn = producer("shared", &one).await;
    insert_branch(&mut conn, 9_109, &one, "B02", false)
        .await
        .unwrap();
    // Only name, status and version are updatable by the producer (CR-10).
    let moved =
        sqlx::query("UPDATE shared.branches SET organization_id = $1::uuid WHERE id = $2::uuid")
            .bind(&two)
            .bind(id(9_109))
            .execute(&mut conn)
            .await;
    assert_eq!(code(moved).as_deref(), Some("42501"));
    // Even a superuser's change is refused by the trigger.
    let moved =
        sqlx::query("UPDATE shared.branches SET organization_id = $1::uuid WHERE id = $2::uuid")
            .bind(&two)
            .bind(id(9_109))
            .execute(&mut superuser().await)
            .await;
    assert!(moved.is_err());
}

#[tokio::test]
async fn shr_10_the_default_branch_stays_default_and_active() {
    let org = seed_organization(9_110).await;
    let (branch, _) = default_branch(&org).await;
    let mut conn = producer("shared", &org).await;
    let closed = sqlx::query(
        "UPDATE shared.branches SET status = 'closed', version = version + 1 WHERE id = $1::uuid",
    )
    .bind(&branch)
    .execute(&mut conn)
    .await;
    assert!(closed.is_err(), "the default branch cannot be closed");
    let undefaulted = sqlx::query(
        "UPDATE shared.branches SET is_default = false, version = version + 1 WHERE id = $1::uuid",
    )
    .bind(&branch)
    .execute(&mut conn)
    .await;
    assert_eq!(code(undefaulted).as_deref(), Some("42501"));
    let renamed = sqlx::query(
        "UPDATE shared.branches SET name = 'Head office', version = version + 1 WHERE id = $1::uuid",
    )
    .bind(&branch)
    .execute(&mut conn)
    .await;
    assert!(renamed.is_ok(), "the default branch may be renamed");
}

#[tokio::test]
async fn shr_10_branches_are_never_deleted() {
    let org = seed_organization(9_111).await;
    let (branch, _) = default_branch(&org).await;
    let mut conn = producer("shared", &org).await;
    let deleted = sqlx::query("DELETE FROM shared.branches WHERE id = $1::uuid")
        .bind(&branch)
        .execute(&mut conn)
        .await;
    assert_eq!(code(deleted).as_deref(), Some("42501"));
}

#[tokio::test]
async fn shr_10_a_producer_sees_and_writes_only_its_own_organizations_branches() {
    let one = seed_organization(9_112).await;
    let two = seed_organization(9_113).await;
    let mut conn = producer("shared", &one).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.branches")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(seen, 1);
    let foreign = insert_branch(&mut conn, 9_114, &two, "B09", false).await;
    assert_eq!(code(foreign).as_deref(), Some("42501"));
}

#[tokio::test]
async fn shr_10_branch_v1_shows_the_session_organizations_branches_to_organization_and_retail() {
    let one = seed_organization(9_115).await;
    let two = seed_organization(9_116).await;
    for domain in ["retail", "organization"] {
        let mut conn = producer(domain, &one).await;
        let rows: Vec<(String, String, bool)> =
            sqlx::query_as("SELECT code, status, is_default FROM shared.branch_v1")
                .fetch_all(&mut conn)
                .await
                .unwrap();
        assert_eq!(rows, vec![("B01".to_string(), "active".to_string(), true)]);
    }
    // No context, no branches.
    let mut conn = producer("retail", &two).await;
    sqlx::query("SELECT set_config('app.organization_id', '', false)")
        .execute(&mut conn)
        .await
        .unwrap();
    let none: i64 = sqlx::query_scalar("SELECT count(*) FROM shared.branch_v1")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(none, 0);
    // The table itself is not readable by retail.
    let mut conn = producer("retail", &one).await;
    let direct = sqlx::query("SELECT 1 FROM shared.branches")
        .fetch_all(&mut conn)
        .await;
    assert_eq!(code(direct).as_deref(), Some("42501"));
}

async fn insert_till(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    till_code: &str,
    branch: Option<&str>,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.tills \
         (id, organization_id, branch_ref, code, name, status, next_receipt_seq, \
          created_by_user_id, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, 'Till', 'active', 1, $2::uuid, clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(branch)
    .bind(till_code)
    .execute(conn)
    .await
}

#[tokio::test]
async fn u6_a_till_has_a_branch() {
    let org = seed_organization(9_117).await;
    let mut conn = producer("retail", &org).await;
    let without = insert_till(&mut conn, 9_118, &org, "T1", None).await;
    assert_eq!(code(without).as_deref(), Some("23502"));
}

#[tokio::test]
async fn u6_a_till_moves_to_another_branch_and_nothing_else_changes() {
    let org = seed_organization(9_119).await;
    let (default_id, _) = default_branch(&org).await;
    let mut shared = producer("shared", &org).await;
    insert_branch(&mut shared, 9_120, &org, "B02", false)
        .await
        .unwrap();
    let mut conn = producer("retail", &org).await;
    insert_till(&mut conn, 9_121, &org, "T1", Some(&default_id))
        .await
        .unwrap();
    let moved = sqlx::query(
        "UPDATE retail.tills SET branch_ref = $1::uuid, version = version + 1 WHERE id = $2::uuid",
    )
    .bind(id(9_120))
    .bind(id(9_121))
    .execute(&mut conn)
    .await;
    assert!(moved.is_ok());
    let renamed = sqlx::query("UPDATE retail.tills SET code = 'T9' WHERE id = $1::uuid")
        .bind(id(9_121))
        .execute(&mut conn)
        .await;
    assert_eq!(code(renamed).as_deref(), Some("42501"));
}

#[tokio::test]
async fn u6_every_till_that_existed_has_the_default_branch_after_the_backfill() {
    // The migration backfills existing tills; the schema forbids NULL after it.
    let mut conn = superuser().await;
    let nullable: String = sqlx::query_scalar(
        "SELECT is_nullable FROM information_schema.columns \
         WHERE table_schema = 'retail' AND table_name = 'tills' AND column_name = 'branch_ref'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(nullable, "NO");
}

async fn insert_session(
    conn: &mut PgConnection,
    n: u32,
    org: &str,
    till: u32,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.till_sessions \
         (id, organization_id, till_id, device_ref, cashier_session_ref, opened_by_user_id, \
          currency, float_minor, state, opened_at, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $1::uuid, $1::uuid, $2::uuid, 'ZMW', 0, 'open', \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(id(till))
    .execute(conn)
    .await
}

async fn session_branch(conn: &mut PgConnection, n: u32) -> String {
    sqlx::query_scalar("SELECT branch_ref::text FROM retail.till_sessions WHERE id = $1::uuid")
        .bind(id(n))
        .fetch_one(conn)
        .await
        .unwrap()
}

#[tokio::test]
async fn u6_a_till_session_takes_its_tills_branch_when_it_opens() {
    let org = seed_organization(9_130).await;
    let (default_id, _) = default_branch(&org).await;
    let mut shared = producer("shared", &org).await;
    insert_branch(&mut shared, 9_131, &org, "B02", false)
        .await
        .unwrap();
    let mut conn = producer("retail", &org).await;
    insert_till(&mut conn, 9_132, &org, "T1", Some(&id(9_131)))
        .await
        .unwrap();
    insert_session(&mut conn, 9_133, &org, 9_132).await.unwrap();
    assert_eq!(session_branch(&mut conn, 9_133).await, id(9_131));
    assert_ne!(session_branch(&mut conn, 9_133).await, default_id);
}

#[tokio::test]
async fn u6_a_till_session_keeps_its_branch_when_the_till_moves() {
    let org = seed_organization(9_134).await;
    let (default_id, _) = default_branch(&org).await;
    let mut shared = producer("shared", &org).await;
    insert_branch(&mut shared, 9_135, &org, "B02", false)
        .await
        .unwrap();
    let mut conn = producer("retail", &org).await;
    insert_till(&mut conn, 9_136, &org, "T1", Some(&default_id))
        .await
        .unwrap();
    insert_session(&mut conn, 9_137, &org, 9_136).await.unwrap();
    sqlx::query(
        "UPDATE retail.till_sessions SET state = 'closed', expected_cash_minor = 0, \
         counted_cash_minor = 0, variance_minor = 0, closed_at = clock_timestamp(), \
         closed_by_user_id = $2::uuid, version = 2 WHERE id = $1::uuid",
    )
    .bind(id(9_137))
    .bind(&org)
    .execute(&mut conn)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE retail.tills SET branch_ref = $1::uuid, version = version + 1 WHERE id = $2::uuid",
    )
    .bind(id(9_135))
    .bind(id(9_136))
    .execute(&mut conn)
    .await
    .unwrap();
    assert_eq!(session_branch(&mut conn, 9_137).await, default_id);
}

#[tokio::test]
async fn u6_a_till_sessions_branch_cannot_be_changed() {
    let org = seed_organization(9_138).await;
    let (default_id, _) = default_branch(&org).await;
    let mut conn = producer("retail", &org).await;
    insert_till(&mut conn, 9_139, &org, "T1", Some(&default_id))
        .await
        .unwrap();
    insert_session(&mut conn, 9_140, &org, 9_139).await.unwrap();
    let changed =
        sqlx::query("UPDATE retail.till_sessions SET branch_ref = $1::uuid WHERE id = $2::uuid")
            .bind(id(9_141))
            .bind(id(9_140))
            .execute(&mut conn)
            .await;
    assert_eq!(code(changed).as_deref(), Some("42501"));
}

#[tokio::test]
async fn u6_a_till_session_has_a_branch_after_the_backfill() {
    let mut conn = superuser().await;
    let nullable: String = sqlx::query_scalar(
        "SELECT is_nullable FROM information_schema.columns \
         WHERE table_schema = 'retail' AND table_name = 'till_sessions' \
           AND column_name = 'branch_ref'",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(nullable, "NO");
}

#[tokio::test]
async fn u6_a_closed_branch_is_final() {
    let org = seed_organization(9_300).await;
    let mut conn = producer("shared", &org).await;
    insert_branch(&mut conn, 9_301, &org, "B02", false)
        .await
        .unwrap();
    let close = sqlx::query(
        "UPDATE shared.branches SET status = 'closed', version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(9_301))
    .execute(&mut conn)
    .await;
    assert!(close.is_ok());
    // Nothing about a closed branch changes: not its status, not its name.
    for statement in [
        "UPDATE shared.branches SET status = 'active', version = version + 1 \
         WHERE id = '0193b3a0-0000-7000-8000-000000002455'",
        "UPDATE shared.branches SET name = 'Renamed', version = version + 1 \
         WHERE id = '0193b3a0-0000-7000-8000-000000002455'",
    ] {
        assert_eq!(
            code(conn.execute(statement).await).as_deref(),
            Some("23514"),
            "{statement}"
        );
    }
    // An active branch still renames.
    insert_branch(&mut conn, 9_302, &org, "B03", false)
        .await
        .unwrap();
    let rename = sqlx::query(
        "UPDATE shared.branches SET name = 'Renamed', version = version + 1 WHERE id = $1::uuid",
    )
    .bind(id(9_302))
    .execute(&mut conn)
    .await;
    assert!(rename.is_ok());
}

#[tokio::test]
async fn u6_the_till_view_shows_each_tills_branch_to_shared() {
    let org = seed_organization(9_310).await;
    let (default, _) = default_branch(&org).await;
    insert_till(&mut superuser().await, 9_311, &org, "T1", Some(&default))
        .await
        .unwrap();
    let mut conn = producer("shared", &org).await;
    let seen: Vec<(String, String)> =
        sqlx::query_as("SELECT code, branch_ref::text FROM retail.till_v1")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(seen, [("T1".to_owned(), default)]);
}

// Contact details (slice 2d, migration 20270104000000) ----------------------

#[tokio::test]
async fn slice_2d_a_branchs_contact_details_are_checked_and_stay_in_its_organization() {
    let one = seed_organization(9_140).await;
    let two = seed_organization(9_141).await;
    let (mine, _) = default_branch(&one).await;
    let (theirs, _) = default_branch(&two).await;
    let mut conn = producer("shared", &one).await;
    let set = async |conn: &mut PgConnection, branch: &str, phone: &str, address: &str| {
        sqlx::query(
            "UPDATE shared.branches SET phone = $2, address = $3, version = version + 1 \
             WHERE id = $1::uuid",
        )
        .bind(branch)
        .bind(phone)
        .bind(address)
        .execute(conn)
        .await
    };
    let good = set(&mut conn, &mine, "+260211234567", "Plot 5").await;
    assert_eq!(good.unwrap().rows_affected(), 1);
    let elsewhere = set(&mut conn, &theirs, "+260211234567", "Plot 5").await;
    assert_eq!(elsewhere.unwrap().rows_affected(), 0, "R8");
    for (phone, address) in [
        ("0211234567", "Plot 5"),
        ("+260211234567", ""),
        ("+260211234567", " Plot 5"),
        ("+260211234567", "a\nb"),
        ("+260211234567", &"x".repeat(201)),
    ] {
        let bad = set(&mut conn, &mine, phone, address).await;
        assert_eq!(code(bad).as_deref(), Some("23514"), "{phone} {address:?}");
    }
}

#[tokio::test]
async fn slice_2d_receipt_shop_v1_gives_retail_its_own_shops_details_only() {
    let one = seed_organization(9_142).await;
    seed_organization(9_143).await;
    let mut admin = superuser().await;
    sqlx::query("UPDATE shared.organizations SET tpin = '1002003004' WHERE id = $1::uuid")
        .bind(&one)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::query("UPDATE shared.branches SET phone = '+260211234567', address = 'Plot 5' WHERE organization_id = $1::uuid")
        .bind(&one)
        .execute(&mut admin)
        .await
        .unwrap();
    const READ: &str = "SELECT business_name, tpin, branch_phone, branch_address \
                        FROM shared.receipt_shop_v1";
    type Row = (String, Option<String>, Option<String>, Option<String>);
    let mut retail = producer("retail", &one).await;
    let rows: Vec<Row> = sqlx::query_as(READ).fetch_all(&mut retail).await.unwrap();
    assert_eq!(
        rows,
        [(
            "Test".to_owned(),
            Some("1002003004".to_owned()),
            Some("+260211234567".to_owned()),
            Some("Plot 5".to_owned())
        )],
        "the trading name, and nobody else's row"
    );
    let mut nowhere = producer("retail", "").await;
    let rows: Vec<Row> = sqlx::query_as(READ).fetch_all(&mut nowhere).await.unwrap();
    assert!(rows.is_empty(), "no context, no rows");
    let mut organization = producer("organization", &one).await;
    let refused = sqlx::query(READ).fetch_all(&mut organization).await;
    assert_eq!(code(refused).as_deref(), Some("42501"));
}
