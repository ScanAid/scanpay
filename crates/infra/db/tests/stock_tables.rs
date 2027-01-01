//! retail's stock (Phase 2; POS-13; decided by Mwapsam 21 Dec 2026), against
//! real PostgreSQL with the real roles: `stock_levels`, `stock_movements`
//! and `return_lines.restock`. A level is always what its movements add up
//! to: each movement continues the one before it, a level never changes
//! without one, and none is edited or deleted. A sale's or return's movement
//! is exactly what was sold or put back, once. Their commands are tested in
//! the retail crate.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL` (see `common`). Uses the database
//! `scanpay_stock_test`. Each test uses its own organization and ids.

use sqlx::{Connection, Executor, PgConnection, postgres::PgConnectOptions};
use tokio::sync::OnceCell;

mod common;

static PREPARED: OnceCell<PgConnectOptions> = OnceCell::const_new();

async fn superuser() -> PgConnection {
    let options = PREPARED
        .get_or_init(|| common::migrated_database("scanpay_stock_test"))
        .await
        .clone();
    PgConnection::connect_with(&options).await.unwrap()
}

/// A UUID v7 numbered `n` within organization number `o`; `n` 0 is the
/// organization itself.
fn id(o: u32, n: u32) -> String {
    format!("0193b3a0-{o:04x}-7000-8000-{n:012x}")
}
const USER: u32 = 1;
const PRODUCT: u32 = 3;
const SALE: u32 = 10;
const RETURN: u32 = 20;
const BRANCH: u32 = 30;
const OTHER_BRANCH: u32 = 31;

/// Logs in as `scanpay_app`, then acts as `role` with organization `o` as
/// the tenant context, as a transaction from `scanpay-tx` would.
async fn acting_as(role: &'static str, o: u32) -> PgConnection {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET SESSION AUTHORIZATION scanpay_app"))
        .await
        .unwrap();
    sqlx::query(
        "SELECT set_config('role', $1, false), set_config('app.organization_id', $2, false)",
    )
    .bind(role)
    .bind(id(o, 0))
    .execute(&mut conn)
    .await
    .unwrap();
    conn
}

async fn producer(o: u32) -> PgConnection {
    acting_as("retail_producer", o).await
}

fn code(result: Result<impl Sized, sqlx::Error>) -> Option<String> {
    let err = result.err()?;
    err.as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned())
}

/// Organization `o`'s product, as superuser.
async fn seed_product(o: u32) {
    sqlx::query(
        "INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
           currency, created_by_user_id, created_at, updated_at, version) \
         VALUES ($1::uuid, $2::uuid, 'Soda', true, 1500, 'ZMW', $1::uuid, clock_timestamp(), \
           clock_timestamp(), 1)",
    )
    .bind(id(o, PRODUCT))
    .bind(id(o, 0))
    .execute(&mut superuser().await)
    .await
    .unwrap();
}

/// A sale of three sodas on two lines (2 and 1), in `state`, and return
/// `RETURN` of two of them, one put back on the shelf. As superuser, behind
/// the triggers.
async fn seed_sale(o: u32, state: &str) {
    let mut conn = superuser().await;
    conn.execute(sqlx::raw_sql("SET session_replication_role = replica"))
        .await
        .unwrap();
    let (org, product, sale, ret) = (id(o, 0), id(o, PRODUCT), id(o, SALE), id(o, RETURN));
    let branch = id(o, BRANCH);
    let script = format!(
        "INSERT INTO retail.till_sessions (id, organization_id, till_id, device_ref, \
           cashier_session_ref, opened_by_user_id, currency, float_minor, state, opened_at, \
           version, branch_ref) \
         VALUES ('{sale}', '{org}', '{sale}', '{sale}', '{sale}', '{sale}', 'ZMW', 0, 'open', \
           now(), 1, '{branch}'); \
         INSERT INTO retail.pos_sales (id, organization_id, till_session_id, created_by_user_id, \
           device_ref, cashier_session_ref, state, currency, payable_minor, created_at, \
           completed_at, version) \
         VALUES ('{sale}', '{org}', '{sale}', '{sale}', '{sale}', '{sale}', '{state}', 'ZMW', \
           4500, now(), CASE WHEN '{state}' = 'completed' THEN now() END, 2); \
         INSERT INTO retail.sale_lines (organization_id, sale_id, line_no, product_ref, \
           product_name, quantity, unit_price_minor, line_total_minor) \
         VALUES ('{org}', '{sale}', 1, '{product}', 'Soda', 2, 1500, 3000), \
                ('{org}', '{sale}', 2, '{product}', 'Soda', 1, 1500, 1500); \
         INSERT INTO retail.returns (id, organization_id, sale_id, currency, amount_minor, \
           reason, authorized_by_user_id, authorized_at) \
         VALUES ('{ret}', '{org}', '{sale}', 'ZMW', 3000, 'x', '{sale}', now()); \
         INSERT INTO retail.return_lines (organization_id, return_id, sale_id, line_no, \
           quantity, amount_minor, restock) \
         VALUES ('{org}', '{ret}', '{sale}', 1, 1, 1500, true), \
                ('{org}', '{ret}', '{sale}', 2, 1, 1500, false)"
    );
    conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(script)))
        .await
        .unwrap();
}

