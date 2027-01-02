//! organization's access tables (Organization Draft 0.4 §3.1–3.3, §3.5, §3.8,
//! §7; DEC-31), against real PostgreSQL with the real roles: memberships and
//! their transitions, the access head, the role and permission reference
//! data, organization's command keys, and the `member_permissions_v1`
//! contract view.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_organization_test`. Each test seeds its own organizations and
//! users, so the tests can run in parallel against one database.

use std::collections::BTreeSet;

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_organization_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A test id, unique per `n`. Organizations, users and memberships take
/// ids from separate ranges so they never collide.
fn id(n: u32) -> String {
    format!("0193b3a0-0000-7000-8000-{n:012x}")
}
fn org(n: u32) -> String {
    id(0x0100_0000 + n)
}
fn user(n: u32) -> String {
    id(0x0200_0000 + n)
}
fn membership(n: u32) -> String {
    id(0x0300_0000 + n)
}

/// Logs in as `scanpay_app`, then acts as `role` with `org` as the tenant
/// context, as a transaction from `scanpay-tx` would.
async fn acting_as(role: &str, org: Option<&str>) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query("SELECT set_config('role', $1, false)")
        .bind(role)
        .execute(&mut conn)
        .await
        .unwrap();
    if let Some(org) = org {
        sqlx::query("SELECT set_config('app.organization_id', $1, false)")
            .bind(org)
            .execute(&mut conn)
            .await
            .unwrap();
    }
    conn
}

async fn producer(org: &str) -> PgConnection {
    acting_as("organization_producer", Some(org)).await
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// Inserts a membership as the given connection: the head (created if
/// missing, then bumped), the membership at version 1 and its `activated`
/// transition, in one transaction, as the founding command does.
async fn activate(
    conn: &mut PgConnection,
    org: &str,
    membership: &str,
    user: &str,
    role: &str,
    founding: bool,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query(
        "INSERT INTO organization.org_access_heads (organization_id, aggregate_version, created_at) \
         VALUES ($1::uuid, 0, clock_timestamp()) ON CONFLICT DO NOTHING",
    )
    .bind(org)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE organization.org_access_heads SET aggregate_version = aggregate_version + 1 \
         WHERE organization_id = $1::uuid",
    )
    .bind(org)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO organization.memberships \
         (id, organization_id, user_id, role_code, status, joined_at, founding, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, 'active', clock_timestamp(), $5, 1)",
    )
    .bind(membership)
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(founding)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO organization.membership_transitions \
         (id, organization_id, membership_id, membership_version, transition_type, to_status, \
          to_role_code, reason_code, actor_kind, occurred_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 1, 'activated', 'active', $3, 'test', \
                 'system', clock_timestamp())",
    )
    .bind(org)
    .bind(membership)
    .bind(role)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Changes a membership's status with its `status_changed` transition, in
/// one transaction.
async fn change_status(
    conn: &mut PgConnection,
    org: &str,
    membership: &str,
    from: &str,
    to: &str,
    new_version: i32,
) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query(
        "UPDATE organization.memberships SET status = $2, version = $3 WHERE id = $1::uuid",
    )
    .bind(membership)
    .bind(to)
    .bind(new_version)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO organization.membership_transitions \
         (id, organization_id, membership_id, membership_version, transition_type, from_status, \
          to_status, reason_code, actor_kind, occurred_at) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3, 'status_changed', $4, $5, 'test', \
                 'system', clock_timestamp())",
    )
    .bind(org)
    .bind(membership)
    .bind(new_version)
    .bind(from)
    .bind(to)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// DEC-31 (decided 17 Dec 2026) as permission codes (Proposed, 05 §2).
