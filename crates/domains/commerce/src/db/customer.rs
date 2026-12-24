//! Customer records (04 §8.2; V24, decided 24 Dec 2026): `create_customer`,
//! `update_customer`, `erase_customer`, and the lookups. A record holds a
//! name, an optional phone and an optional note.
//!
//! Personal data stays out of every stored command result and audit record:
//! a command's result is only the customer's id, and the API reads the
//! customer's current record to answer. So erasing a customer leaves nothing
//! of them behind in a replayable result.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx, SignedIn,
    domain::Commerce,
};
use scanpay_types::{IdempotencyKey, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::domain::customer::{CustomerChange, CustomerFields, CustomerSearch, NewCustomer};

/// V24: Owner and Manager create, edit and erase customers.
const MANAGE: &str = "customer.manage";
/// V24: Owner, Manager, Cashier and Viewer look customers up.
const READ: &str = "customer.read";

/// The name an erased customer keeps; the table's CHECK says the same.
const ERASED_NAME: &str = "Erased customer";

/// One customer, as the API returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Customer {
    pub customer_id: Uuid,
    pub name: String,
    pub phone: Option<String>,
    pub note: Option<String>,
    pub status: String,
    pub version: i32,
}

/// The customer columns as the API names them, then `$tail`.
macro_rules! select_customers {
    ($tail:literal) => {
        concat!(
            "SELECT id AS customer_id, display_name AS name, phone_e164 AS phone, \
             note, status, version FROM commerce.customers",
            $tail
        )
    };
}