/// One movement, as a command writes it.
struct Move {
    kind: &'static str,
    quantity: i64,
    sale: Option<String>,
    ret: Option<String>,
    reason: Option<&'static str>,
    branch: u32,
}

fn moved(kind: &'static str, quantity: i64) -> Move {
    Move {
        kind,
        quantity,
        sale: None,
        ret: None,
        reason: (kind == "adjustment").then_some("Broken"),
        branch: BRANCH,
    }
}

/// Moves organization `o`'s product: the level (made at its first movement),
/// then the movement, committed together.
async fn apply(conn: &mut PgConnection, o: u32, m: Move) -> Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    let (on_hand, seq): (i64, i64) = sqlx::query_as(
        "INSERT INTO retail.stock_levels AS l \
         (organization_id, product_id, tracked, on_hand, last_seq, updated_at, branch_ref) \
         VALUES ($1::uuid, $2::uuid, true, $3, 1, clock_timestamp(), $4::uuid) \
         ON CONFLICT (organization_id, product_id, branch_ref) DO UPDATE \
         SET tracked = true, on_hand = l.on_hand + $3, last_seq = l.last_seq + 1, \
             updated_at = clock_timestamp() \
         RETURNING on_hand, last_seq",
    )
    .bind(id(o, 0))
    .bind(id(o, PRODUCT))
    .bind(m.quantity)
    .bind(id(o, m.branch))
    .fetch_one(&mut *tx)
    .await?;
    movement(&mut tx, o, &m, seq, on_hand).await?;
    tx.commit().await
}

async fn movement(
    conn: &mut PgConnection,
    o: u32,
    m: &Move,
    seq: i64,
    on_hand: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
           quantity, on_hand_after, sale_id, return_id, reason, recorded_by_user_id, recorded_at, \
           branch_ref) \
         VALUES (gen_random_uuid(), $1::uuid, $2::uuid, $3, $4, $5, $6, $7::uuid, $8::uuid, $9, \
           $10::uuid, clock_timestamp(), $11::uuid)",
    )
    .bind(id(o, 0))
    .bind(id(o, PRODUCT))
    .bind(seq)
    .bind(m.kind)
    .bind(m.quantity)
    .bind(on_hand)
    .bind(&m.sale)
    .bind(&m.ret)
    .bind(m.reason)
    .bind(id(o, USER))
    .bind(id(o, m.branch))
    .execute(conn)
    .await
    .map(|_| ())
}

async fn on_hand(o: u32) -> i64 {
    sqlx::query_scalar("SELECT on_hand FROM retail.stock_levels WHERE organization_id = $1::uuid")
        .bind(id(o, 0))
        .fetch_one(&mut superuser().await)
        .await
        .unwrap()
}

#[tokio::test]
async fn pos13_a_level_is_what_its_movements_add_up_to_and_may_go_below_zero() {
    let o = 1;
    seed_product(o).await;
    let mut conn = producer(o).await;
    for m in [
        moved("opening_count", 5),
        moved("received", 10),
        moved("adjustment", -20),
    ] {
        apply(&mut conn, o, m).await.unwrap();
    }
    assert_eq!(on_hand(o).await, -5);
}