const MATRIX: [(&str, &[&str]); 28] = [
    ("team.manage", &["owner"]),
    ("team.manage_staff", &["owner", "manager"]),
    ("device.manage", &["owner", "manager"]),
    ("till.manage", &["owner", "manager"]),
    ("catalogue.manage", &["owner", "manager"]),
    ("till.operate", &["owner", "manager", "cashier"]),
    ("sale.create", &["owner", "manager", "cashier"]),
    ("sale.void", &["owner", "manager"]),
    ("sale.void_own", &["cashier"]),
    ("receipt.reprint", &["owner", "manager", "cashier"]),
    ("sale.read", &["owner", "manager", "finance", "viewer"]),
    ("sale.read_own", &["cashier"]),
    (
        "catalogue.read",
        &["owner", "manager", "finance", "cashier", "viewer"],
    ),
    ("cash.approve", &["owner", "manager"]),
    // Phase 2 returns and cash refunds (decided by Mwapsam 19 Dec 2026).
    ("return.authorize", &["owner", "manager"]),
    ("refund.request", &["owner", "manager", "cashier"]),
    // TEAM-05: deciding a role change needs an independent Owner (Mwapsam,
    // 19 Dec 2026).
    ("team.approve", &["owner"]),
    // POS-18: a bulk copy is narrower than `sale.read` (Mwapsam, 21 Dec 2026).
    ("data.export", &["owner", "manager", "finance"]),
    // POS-13: changing stock (Mwapsam, 21 Dec 2026).
    ("stock.manage", &["owner", "manager"]),
    // U6: creating and renaming branches (Mwapsam, 23 Dec 2026).
    ("branch.manage", &["owner"]),
    // V24: customer records (Mwapsam, 24 Dec 2026). Owner and Manager write;
    // every role that serves or reviews sales looks them up; Finance has no
    // need yet (Open).
    ("customer.manage", &["owner", "manager"]),
    ("customer.read", &["owner", "manager", "cashier", "viewer"]),
    ("tax.manage", &["owner"]),
    ("tax.read", &["owner", "manager", "finance"]),
    ("report.rebuild", &["owner"]),
    // POS-22: the offline review queue (Mwapsam, 25 Dec 2026).
    ("sync.review", &["owner", "manager"]),
    // V5: Restaurant tables (Mwapsam, 26 Dec 2026). Orders reuse `sale.create`.
    ("table.manage", &["owner", "manager"]),
    // V2: Transit routes, fares and trips (Mwapsam, 27 Dec 2026).
    ("transit.manage", &["owner", "manager"]),
];

#[tokio::test]
async fn dec31_the_roles_are_the_five_system_roles() {
    let roles: Vec<String> =
        sqlx::query_scalar("SELECT code FROM organization.roles ORDER BY code")
            .fetch_all(&mut superuser().await)
            .await
            .unwrap();
    assert_eq!(
        roles,
        ["cashier", "finance", "manager", "owner", "viewer"].map(String::from)
    );
}

#[tokio::test]
async fn dec31_role_permissions_are_the_decided_matrix() {
    let stored: BTreeSet<(String, String)> =
        sqlx::query_as("SELECT permission_code, role_code FROM organization.role_permissions")
            .fetch_all(&mut superuser().await)
            .await
            .unwrap()
            .into_iter()
            .collect();
    let expected: BTreeSet<(String, String)> = MATRIX
        .iter()
        .flat_map(|(permission, roles)| {
            roles
                .iter()
                .map(|role| ((*permission).to_owned(), (*role).to_owned()))
        })
        .collect();
    assert_eq!(stored, expected);
}

#[tokio::test]
async fn reference_data_is_read_only_at_runtime() {
    let mut conn = producer(&org(1)).await;
    for sql in [
        "INSERT INTO organization.roles (code) VALUES ('admin')",
        "INSERT INTO organization.permissions (code, description) VALUES ('x.y', 'x')",
        "INSERT INTO organization.role_permissions VALUES ('viewer', 'sale.void')",
        "DELETE FROM organization.role_permissions",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(sql)).await).as_deref(),
            Some("42501"),
            "{sql}"
        );
    }
    let roles: i64 = sqlx::query_scalar("SELECT count(*) FROM organization.roles")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(roles, 5, "the producer reads them");
}

#[tokio::test]
async fn org18_a_membership_takes_only_a_system_role() {
    let mut conn = producer(&org(2)).await;
    let result = activate(&mut conn, &org(2), &membership(2), &user(2), "admin", true).await;
    assert_eq!(code(result).as_deref(), Some("23503"));
}