/// `create_customer`: permission `customer.manage`. The customer starts
/// `active`. A phone another customer here already holds is refused
/// `customer_phone_taken`, and the refusal is stored. The result holds the
/// customer's id only.
pub async fn create_customer(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &NewCustomer,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "create_customer",
        key,
        Fingerprint::new(1, &request.canonical()),
        correlation_id,
    );
    let creator = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Commerce>| {
            let request = request.clone();
            Box::pin(async move {
                let id = new_id();
                // ON CONFLICT, so a taken phone is a refusal, not an error
                // that would abort the transaction.
                let inserted = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO commerce.customers \
                             (id, organization_id, display_name, phone_e164, note, status, \
                              customer_informed, created_by_user_id, created_at, version) \
                             VALUES ($1, $2, $3, $4, $5, 'active', true, $6, clock_timestamp(), 1) \
                             ON CONFLICT (organization_id, phone_e164) \
                             WHERE phone_e164 IS NOT NULL DO NOTHING",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(request.name())
                        .bind(request.phone())
                        .bind(request.note())
                        .bind(creator),
                    )
                    .await?;
                if inserted == 0 {
                    return Ok(Decision::Refuse {
                        code: "customer_phone_taken",
                    });
                }
                Ok(Decision::Commit {
                    result: json!({ "customer_id": id }),
                    audit: Audit::new("create_customer", "customer", id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `update_customer`: permission `customer.manage`. The caller names the
/// version it last read; a stale one is refused `version_conflict`. A change
/// that changes nothing keeps the version. Refusals: `customer_not_found`
/// (also another organization's), `customer_erased`, `customer_phone_taken`.
///
/// Two edits racing to give different customers one phone: the loser fails
/// on the unique index and its transaction rolls back (an error, not a stored
/// refusal); its retry finds the winner's phone and is refused.
pub async fn update_customer(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    customer_id: Uuid,
    change: &CustomerChange,
) -> Result<Completed, CommandError> {
    let mut canonical = customer_id.as_bytes().to_vec();
    canonical.extend(change.canonical());
    let command = Command::new(
        "update_customer",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    )
    .target("customer", customer_id);
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Commerce>| {
            let change = change.clone();
            Box::pin(async move {
                let current: Option<Customer> = tx
                    .fetch_optional(
                        sqlx::query_as(select_customers!(" WHERE id = $1 FOR UPDATE"))
                            .bind(customer_id),
                    )
                    .await?;
                let Some(current) = current else {
                    return Ok(Decision::Refuse {
                        code: "customer_not_found",
                    });
                };
                if current.status == "erased" {
                    return Ok(Decision::Refuse {
                        code: "customer_erased",
                    });
                }
                if current.version != change.version() {
                    return Ok(Decision::Refuse {
                        code: "version_conflict",
                    });
                }
                let before = CustomerFields {
                    name: current.name.clone(),
                    phone: current.phone.clone(),
                    note: current.note.clone(),
                };
                let after = change.apply(&before);
                let audit = Audit::new("update_customer", "customer", customer_id);
                let result = json!({ "customer_id": customer_id });
                if after == before {
                    return Ok(Decision::Commit {
                        result,
                        audit,
                        events: vec![],
                    });
                }
                if after.phone != before.phone
                    && let Some(phone) = after.phone.as_deref()
                {
                    let held: Option<(Uuid,)> = tx
                        .fetch_optional(
                            sqlx::query_as(
                                "SELECT id FROM commerce.customers \
                                 WHERE phone_e164 = $1 AND id <> $2",
                            )
                            .bind(phone)
                            .bind(customer_id),
                        )
                        .await?;
                    if held.is_some() {
                        return Ok(Decision::Refuse {
                            code: "customer_phone_taken",
                        });
                    }
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE commerce.customers SET display_name = $2, phone_e164 = $3, \
                         note = $4, version = version + 1 WHERE id = $1",
                    )
                    .bind(customer_id)
                    .bind(&after.name)
                    .bind(&after.phone)
                    .bind(&after.note),
                )
                .await?;
                Ok(Decision::Commit {
                    result,
                    audit,
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `erase_customer`: permission `customer.manage`; sensitive, so a refusal is
/// audited too (R9). Blanks the name, phone and note and keeps the row, so
/// records that name it still add up; the phone is free again. Final.
/// Refusals: `customer_not_found` (also another organization's),
/// `customer_erased` (already).
pub async fn erase_customer(
    pool: &PgPool,
    signed_in: &SignedIn,
    key: IdempotencyKey,
    correlation_id: &str,
    customer_id: Uuid,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "erase_customer",
        key,
        Fingerprint::new(1, customer_id.as_bytes()),
        correlation_id,
    )
    .sensitive()
    .target("customer", customer_id);
    let eraser = signed_in.user_id();
    CommandTx::run_member(
        pool,
        signed_in,
        MANAGE,
        command,
        |tx: &mut CommandTx<Commerce>| {
            Box::pin(async move {
                let status: Option<(String,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status FROM commerce.customers WHERE id = $1 FOR UPDATE",
                        )
                        .bind(customer_id),
                    )
                    .await?;
                match status.as_ref().map(|(s,)| s.as_str()) {
                    None => {
                        return Ok(Decision::Refuse {
                            code: "customer_not_found",
                        });
                    }
                    Some("erased") => {
                        return Ok(Decision::Refuse {
                            code: "customer_erased",
                        });
                    }
                    Some(_) => {}
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE commerce.customers SET status = 'erased', display_name = $2, \
                         phone_e164 = NULL, note = NULL, erased_at = clock_timestamp(), \
                         erased_by_user_id = $3, version = version + 1 WHERE id = $1",
                    )
                    .bind(customer_id)
                    .bind(ERASED_NAME)
                    .bind(eraser),
                )
                .await?;
                Ok(Decision::Commit {
                    result: json!({ "customer_id": customer_id }),
                    audit: Audit::new("erase_customer", "customer", customer_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// One customer, or `None` when there is none in the session organization.
/// Permission `customer.read`. An erased customer is returned as its blank
/// record.
pub async fn read_customer(
    pool: &PgPool,
    signed_in: &SignedIn,
    customer_id: Uuid,
) -> Result<Option<Customer>, CommandError> {
    let mut tx = ReadTx::<Commerce>::begin_member(pool, signed_in, Some(READ)).await?;
    let customer = tx
        .fetch_optional(sqlx::query_as(select_customers!(" WHERE id = $1")).bind(customer_id))
        .await?;
    tx.finish().await?;
    Ok(customer)
}

/// One page of customers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomerPage {
    pub customers: Vec<Customer>,
    /// The last customer's id when more follow; pass it as `after` for the
    /// next page.
    pub next_cursor: Option<Uuid>,
}

/// The session organization's active customers by id, after `after`, at most
/// `limit` (the caller bounds it), narrowed by `search`: a name containing the
/// text, any case, and a phone, exactly. Erased customers are not listed.
/// Permission `customer.read`.
pub async fn list_customers(
    pool: &PgPool,
    signed_in: &SignedIn,
    after: Option<Uuid>,
    limit: u16,
    search: &CustomerSearch,
) -> Result<CustomerPage, CommandError> {
    let mut tx = ReadTx::<Commerce>::begin_member(pool, signed_in, Some(READ)).await?;
    // strpos, not LIKE, so a % or _ in a search is a character.
    let mut customers: Vec<Customer> = tx
        .fetch_all(
            sqlx::query_as(select_customers!(
                " WHERE status = 'active' AND ($1::uuid IS NULL OR id > $1) \
                   AND ($2::text IS NULL OR strpos(lower(display_name), lower($2)) > 0) \
                   AND ($3::text IS NULL OR phone_e164 = $3) \
                 ORDER BY id LIMIT $4"
            ))
            .bind(after)
            .bind(search.name_part())
            .bind(search.phone())
            .bind(i64::from(limit) + 1),
        )
        .await?;
    tx.finish().await?;
    let more = customers.len() > usize::from(limit);
    customers.truncate(usize::from(limit));
    let next_cursor = more
        .then(|| customers.last().map(|c| c.customer_id))
        .flatten();
    Ok(CustomerPage {
        customers,
        next_cursor,
    })
}