#[tokio::test]
async fn pos13_the_first_movement_is_an_opening_count_which_may_be_zero() {
    let o = 2;
    seed_product(o).await;
    let mut conn = producer(o).await;
    let first = apply(&mut conn, o, moved("received", 5)).await;
    assert_eq!(code(first).as_deref(), Some("23514"));
    apply(&mut conn, o, moved("opening_count", 0))
        .await
        .unwrap();
    assert_eq!(on_hand(o).await, 0);
}

#[tokio::test]
async fn pos13_each_kind_moves_stock_its_own_way() {
    let o = 3;
    seed_product(o).await;
    let mut conn = producer(o).await;
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    for (what, m) in [
        ("nothing received", moved("received", 0)),
        ("received is never negative", moved("received", -1)),
        ("too much received", moved("received", 1_000_001)),
        ("an adjustment changes something", moved("adjustment", 0)),
        ("too large an adjustment", moved("adjustment", -1_000_001)),
        ("an unknown kind", moved("stolen", -1)),
        ("an opening count below zero", moved("opening_count", -6)),
        (
            "an adjustment without a reason",
            Move {
                reason: None,
                ..moved("adjustment", -1)
            },
        ),
        ("a sale movement without its sale", moved("sale", -1)),
        ("a return movement without its return", moved("return", 1)),
    ] {
        let refused = apply(&mut conn, o, m).await;
        assert_eq!(code(refused).as_deref(), Some("23514"), "{what}");
    }
    assert_eq!(on_hand(o).await, 5);
}

#[tokio::test]
async fn pos13_a_level_never_changes_without_its_movement() {
    let o = 4;
    seed_product(o).await;
    let mut conn = producer(o).await;
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    for (what, change) in [
        ("the level alone", "on_hand = 9"),
        (
            "a step with no movement",
            "on_hand = 9, last_seq = last_seq + 1",
        ),
        ("a skipped step", "last_seq = last_seq + 2"),
        ("a step back", "last_seq = last_seq - 1"),
    ] {
        let sql = format!("UPDATE retail.stock_levels SET {change}");
        let refused = conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql))).await;
        assert_eq!(code(refused).as_deref(), Some("23514"), "{what}");
    }
    // A movement that doesn't match the level, or repeats a step.
    let m = moved("received", 5);
    for (seq, after) in [(2, 10), (1, 5), (1, 10)] {
        let refused = movement(&mut conn, o, &m, seq, after).await;
        assert!(refused.is_err(), "seq {seq}, after {after}");
    }
    assert_eq!(on_hand(o).await, 5);
}

#[tokio::test]
async fn pos13_tracking_stops_and_starts_again_only_with_a_new_count() {
    let o = 5;
    seed_product(o).await;
    let mut conn = producer(o).await;
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    conn.execute(sqlx::raw_sql(
        "UPDATE retail.stock_levels SET tracked = false",
    ))
    .await
    .unwrap();
    let untracked = movement(&mut conn, o, &moved("received", 1), 2, 6).await;
    assert_eq!(code(untracked).as_deref(), Some("23514"));
    let silently = conn
        .execute(sqlx::raw_sql(
            "UPDATE retail.stock_levels SET tracked = true",
        ))
        .await;
    assert_eq!(code(silently).as_deref(), Some("23514"));
    let without_a_count = apply(&mut conn, o, moved("received", 1)).await;
    assert_eq!(code(without_a_count).as_deref(), Some("23514"));
    apply(&mut conn, o, moved("opening_count", -2))
        .await
        .unwrap();
    assert_eq!(on_hand(o).await, 3);
}