#[tokio::test]
async fn the_producer_reaches_only_its_session_organization() {
    let mut su = superuser().await;
    activate(&mut su, &org(3), &membership(3), &user(3), "owner", true)
        .await
        .unwrap();
    activate(&mut su, &org(4), &membership(4), &user(4), "owner", true)
        .await
        .unwrap();

    let mut conn = producer(&org(3)).await;
    let seen: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT organization_id FROM organization.memberships")
            .fetch_all(&mut conn)
            .await
            .unwrap();
    assert_eq!(seen, [org(3).parse::<uuid::Uuid>().unwrap()]);
    let heads: i64 = sqlx::query_scalar("SELECT count(*) FROM organization.org_access_heads")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(heads, 1);

    let result = activate(
        &mut conn,
        &org(4),
        &membership(5),
        &user(5),
        "cashier",
        false,
    )
    .await;
    assert_eq!(
        code(result).as_deref(),
        Some("42501"),
        "another organization"
    );
}

#[tokio::test]
async fn a_membership_starts_active_at_version_one() {
    let mut conn = producer(&org(6)).await;
    for (status, version) in [("suspended", 1), ("active", 2)] {
        let result = conn
            .execute(
                sqlx::query(
                    "INSERT INTO organization.memberships \
                     (id, organization_id, user_id, role_code, status, joined_at, founding, version) \
                     VALUES (gen_random_uuid(), $1::uuid, $2::uuid, 'owner', $3, clock_timestamp(), \
                             true, $4)",
                )
                .bind(org(6))
                .bind(user(6))
                .bind(status)
                .bind(version),
            )
            .await;
        assert_eq!(
            code(result).as_deref(),
            Some("23514"),
            "{status} v{version}"
        );
    }
}

#[tokio::test]
async fn org01_status_moves_only_as_section_5_2_allows() {
    let o = org(7);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(7), &user(7), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(8), &user(8), "cashier", false)
        .await
        .unwrap();
    let m = membership(8);
    change_status(&mut conn, &o, &m, "active", "suspended", 2)
        .await
        .unwrap();
    change_status(&mut conn, &o, &m, "suspended", "active", 3)
        .await
        .unwrap();
    change_status(&mut conn, &o, &m, "active", "revoked", 4)
        .await
        .unwrap();
    let result = change_status(&mut conn, &o, &m, "revoked", "active", 5).await;
    assert_eq!(code(result).as_deref(), Some("23514"), "revoked is final");

    let transitions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM organization.membership_transitions WHERE membership_id = $1::uuid",
    )
    .bind(&m)
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert_eq!(transitions, 4, "one history row per change");
}

#[tokio::test]
async fn each_change_moves_the_version_by_exactly_one() {
    let o = org(9);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(9), &user(9), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(10), &user(10), "viewer", false)
        .await
        .unwrap();
    let result = change_status(&mut conn, &o, &membership(10), "active", "suspended", 3).await;
    assert_eq!(code(result).as_deref(), Some("23514"));
}

#[tokio::test]
async fn identity_columns_never_change() {
    let o = org(11);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(11), &user(11), "owner", true)
        .await
        .unwrap();
    for column in [
        "user_id = gen_random_uuid()",
        "organization_id = gen_random_uuid()",
        "joined_at = clock_timestamp()",
        "founding = false",
    ] {
        let sql = format!("UPDATE organization.memberships SET {column}");
        let result = conn
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.clone())))
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{sql}");
    }
}

#[tokio::test]
async fn org02_a_change_without_its_history_row_is_refused_at_commit() {
    let o = org(12);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(12), &user(12), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(13), &user(13), "cashier", false)
        .await
        .unwrap();
    let result = conn
        .execute(
            sqlx::query(
                "UPDATE organization.memberships SET status = 'suspended', version = 2 \
                 WHERE id = $1::uuid",
            )
            .bind(membership(13)),
        )
        .await;
    assert_eq!(code(result).as_deref(), Some("23514"));

    let mut tx = conn.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO organization.memberships \
         (id, organization_id, user_id, role_code, status, joined_at, founding, version) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 'viewer', 'active', clock_timestamp(), false, 1)",
    )
    .bind(membership(14))
    .bind(&o)
    .bind(user(14))
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(
        code(tx.commit().await).as_deref(),
        Some("23514"),
        "a new membership needs its activated row"
    );
}

#[tokio::test]
async fn org07_the_last_active_owner_cannot_be_suspended() {
    let o = org(15);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(15), &user(15), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(16), &user(16), "cashier", false)
        .await
        .unwrap();
    let result = change_status(&mut conn, &o, &membership(15), "active", "suspended", 2).await;
    assert_eq!(code(result).as_deref(), Some("23514"));
}

#[tokio::test]
async fn an_organization_must_start_with_an_owner() {
    let o = org(17);
    let mut conn = producer(&o).await;
    let result = activate(&mut conn, &o, &membership(17), &user(17), "cashier", false).await;
    assert_eq!(code(result).as_deref(), Some("23514"));
}

#[tokio::test]
async fn one_live_membership_per_person_and_one_founder_per_organization() {
    let o = org(18);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(18), &user(18), "owner", true)
        .await
        .unwrap();
    let again = activate(&mut conn, &o, &membership(19), &user(18), "viewer", false).await;
    assert_eq!(code(again).as_deref(), Some("23505"), "same person");
    let founder = activate(&mut conn, &o, &membership(20), &user(20), "owner", true).await;
    assert_eq!(code(founder).as_deref(), Some("23505"), "second founder");
}

#[tokio::test]
async fn transitions_are_append_only() {
    let o = org(21);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(21), &user(21), "owner", true)
        .await
        .unwrap();
    for sql in [
        "UPDATE organization.membership_transitions SET reason_code = 'edited'",
        "DELETE FROM organization.membership_transitions",
        "DELETE FROM organization.memberships",
        "DELETE FROM organization.org_access_heads",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(sql)).await).as_deref(),
            Some("42501"),
            "{sql}"
        );
    }
    let mut su = superuser().await;
    for sql in [
        "UPDATE organization.membership_transitions SET reason_code = 'edited'",
        "DELETE FROM organization.membership_transitions",
    ] {
        assert_eq!(
            code(su.execute(sqlx::raw_sql(sql)).await).as_deref(),
            Some("23514"),
            "{sql}, even by the table owner"
        );
    }
}

#[tokio::test]
async fn member_permissions_v1_lists_live_members_of_the_session_organization() {
    let (o, other) = (org(22), org(23));
    let mut su = superuser().await;
    activate(&mut su, &o, &membership(22), &user(22), "owner", true)
        .await
        .unwrap();
    activate(&mut su, &o, &membership(23), &user(23), "cashier", false)
        .await
        .unwrap();
    activate(&mut su, &o, &membership(24), &user(24), "viewer", false)
        .await
        .unwrap();
    change_status(&mut su, &o, &membership(23), "active", "suspended", 2)
        .await
        .unwrap();
    change_status(&mut su, &o, &membership(24), "active", "departed", 2)
        .await
        .unwrap();
    activate(&mut su, &other, &membership(25), &user(25), "owner", true)
        .await
        .unwrap();

    let mut retail = acting_as("retail_producer", Some(&o)).await;
    let rows: Vec<(uuid::Uuid, uuid::Uuid, String, String, String, bool, i64)> = sqlx::query_as(
        "SELECT organization_id, user_id, membership_status, role_code, permission_code, \
                requires_step_up, access_version \
         FROM organization.member_permissions_v1 ORDER BY user_id, permission_code",
    )
    .fetch_all(&mut retail)
    .await
    .unwrap();

    let o_id: uuid::Uuid = o.parse().unwrap();
    assert!(rows.iter().all(|r| r.0 == o_id), "the session's only");
    assert!(
        rows.iter().all(|r| r.6 == 3),
        "access_version is the head's"
    );
    let owner: Vec<&str> = rows
        .iter()
        .filter(|r| r.1.to_string() == user(22))
        .map(|r| r.4.as_str())
        .collect();
    let expected_owner: Vec<&str> = {
        let mut v: Vec<&str> = MATRIX
            .iter()
            .filter(|(_, roles)| roles.contains(&"owner"))
            .map(|(p, _)| *p)
            .collect();
        v.sort_unstable();
        v
    };
    assert_eq!(owner, expected_owner);
    let cashier: BTreeSet<(&str, &str)> = rows
        .iter()
        .filter(|r| r.1.to_string() == user(23))
        .map(|r| (r.2.as_str(), r.3.as_str()))
        .collect();
    assert_eq!(
        cashier,
        BTreeSet::from([("suspended", "cashier")]),
        "suspended members are listed with their status"
    );
    assert!(
        rows.iter().all(|r| r.1.to_string() != user(24)),
        "departed members are not"
    );
}