#[tokio::test]
async fn pos13_a_sale_takes_out_exactly_what_it_sold_once() {
    let o = 6;
    seed_product(o).await;
    seed_sale(o, "completed").await;
    let mut conn = producer(o).await;
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    let sold = |quantity| Move {
        sale: Some(id(o, SALE)),
        ..moved("sale", quantity)
    };
    assert_eq!(
        code(apply(&mut conn, o, sold(-2)).await).as_deref(),
        Some("23514"),
        "both lines count"
    );
    apply(&mut conn, o, sold(-3)).await.unwrap();
    assert_eq!(
        code(apply(&mut conn, o, sold(-3)).await).as_deref(),
        Some("23505"),
        "once"
    );
    assert_eq!(on_hand(o).await, 2);

    let open = 7;
    seed_product(open).await;
    seed_sale(open, "open").await;
    let mut conn = producer(open).await;
    apply(&mut conn, open, moved("opening_count", 5))
        .await
        .unwrap();
    let unsold = Move {
        sale: Some(id(open, SALE)),
        ..moved("sale", -3)
    };
    assert_eq!(
        code(apply(&mut conn, open, unsold).await).as_deref(),
        Some("23514"),
        "an open sale has sold nothing"
    );
}

#[tokio::test]
async fn pos13_a_return_puts_back_exactly_its_restocked_lines_once() {
    let o = 8;
    seed_product(o).await;
    seed_sale(o, "completed").await;
    let mut conn = producer(o).await;
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    let back = |quantity| Move {
        ret: Some(id(o, RETURN)),
        ..moved("return", quantity)
    };
    assert_eq!(
        code(apply(&mut conn, o, back(2)).await).as_deref(),
        Some("23514"),
        "only the line put back on the shelf"
    );
    apply(&mut conn, o, back(1)).await.unwrap();
    assert_eq!(
        code(apply(&mut conn, o, back(1)).await).as_deref(),
        Some("23505"),
        "once"
    );
    assert_eq!(on_hand(o).await, 6);
}

#[tokio::test]
async fn r03_movements_are_never_edited_and_nothing_is_deleted() {
    let o = 9;
    seed_product(o).await;
    let mut conn = producer(o).await;
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    for denied in [
        "UPDATE retail.stock_movements SET quantity = 1",
        "DELETE FROM retail.stock_movements",
        "DELETE FROM retail.stock_levels",
        "UPDATE retail.stock_levels SET product_id = organization_id",
        "UPDATE retail.return_lines SET restock = true",
    ] {
        let result = conn.execute(sqlx::raw_sql(denied)).await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{denied}");
    }
}

#[tokio::test]
async fn r08_stock_is_reached_only_in_its_own_organization_and_only_by_retail() {
    let (a, b) = (10, 11);
    seed_product(a).await;
    seed_product(b).await;
    apply(&mut producer(a).await, a, moved("opening_count", 5))
        .await
        .unwrap();
    for table in ["stock_levels", "stock_movements"] {
        let count = format!("SELECT count(*) FROM retail.{table}");
        let seen: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count.clone()))
            .fetch_one(&mut producer(b).await)
            .await
            .unwrap();
        assert_eq!(seen, 0, "{table}");
        let mut other = acting_as("shared_producer", a).await;
        let denied = other
            .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(count)))
            .await;
        assert_eq!(code(denied).as_deref(), Some("42501"), "{table}");
    }
    // A level names a product of its own organization.
    let elsewhere = sqlx::query(
        "INSERT INTO retail.stock_levels \
         (organization_id, product_id, tracked, on_hand, last_seq, updated_at, branch_ref) \
         VALUES ($1::uuid, $2::uuid, true, 0, 1, clock_timestamp(), $1::uuid)",
    )
    .bind(id(b, 0))
    .bind(id(a, PRODUCT))
    .execute(&mut producer(b).await)
    .await;
    assert_eq!(code(elsewhere).as_deref(), Some("23503"));
    // And a row can't be written for another organization.
    let planted = sqlx::query(
        "INSERT INTO retail.stock_levels \
         (organization_id, product_id, tracked, on_hand, last_seq, updated_at, branch_ref) \
         VALUES ($1::uuid, $2::uuid, true, 0, 1, clock_timestamp(), $1::uuid)",
    )
    .bind(id(a, 0))
    .bind(id(a, PRODUCT))
    .execute(&mut producer(b).await)
    .await;
    assert_eq!(code(planted).as_deref(), Some("42501"));
}