#[tokio::test]
async fn member_permissions_v1_is_the_only_way_in_for_readers() {
    let o = org(26);
    activate(
        &mut superuser().await,
        &o,
        &membership(26),
        &user(26),
        "owner",
        true,
    )
    .await
    .unwrap();
    for domain in [
        "shared",
        "workflow",
        "payments",
        "commerce",
        "retail",
        "finance",
        "messaging",
    ] {
        let mut conn = acting_as(&format!("{domain}_producer"), Some(&o)).await;
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM organization.member_permissions_v1")
                .fetch_one(&mut conn)
                .await
                .unwrap();
        assert!(rows > 0, "{domain} reads the view");
        let base = conn
            .execute(sqlx::raw_sql("SELECT 1 FROM organization.memberships"))
            .await;
        assert_eq!(code(base).as_deref(), Some("42501"), "{domain} base table");
    }
    for domain in ["notifications", "support"] {
        let mut conn = acting_as(&format!("{domain}_producer"), Some(&o)).await;
        let result = conn
            .execute(sqlx::raw_sql(
                "SELECT 1 FROM organization.member_permissions_v1",
            ))
            .await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{domain}");
    }
}

/// Member commands in organization authorize through the same view as every
/// other domain (`CommandTx::run_member`; migration `20261218000002`).
#[tokio::test]
async fn organization_producer_reads_its_own_membership_view() {
    let o = org(40);
    activate(
        &mut superuser().await,
        &o,
        &membership(40),
        &user(40),
        "owner",
        true,
    )
    .await
    .unwrap();
    let mut conn = acting_as("organization_producer", Some(&o)).await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM organization.member_permissions_v1")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    let owners = MATRIX
        .iter()
        .filter(|(_, roles)| roles.contains(&"owner"))
        .count() as i64;
    assert_eq!(rows, owners, "the Owner's permissions");
}

#[tokio::test]
async fn member_permissions_v1_is_owned_by_the_contract_role_behind_a_barrier() {
    let (owner, options): (String, Vec<String>) = sqlx::query_as(
        "SELECT pg_get_userbyid(c.relowner)::text, coalesce(c.reloptions, '{}') \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'organization' AND c.relname = 'member_permissions_v1'",
    )
    .fetch_one(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(owner, "organization_contract");
    assert!(
        options.contains(&"security_barrier=true".to_owned()),
        "{options:?}"
    );
}

#[tokio::test]
async fn every_organization_tenant_table_forces_row_level_security() {
    let tables: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, c.relrowsecurity, c.relforcerowsecurity \
         FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'organization' AND c.relkind = 'r' \
           AND c.relname NOT IN ('roles', 'permissions', 'role_permissions') \
         ORDER BY 1",
    )
    .fetch_all(&mut superuser().await)
    .await
    .unwrap();
    assert_eq!(
        tables.iter().map(|t| t.0.as_str()).collect::<Vec<_>>(),
        [
            "business_settings",
            "command_keys",
            "invitations",
            "member_home_branches",
            "membership_transitions",
            "memberships",
            "org_access_heads",
            "role_change_requests"
        ]
    );
    assert!(tables.iter().all(|t| t.1 && t.2), "{tables:?}");
}

#[tokio::test]
async fn an_organization_command_key_commits_only_with_its_final_outcome() {
    let o = org(27);
    let mut conn = producer(&o).await;
    let insert = "INSERT INTO organization.command_keys \
                  (id, organization_id, actor_user_id, command_kind, key, fingerprint_version, \
                   fingerprint, created_at) \
                  VALUES ($1::uuid, $2::uuid, NULL, 'activate_founding_membership', $3::uuid, 1, \
                          sha256('x'), clock_timestamp())";
    let result = conn
        .execute(sqlx::query(insert).bind(id(27)).bind(&o).bind(id(27)))
        .await;
    assert_eq!(code(result).as_deref(), Some("23514"), "no outcome");

    let mut tx = conn.begin().await.unwrap();
    sqlx::query(insert)
        .bind(id(28))
        .bind(&o)
        .bind(id(28))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE organization.command_keys \
         SET outcome = 'refused', refusal_code = 'already_founded', completed_at = clock_timestamp() \
         WHERE id = $1::uuid",
    )
    .bind(id(28))
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let again = conn
        .execute(
            sqlx::query(
                "UPDATE organization.command_keys SET refusal_code = 'other' WHERE id = $1::uuid",
            )
            .bind(id(28)),
        )
        .await;
    assert_eq!(
        code(again).as_deref(),
        Some("23514"),
        "the outcome is final"
    );

    let duplicate = conn
        .execute(sqlx::query(insert).bind(id(29)).bind(&o).bind(id(28)))
        .await;
    assert_eq!(code(duplicate).as_deref(), Some("23505"));
}