/// One skip, as the command writes it: `quantity` units of the product of
/// sale `SALE`, made at `made`, covered by a count recorded at `counted`.
async fn skip(
    conn: &mut PgConnection,
    o: u32,
    quantity: i64,
    made: &str,
    counted: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO retail.stock_skips \
         (organization_id, sale_id, product_id, quantity, made_at, counted_at, recorded_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5::timestamptz, $6::timestamptz, \
                 clock_timestamp())",
    )
    .bind(id(o, 0))
    .bind(id(o, SALE))
    .bind(id(o, PRODUCT))
    .bind(quantity)
    .bind(made)
    .bind(counted)
    .execute(conn)
    .await
    .map(|_| ())
}

#[tokio::test]
async fn v17_a_stock_skip_is_a_checked_record_that_is_never_edited_or_deleted() {
    let o = 30;
    seed_product(o).await;
    seed_sale(o, "completed").await;
    let mut conn = producer(o).await;

    // The count must come after the sale, and a skip is of at least one unit.
    assert_eq!(
        code(
            skip(
                &mut conn,
                o,
                2,
                "2026-12-26T10:00:00Z",
                "2026-12-26T10:00:00Z"
            )
            .await
        )
        .as_deref(),
        Some("23514"),
        "a count at the same moment does not cover a sale"
    );
    assert_eq!(
        code(
            skip(
                &mut conn,
                o,
                0,
                "2026-12-26T10:00:00Z",
                "2026-12-26T11:00:00Z"
            )
            .await
        )
        .as_deref(),
        Some("23514")
    );
    skip(
        &mut conn,
        o,
        2,
        "2026-12-26T10:00:00Z",
        "2026-12-26T11:00:00Z",
    )
    .await
    .unwrap();
    assert_eq!(
        code(
            skip(
                &mut conn,
                o,
                2,
                "2026-12-26T10:00:00Z",
                "2026-12-26T11:00:00Z"
            )
            .await
        )
        .as_deref(),
        Some("23505"),
        "one skip per sale and product"
    );

    // Nothing is edited or deleted by the producer, the only role that writes it.
    for denied in [
        "UPDATE retail.stock_skips SET quantity = 1",
        "DELETE FROM retail.stock_skips",
        "TRUNCATE retail.stock_skips",
    ] {
        let result = conn.execute(sqlx::raw_sql(denied)).await;
        assert_eq!(code(result).as_deref(), Some("42501"), "{denied}");
    }
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM retail.stock_skips")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(kept, 1);

    // It names a sale of its own organization: another organization's is
    // refused by row-level security, and one that doesn't exist by the key.
    seed_product(31).await;
    seed_sale(31, "completed").await;
    let foreign = sqlx::query(
        "INSERT INTO retail.stock_skips \
         (organization_id, sale_id, product_id, quantity, made_at, counted_at, recorded_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 1, '2026-12-26T10:00:00Z', \
                 '2026-12-26T11:00:00Z', clock_timestamp())",
    )
    .bind(id(31, 0))
    .bind(id(31, SALE))
    .bind(id(31, PRODUCT))
    .execute(&mut conn)
    .await;
    assert_eq!(code(foreign).as_deref(), Some("42501"));
    let missing = sqlx::query(
        "INSERT INTO retail.stock_skips \
         (organization_id, sale_id, product_id, quantity, made_at, counted_at, recorded_at) \
         VALUES ($1::uuid, $2::uuid, $3::uuid, 1, '2026-12-26T10:00:00Z', \
                 '2026-12-26T11:00:00Z', clock_timestamp())",
    )
    .bind(id(o, 0))
    .bind(id(o, 99))
    .bind(id(o, PRODUCT))
    .execute(&mut conn)
    .await;
    assert_eq!(code(missing).as_deref(), Some("23503"));
}

async fn level(o: u32, branch: u32) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT on_hand FROM retail.stock_levels \
         WHERE organization_id = $1::uuid AND branch_ref = $2::uuid",
    )
    .bind(id(o, 0))
    .bind(id(o, branch))
    .fetch_optional(&mut superuser().await)
    .await
    .unwrap()
}