/// A pending request `n` in `org`: a role change of `membership` from
/// `from` to `to`, or (no membership) an invitation of `phone` as `to`.
async fn role_change_request(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    membership: Option<&str>,
    from: Option<&str>,
    phone: Option<&str>,
    to: &str,
) -> Result<(), sqlx::Error> {
    let kind = if phone.is_some() {
        "invitation"
    } else {
        "role_change"
    };
    sqlx::query(
        "INSERT INTO organization.role_change_requests \
         (id, organization_id, kind, membership_id, from_role_code, phone_e164, to_role_code, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3, $4::uuid, $5, $6, $7, $8::uuid, 'pending', \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(kind)
    .bind(membership)
    .bind(from)
    .bind(phone)
    .bind(to)
    .bind(user(n))
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn team_05_one_pending_role_change_request_per_member_or_phone() {
    let o = org(60);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(60), &user(60), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(61), &user(61), "manager", false)
        .await
        .unwrap();
    let m = membership(61);
    role_change_request(&mut conn, &o, 600, Some(&m), Some("manager"), None, "owner")
        .await
        .unwrap();
    assert_eq!(
        code(
            role_change_request(
                &mut conn,
                &o,
                601,
                Some(&m),
                Some("manager"),
                None,
                "finance"
            )
            .await
        )
        .as_deref(),
        Some("23505"),
        "one pending request per member"
    );
    role_change_request(
        &mut conn,
        &o,
        602,
        None,
        None,
        Some("+260971000060"),
        "finance",
    )
    .await
    .unwrap();
    assert_eq!(
        code(
            role_change_request(
                &mut conn,
                &o,
                603,
                None,
                None,
                Some("+260971000060"),
                "owner"
            )
            .await
        )
        .as_deref(),
        Some("23505"),
        "one pending invitation request per phone"
    );
    for (n, membership, from, phone, why) in [
        (
            604,
            None,
            Some("manager"),
            None,
            "a role change names its member",
        ),
        (
            605,
            Some(m.as_str()),
            None,
            None,
            "and the role it changes from",
        ),
        (
            606,
            Some(m.as_str()),
            Some("manager"),
            Some("+260971000061"),
            "never a phone",
        ),
        (
            607,
            None,
            Some("manager"),
            Some("+260971000062"),
            "an invitation names no role to change from",
        ),
    ] {
        assert_eq!(
            code(role_change_request(&mut conn, &o, n, membership, from, phone, "owner").await)
                .as_deref(),
            Some("23514"),
            "{why}"
        );
    }
    assert_eq!(
        code(
            role_change_request(&mut conn, &o, 608, None, None, Some("not a phone"), "owner").await
        )
        .as_deref(),
        Some("23514"),
        "a phone in E.164"
    );
}

#[tokio::test]
async fn team_05_a_role_change_request_ends_once_and_is_never_edited_or_deleted() {
    let o = org(61);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(62), &user(62), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(63), &user(63), "finance", false)
        .await
        .unwrap();
    let m = membership(63);
    role_change_request(
        &mut conn,
        &o,
        610,
        Some(&m),
        Some("finance"),
        None,
        "viewer",
    )
    .await
    .unwrap();
    let end =
        |status: &'static str, approval: Option<u32>, lapse: Option<&'static str>, version: i32| {
            sqlx::query(
                "UPDATE organization.role_change_requests SET status = $2, \
             ended_at = clock_timestamp(), approval_ref = $3::uuid, lapse_reason = $4, \
             version = $5 WHERE id = $1::uuid",
            )
            .bind(id(610))
            .bind(status)
            .bind(approval.map(id))
            .bind(lapse)
            .bind(version)
        };
    assert_eq!(
        code(conn.execute(end("applied", None, None, 2)).await).as_deref(),
        Some("23514"),
        "applied names its approval"
    );
    assert_eq!(
        code(conn.execute(end("lapsed", Some(611), None, 2)).await).as_deref(),
        Some("23514"),
        "a lapse says why"
    );
    assert_eq!(
        code(conn.execute(end("applied", Some(611), None, 3)).await).as_deref(),
        Some("23514"),
        "the version moves by one"
    );
    conn.execute(end("applied", Some(611), None, 2))
        .await
        .unwrap();
    assert_eq!(
        code(conn.execute(end("rejected", Some(611), None, 3)).await).as_deref(),
        Some("23514"),
        "it ends once"
    );
    for statement in [
        "UPDATE organization.role_change_requests SET to_role_code = 'owner'",
        "DELETE FROM organization.role_change_requests",
    ] {
        assert_eq!(
            code(conn.execute(sqlx::raw_sql(statement)).await).as_deref(),
            Some("42501"),
            "{statement}"
        );
    }
    // Withdrawn by the requester before any decision: no approval.
    role_change_request(
        &mut conn,
        &o,
        612,
        Some(&m),
        Some("finance"),
        None,
        "manager",
    )
    .await
    .unwrap();
    sqlx::query(
        "UPDATE organization.role_change_requests SET status = 'withdrawn', \
         ended_at = clock_timestamp(), version = 2 WHERE id = $1::uuid",
    )
    .bind(id(612))
    .execute(&mut conn)
    .await
    .unwrap();
}

/// A request is open for seven days (task 32, 2 Jan 2027): only after that can
/// it end `expired`, which makes room for a new one.
#[tokio::test]
async fn team_05_a_request_expires_only_after_seven_days() {
    let o = org(88);
    let mut conn = producer(&o).await;
    for (n, age, allowed) in [(880, "6 days 23 hours", false), (881, "7 days", true)] {
        sqlx::query(
            "INSERT INTO organization.role_change_requests \
             (id, organization_id, kind, phone_e164, to_role_code, requested_by_user_id, \
              status, created_at, version) \
             VALUES ($1::uuid, $2::uuid, 'invitation', $3, 'finance', $4::uuid, 'pending', \
                     clock_timestamp() - $5::interval, 1)",
        )
        .bind(id(n))
        .bind(&o)
        .bind(format!("+260971000{n}"))
        .bind(user(88))
        .bind(age)
        .execute(&mut conn)
        .await
        .unwrap();
        let ended = sqlx::query(
            "UPDATE organization.role_change_requests SET status = 'expired', \
             ended_at = clock_timestamp(), version = 2 WHERE id = $1::uuid",
        )
        .bind(id(n))
        .execute(&mut conn)
        .await;
        if allowed {
            ended.unwrap();
        } else {
            assert_eq!(code(ended).as_deref(), Some("23514"), "{age}");
        }
    }
    role_change_request(
        &mut conn,
        &o,
        882,
        None,
        None,
        Some("+260971000881"),
        "owner",
    )
    .await
    .unwrap();
}

/// A pending `suspend` or `remove` request `n` of `membership`, an Owner,
/// with `to` as the role it names.
async fn ending_request(
    conn: &mut PgConnection,
    org: &str,
    n: u32,
    kind: &str,
    membership: &str,
    to: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO organization.role_change_requests \
         (id, organization_id, kind, membership_id, from_role_code, to_role_code, \
          requested_by_user_id, status, created_at, version) \
         VALUES ($1::uuid, $2::uuid, $3, $4::uuid, 'owner', $5, $6::uuid, 'pending', \
                 clock_timestamp(), 1)",
    )
    .bind(id(n))
    .bind(org)
    .bind(kind)
    .bind(membership)
    .bind(to)
    .bind(user(n))
    .execute(conn)
    .await
    .map(|_| ())
}

/// TEAM-05, decided by Mwapsam 25 Dec 2026: suspending or removing an Owner
/// is a kind of request too, of one live member whose role it leaves as it
/// is, and a member has one pending request whatever it asks.
#[tokio::test]
async fn team_05_suspending_or_removing_an_owner_is_a_request_that_leaves_the_role_as_it_is() {
    let o = org(70);
    let mut conn = producer(&o).await;
    activate(&mut conn, &o, &membership(70), &user(70), "owner", true)
        .await
        .unwrap();
    activate(&mut conn, &o, &membership(71), &user(71), "owner", false)
        .await
        .unwrap();
    let m = membership(71);
    assert_eq!(
        code(ending_request(&mut conn, &o, 700, "suspend", &m, "manager").await).as_deref(),
        Some("23514"),
        "the role does not change"
    );
    ending_request(&mut conn, &o, 701, "suspend", &m, "owner")
        .await
        .unwrap();
    assert_eq!(
        code(ending_request(&mut conn, &o, 702, "remove", &m, "owner").await).as_deref(),
        Some("23505"),
        "one pending request per member, of any kind"
    );
    assert_eq!(
        code(
            role_change_request(&mut conn, &o, 703, Some(&m), Some("owner"), None, "manager").await
        )
        .as_deref(),
        Some("23505"),
        "also against a role change"
    );
    assert_eq!(
        code(
            sqlx::query(
                "INSERT INTO organization.role_change_requests \
                 (id, organization_id, kind, phone_e164, to_role_code, requested_by_user_id, \
                  status, created_at, version) \
                 VALUES ($1::uuid, $2::uuid, 'remove', '+260971000001', 'owner', $3::uuid, \
                         'pending', clock_timestamp(), 1)",
            )
            .bind(id(704))
            .bind(&o)
            .bind(user(704))
            .execute(&mut conn)
            .await
        )
        .as_deref(),
        Some("23514"),
        "it names a member, not a phone"
    );
    assert_eq!(
        code(
            sqlx::query("UPDATE organization.role_change_requests SET kind = 'remove'")
                .execute(&mut conn)
                .await
        )
        .as_deref(),
        Some("42501"),
        "a request's kind is never edited"
    );
}

#[tokio::test]
async fn r08_role_change_requests_are_reached_only_in_their_own_organization() {
    let (a, b) = (org(62), org(63));
    let mut conn = producer(&a).await;
    activate(&mut conn, &a, &membership(64), &user(64), "owner", true)
        .await
        .unwrap();
    role_change_request(
        &mut conn,
        &a,
        620,
        None,
        None,
        Some("+260971000064"),
        "owner",
    )
    .await
    .unwrap();
    let mut other = producer(&b).await;
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM organization.role_change_requests")
        .fetch_one(&mut other)
        .await
        .unwrap();
    assert_eq!(seen, 0);
    assert_eq!(
        code(
            role_change_request(
                &mut other,
                &a,
                621,
                None,
                None,
                Some("+260971000065"),
                "owner"
            )
            .await
        )
        .as_deref(),
        Some("42501"),
        "never into another organization"
    );
}