#[tokio::test]
async fn u6_each_branch_counts_and_moves_its_own_stock() {
    let o = 40;
    seed_product(o).await;
    let mut conn = producer(o).await;
    let there = |kind, quantity| Move {
        branch: OTHER_BRANCH,
        ..moved(kind, quantity)
    };
    apply(&mut conn, o, moved("opening_count", 5))
        .await
        .unwrap();
    let uncounted = apply(&mut conn, o, there("received", 7)).await;
    assert_eq!(
        code(uncounted).as_deref(),
        Some("23514"),
        "not counted there yet"
    );
    apply(&mut conn, o, there("opening_count", 20))
        .await
        .unwrap();
    apply(&mut conn, o, moved("received", 1)).await.unwrap();
    apply(&mut conn, o, there("adjustment", -4)).await.unwrap();
    assert_eq!(level(o, BRANCH).await, Some(6));
    assert_eq!(level(o, OTHER_BRANCH).await, Some(16));
}

#[tokio::test]
async fn u6_a_sale_and_its_return_move_only_their_own_branchs_stock() {
    let o = 41;
    seed_product(o).await;
    seed_sale(o, "completed").await;
    let mut conn = producer(o).await;
    for branch in [BRANCH, OTHER_BRANCH] {
        let count = Move {
            branch,
            ..moved("opening_count", 10)
        };
        apply(&mut conn, o, count).await.unwrap();
    }
    let sold = |branch| Move {
        sale: Some(id(o, SALE)),
        branch,
        ..moved("sale", -3)
    };
    let back = |branch| Move {
        ret: Some(id(o, RETURN)),
        branch,
        ..moved("return", 1)
    };
    for elsewhere in [sold(OTHER_BRANCH), back(OTHER_BRANCH)] {
        let refused = apply(&mut conn, o, elsewhere).await.unwrap_err();
        assert!(
            refused.to_string().contains("in its own branch"),
            "{refused}"
        );
    }
    apply(&mut conn, o, sold(BRANCH)).await.unwrap();
    apply(&mut conn, o, back(BRANCH)).await.unwrap();
    assert_eq!(level(o, BRANCH).await, Some(8));
    assert_eq!(level(o, OTHER_BRANCH).await, Some(10));
}

#[tokio::test]
async fn u6_stock_without_a_branch_is_never_written_again() {
    let o = 42;
    seed_product(o).await;
    let mut conn = producer(o).await;
    let sql = "INSERT INTO retail.stock_levels (organization_id, product_id, tracked, on_hand, \
                 last_seq, updated_at) VALUES ($1::uuid, $2::uuid, true, 5, 1, clock_timestamp())";
    let tracked = sqlx::query(sql)
        .bind(id(o, 0))
        .bind(id(o, PRODUCT))
        .execute(&mut conn)
        .await;
    assert_eq!(code(tracked).as_deref(), Some("23514"));
    let untracked = "INSERT INTO retail.stock_levels (organization_id, product_id, tracked, \
                       on_hand, last_seq, updated_at) \
                     VALUES ($1::uuid, $2::uuid, false, 5, 1, clock_timestamp())";
    let untracked = sqlx::query(untracked)
        .bind(id(o, 0))
        .bind(id(o, PRODUCT))
        .execute(&mut conn)
        .await;
    assert_eq!(
        code(untracked).as_deref(),
        Some("23514"),
        "no movement can follow"
    );
}

/// The migration on a database with stock: a business that has only ever had
/// one branch keeps its stock there; one with several, or with one closed
/// since, counts again, and its old total and history stay as they were.
#[tokio::test]
async fn u6_one_branch_keeps_its_stock_and_several_count_again() {
    let options =
        common::database_before("scanpay_stock_branch_upgrade_test", 20_270_102_000_000).await;
    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    const ONE: u32 = 50;
    const TWO: u32 = 51;
    const ONE_CLOSED: u32 = 52;
    for (o, branches) in [(ONE, 1), (TWO, 2), (ONE_CLOSED, 2)] {
        let (org, product) = (id(o, 0), id(o, PRODUCT));
        let mut script = format!(
            "INSERT INTO shared.organizations (id, legal_name, status, created_by_user_id, \
               created_at, version) \
             VALUES ('{org}', 'Shop', 'active', '{org}', now(), 1); \
             INSERT INTO retail.products (id, organization_id, name, active, unit_price_minor, \
               currency, created_by_user_id, created_at, updated_at, version) \
             VALUES ('{product}', '{org}', 'Soda', true, 1500, 'ZMW', '{org}', now(), now(), 1); \
             INSERT INTO retail.stock_levels (organization_id, product_id, tracked, on_hand, \
               last_seq, updated_at) VALUES ('{org}', '{product}', true, 12, 2, now()); \
             INSERT INTO retail.stock_movements (id, organization_id, product_id, seq, kind, \
               quantity, on_hand_after, recorded_by_user_id, recorded_at) \
             VALUES (gen_random_uuid(), '{org}', '{product}', 1, 'opening_count', 10, 10, \
                     '{org}', now()), \
                    (gen_random_uuid(), '{org}', '{product}', 2, 'received', 2, 12, '{org}', now());"
        );
        for n in 0..branches {
            let (branch, default) = (id(o, BRANCH + n), n == 0);
            let status = if o == ONE_CLOSED && n == 1 {
                "closed"
            } else {
                "active"
            };
            script += &format!(
                "INSERT INTO shared.branches (id, organization_id, code, name, status, is_default, \
                   created_by_user_id, created_at, version, connect_ref) \
                 VALUES ('{branch}', '{org}', 'B0{n}', 'Branch', '{status}', {default}, '{org}', \
                   now(), 1, shared.new_connect_ref());"
            );
        }
        let script = format!("SET session_replication_role = replica; {script}");
        conn.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(script)))
            .await
            .unwrap();
    }
    conn.close().await.unwrap();
    common::migrate_rest(&options).await.unwrap();

    let mut conn = PgConnection::connect_with(&options).await.unwrap();
    for o in [ONE, TWO, ONE_CLOSED] {
        let levels: Vec<(Option<String>, bool, i64, i64)> = sqlx::query_as(
            "SELECT branch_ref::text, tracked, on_hand, last_seq FROM retail.stock_levels \
             WHERE organization_id = $1::uuid",
        )
        .bind(id(o, 0))
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let history: Vec<(Option<String>, i64, i64)> = sqlx::query_as(
            "SELECT branch_ref::text, seq, on_hand_after FROM retail.stock_movements \
             WHERE organization_id = $1::uuid ORDER BY seq",
        )
        .bind(id(o, 0))
        .fetch_all(&mut conn)
        .await
        .unwrap();
        let kept = (o == ONE).then(|| id(o, BRANCH));
        assert_eq!(
            levels,
            [(kept.clone(), o == ONE, 12, 2)],
            "organization {o}"
        );
        assert_eq!(history, [(kept.clone(), 1, 10), (kept, 2, 12)]);
    }
    let forced: bool = sqlx::query_scalar(
        "SELECT bool_and(relrowsecurity AND relforcerowsecurity) FROM pg_class WHERE oid IN \
           ('retail.stock_levels'::regclass, 'retail.stock_movements'::regclass, \
            'shared.branches'::regclass)",
    )
    .fetch_one(&mut conn)
    .await
    .unwrap();
    assert!(forced, "isolation is forced again");

    // A branch of the business that counts again starts from 1, its own way.
    conn.execute(sqlx::raw_sql(
        "SET SESSION AUTHORIZATION scanpay_app; SET ROLE retail_producer",
    ))
    .await
    .unwrap();
    sqlx::query("SELECT set_config('app.organization_id', $1, false)")
        .bind(id(TWO, 0))
        .execute(&mut conn)
        .await
        .unwrap();
    let recount = Move {
        branch: OTHER_BRANCH,
        ..moved("opening_count", 4)
    };
    apply(&mut conn, TWO, recount).await.unwrap();
    let revived = conn
        .execute(sqlx::raw_sql(
            "UPDATE retail.stock_levels SET tracked = true WHERE branch_ref IS NULL",
        ))
        .await;
    assert_eq!(
        code(revived).as_deref(),
        Some("23514"),
        "the old total stays retired"
    );
}
