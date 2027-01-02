//! Shares of a Restaurant bill (04 §8.4; V32, M2, decided by Mwapsam 31 Dec
//! 2026): one bill, several payments. Any cashier at the bill's till makes a
//! share (what one person pays: some dishes, an equal part, or all that is
//! owed) or releases it; only the till session's opener records its payment,
//! once and whole. Each payment has its own receipt number and tax part. The
//! last one pays the bill, which carries that payment's number,
//! closes the order and takes its products out of stock.
//!
//! Both that number and the 10 minutes a share is held were decided by
//! Mwapsam on 1 Jan 2027. One that has run out can still
//! be paid until another share, a void or a payment of the whole bill needs
//! what it holds; that command releases it. Nothing here starts a payment:
//! staff record what was paid outside Scanpay (V25), so splitting needs
//! `POS_RECORDED_TENDERS`. A guest holds their own from their phone
//! (M3, `restaurant_guest.rs`).
//!
//! Lock order (TX-6): as for a bill (`restaurant_bill.rs`). The bill's lock
//! covers its shares, so they are always locked bill first.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint,
    domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, Money, Product, new_id};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::require_product;
use super::receipt_shop::issue_receipt_number;
use super::restaurant_bill::{
    CREATE, LockedBill, complete_bill, insert_tender, live_shares, lock_bill, parse, refuse,
    share_json, shown,
};
use super::sale::canonical_tender;
use crate::domain::restaurant_bill::{BillRefusal, BillStatus};
use crate::domain::restaurant_bill_share::{
    HOLD_MINUTES, ShareItem, ShareRequest, check_room, check_seats, one_part, settle_share,
};
use crate::domain::sale::{TenderIntent, TenderKind};

/// The share beside its bill as they stand.
async fn answer(tx: &mut CommandTx<Retail>, bill: Uuid, share: Uuid) -> Result<Value, sqlx::Error> {
    let text: String = tx
        .fetch_scalar(
            sqlx::query_scalar(concat!(
                "SELECT ",
                share_json!(),
                "::text FROM retail.restaurant_bill_shares s WHERE s.id = $1"
            ))
            .bind(share),
        )
        .await?;
    Ok(json!({ "share": parse(&text)?, "bill": shown(tx, bill).await? }))
}

/// The equal split a share belongs to: what was owed when it was made,
/// between how many, and its first share (none: this one begins it).
#[derive(Clone, Copy)]
struct EqualSplit {
    of: Money,
    people: i16,
    first: Option<Uuid>,
}

/// What a new share is: its kind, amount, equal split and dishes (line, unit,
/// amount).
struct NewShare {
    kind: &'static str,
    amount: Money,
    equal: Option<EqualSplit>,
    items: Vec<(i16, i32, i64)>,
}

/// What each named unit still has to pay, or why it can't be taken.
async fn price_items(
    tx: &mut CommandTx<Retail>,
    bill: Uuid,
    items: &[ShareItem],
    currency: Currency,
) -> Result<Result<NewShare, BillRefusal>, sqlx::Error> {
    let lines: Vec<i16> = items.iter().map(|i| i.line_no).collect();
    let units: Vec<i32> = items.iter().map(|i| i.unit_no).collect();
    let found: Vec<(Option<i64>, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT l.unit_price_minor, t.taken \
                 FROM unnest($2::smallint[], $3::integer[]) \
                      WITH ORDINALITY AS w (line_no, unit_no, place) \
                 LEFT JOIN retail.restaurant_bill_lines l \
                   ON l.bill_id = $1 AND l.line_no = w.line_no AND w.unit_no <= l.quantity \
                 CROSS JOIN LATERAL (SELECT COALESCE(sum(i.amount_minor), 0)::bigint AS taken \
                   FROM retail.restaurant_bill_share_items i \
                   JOIN retail.restaurant_bill_shares s \
                     ON s.organization_id = i.organization_id AND s.id = i.share_id \
                   WHERE i.bill_id = $1 AND i.line_no = w.line_no AND i.unit_no = w.unit_no \
                     AND s.state <> 'released') t \
                 ORDER BY w.place",
            )
            .bind(bill)
            .bind(&lines)
            .bind(&units),
        )
        .await?;
    let mut priced = Vec::with_capacity(items.len());
    let mut amount = Money::new(0, currency);
    for (item, (price, taken)) in items.iter().zip(found) {
        let Some(price) = price else {
            return Ok(Err(BillRefusal::ItemNotFound));
        };
        if taken >= price {
            return Ok(Err(BillRefusal::ItemTaken));
        }
        let price = Money::new(price, currency);
        let left = Money::new(price.amount_minor() - taken, currency);
        let part = match one_part(price, item.shared_by, left) {
            Ok(part) => part,
            Err(refusal) => return Ok(Err(refusal)),
        };
        amount = match amount.checked_add(part) {
            Ok(amount) => amount,
            Err(e) => return Ok(Err(e.into())),
        };
        priced.push((item.line_no, item.unit_no, part.amount_minor()));
    }
    Ok(Ok(NewShare {
        kind: "items",
        amount,
        equal: None,
        items: priced,
    }))
}

/// Works out the share asked for from what the bill owes (`owed`, more than
/// nothing) and how many live shares it has.
async fn work_out(
    tx: &mut CommandTx<Retail>,
    bill: Uuid,
    what: &ShareRequest,
    owed: Money,
    live: i64,
) -> Result<Result<NewShare, BillRefusal>, sqlx::Error> {
    let currency = owed.currency();
    let split = match what {
        ShareRequest::All => {
            return Ok(Ok(NewShare {
                kind: "all",
                amount: owed,
                equal: None,
                items: vec![],
            }));
        }
        ShareRequest::Items(items) => {
            let closed: bool = tx
                .fetch_scalar(
                    sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM retail.restaurant_bill_shares \
                         WHERE bill_id = $1 AND kind = 'equal' AND state = 'paid')",
                    )
                    .bind(bill),
                )
                .await?;
            if closed {
                return Ok(Err(BillRefusal::SplitByItemsClosed));
            }
            return price_items(tx, bill, items, currency).await;
        }
        ShareRequest::Equal(people) => {
            if let Err(refusal) = check_seats(*people, live) {
                return Ok(Err(refusal));
            }
            EqualSplit {
                of: owed,
                people: *people,
                first: None,
            }
        }
        ShareRequest::Join(share) => {
            let found: Option<(i64, i16, Uuid, i64, i64)> = tx
                .fetch_optional(
                    sqlx::query_as(
                        "SELECT j.equal_of_minor, j.equal_count, j.equal_first_share_id, \
                                g.given, g.seated \
                         FROM retail.restaurant_bill_shares j \
                         CROSS JOIN LATERAL ( \
                           SELECT COALESCE(sum(s.amount_minor), 0)::bigint AS given, \
                                  count(*) AS seated \
                           FROM retail.restaurant_bill_shares s \
                           WHERE s.bill_id = j.bill_id AND s.state <> 'released' \
                             AND s.equal_first_share_id = j.equal_first_share_id) g \
                         WHERE j.id = $1 AND j.bill_id = $2 AND j.kind = 'equal'",
                    )
                    .bind(share)
                    .bind(bill),
                )
                .await?;
            let Some((of, people, first, given, seated)) = found else {
                return Ok(Err(BillRefusal::ShareNotFound));
            };
            // Another share was released since: this split no longer covers
            // the bill, or everyone it was made for has a share already.
            if owed.amount_minor() > of - given || seated >= i64::from(people) {
                return Ok(Err(BillRefusal::SplitChanged));
            }
            EqualSplit {
                of: Money::new(of, currency),
                people,
                first: Some(first),
            }
        }
    };
    Ok(
        one_part(split.of, split.people, owed).map(|amount| NewShare {
            kind: "equal",
            amount,
            equal: Some(split),
            items: vec![],
        }),
    )
}

/// Whether payments other than cash for the whole bill are taken: when the
/// deployment says so (`POS_RECORDED_TENDERS`), and always on a bill that
/// already has one, or turning the setting off would leave it unfinishable.
pub(super) fn takes_split_payments(split_enabled: bool, bill: &LockedBill) -> bool {
    split_enabled || bill.tenders > 0
}

/// `make_bill_share` (V32, M2): permission `sale.create`, by any cashier at
/// the bill's till. Holds what one person pays; the server works out the
/// amount. First releases the bill's holds that have run out. Refused before
/// the transaction: `share_people_invalid`, `share_items_invalid`. Stored:
/// `product_not_enabled`, `bill_not_found` (also another till's or another
/// organization's), `bill_not_open`, `session_closed`,
/// `tender_kind_disabled` (with `split_enabled` off, unless the bill already
/// has a payment: no part could be paid),
/// `bill_already_split`, `bill_has_tender` (a payment without a share),
/// `nothing_to_share`, `split_by_items_closed`, `item_not_found`,
/// `item_taken`, `share_not_found` (the split to join), `split_changed`,
/// `split_too_small`, `amount_exceeds_remaining`, `too_many_shares`. Audited.
pub async fn make_bill_share(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    bill_id: Uuid,
    what: ShareRequest,
    split_enabled: bool,
) -> Result<Completed, CommandError> {
    what.check()
        .map_err(|refusal| CommandError::Refused(refusal.code()))?;
    let canonical = format!("{bill_id}|{}", what.canonical());
    let command = Command::new(
        "make_bill_share",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let what = what.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let maker = ShareMaker::Staff { user };
                let share_id =
                    match make_share(tx, till, bill_id, maker, &what, split_enabled).await? {
                        Ok(share_id) => share_id,
                        Err(code) => return refuse(code),
                    };
                Ok(Decision::Commit {
                    result: answer(tx, bill_id, share_id).await?,
                    audit: Audit::new("make_bill_share", "restaurant_bill_share", share_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// Who makes a share: staff, or a guest's phone (V32, M3).
#[derive(Clone, Copy)]
pub(super) enum ShareMaker {
    Staff { user: Uuid },
    Guest { phone: Uuid },
}

/// Locks a bill of `till`, works out the share asked for and holds it, as
/// [`make_bill_share`] says. A guest's phone holds one at a time
/// (`share_already_held`), so no one guest can take the whole bill.
pub(super) async fn make_share(
    tx: &mut CommandTx<Retail>,
    till: Uuid,
    bill_id: Uuid,
    maker: ShareMaker,
    what: &ShareRequest,
    split_enabled: bool,
) -> Result<Result<Uuid, &'static str>, sqlx::Error> {
    let Some(bill) = lock_bill(tx, till, bill_id).await? else {
        return Ok(Err("bill_not_found"));
    };
    if let Some(code) = not_payable(&bill) {
        return Ok(Err(code));
    }
    if !takes_split_payments(split_enabled, &bill) {
        return Ok(Err(BillRefusal::RecordedTendersDisabled.code()));
    }
    if bill.split_id.is_some() {
        return Ok(Err(BillRefusal::BillAlreadySplit.code()));
    }
    let live = live_shares(tx, bill_id).await?;
    if let ShareMaker::Guest { phone } = maker {
        let holds: bool = tx
            .fetch_scalar(
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM retail.restaurant_bill_shares \
                     WHERE bill_id = $1 AND guest_phone_id = $2 AND state = 'held')",
                )
                .bind(bill_id)
                .bind(phone),
            )
            .await?;
        if holds {
            return Ok(Err("share_already_held"));
        }
    }
    // Payments and shares never mix, so without a share every payment is of
    // the bill itself.
    if live == 0 && bill.tenders > 0 {
        return Ok(Err(BillRefusal::BillHasTender.code()));
    }
    let taken: i64 = tx
        .fetch_scalar(
            sqlx::query_scalar(
                "SELECT COALESCE(sum(amount_minor), 0)::bigint \
                 FROM retail.restaurant_bill_shares \
                 WHERE bill_id = $1 AND state <> 'released'",
            )
            .bind(bill_id),
        )
        .await?;
    let currency = bill.total.currency();
    let owed = Money::new(bill.total.amount_minor() - taken, currency);
    if owed.amount_minor() <= 0 {
        return Ok(Err(BillRefusal::NothingToShare.code()));
    }
    let share = match work_out(tx, bill_id, what, owed, live).await? {
        Ok(share) => share,
        Err(refusal) => return Ok(Err(refusal.code())),
    };
    if let Err(refusal) = check_room(share.amount, owed, live) {
        return Ok(Err(refusal.code()));
    }
    let share_id = new_id();
    insert_share(tx, bill_id, share_id, &share, maker).await?;
    Ok(Ok(share_id))
}

/// Why no share of this bill is made or paid now, if so.
fn not_payable(bill: &LockedBill) -> Option<&'static str> {
    if bill.status != BillStatus::Open {
        Some(BillRefusal::BillNotOpen.code())
    } else if !bill.session_open {
        Some("session_closed")
    } else {
        None
    }
}

async fn insert_share(
    tx: &mut CommandTx<Retail>,
    bill: Uuid,
    id: Uuid,
    share: &NewShare,
    maker: ShareMaker,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let (user, phone) = match maker {
        ShareMaker::Staff { user } => (Some(user), None),
        ShareMaker::Guest { phone } => (None, Some(phone)),
    };
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_bill_shares \
               (id, organization_id, bill_id, kind, currency, amount_minor, equal_of_minor, \
                equal_count, state, held_until, created_by_user_id, created_at, version, \
                equal_first_share_id, guest_phone_id) \
             SELECT $1, $2, $3, $4, $5, $6, $7, $8, 'held', \
                    at.now + make_interval(mins => $9), $10, at.now, 1, $11, $12 \
             FROM (SELECT clock_timestamp() AS now OFFSET 0) at",
        )
        .bind(id)
        .bind(organization)
        .bind(bill)
        .bind(share.kind)
        .bind(share.amount.currency().as_str())
        .bind(share.amount.amount_minor())
        .bind(share.equal.map(|split| split.of.amount_minor()))
        .bind(share.equal.map(|split| split.people))
        .bind(HOLD_MINUTES)
        .bind(user)
        .bind(share.equal.map(|split| split.first.unwrap_or(id)))
        .bind(phone),
    )
    .await?;
    if share.items.is_empty() {
        return Ok(());
    }
    let lines: Vec<i16> = share.items.iter().map(|i| i.0).collect();
    let units: Vec<i32> = share.items.iter().map(|i| i.1).collect();
    let amounts: Vec<i64> = share.items.iter().map(|i| i.2).collect();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_bill_share_items \
               (organization_id, bill_id, share_id, line_no, unit_no, amount_minor) \
             SELECT $1, $2, $3, w.line_no, w.unit_no, w.amount \
             FROM unnest($4::smallint[], $5::integer[], $6::bigint[]) \
                  AS w (line_no, unit_no, amount)",
        )
        .bind(organization)
        .bind(bill)
        .bind(id)
        .bind(&lines)
        .bind(&units)
        .bind(&amounts),
    )
    .await?;
    Ok(())
}

/// A share's state and amount, if it is this bill's. Read under the bill's
/// lock, so neither can change.
async fn share_of(
    tx: &mut CommandTx<Retail>,
    bill: Uuid,
    share: Uuid,
) -> Result<Option<(String, i64)>, sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT state, amount_minor FROM retail.restaurant_bill_shares \
             WHERE id = $1 AND bill_id = $2",
        )
        .bind(share)
        .bind(bill),
    )
    .await
}

/// `release_bill_share` (V32, M2): permission `sale.create`, by any cashier
/// at the bill's till. Gives up a held share, so what it held is owed again;
/// final. Refusals stored: `product_not_enabled`, `bill_not_found` (also
/// another till's or another organization's), `bill_not_open`,
/// `share_not_found`, `share_not_held` (paid or already released). Audited.
pub async fn release_bill_share(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    bill_id: Uuid,
    share_id: Uuid,
) -> Result<Completed, CommandError> {
    let canonical = format!("{bill_id}|{share_id}");
    let command = Command::new(
        "release_bill_share",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let till = cashier.till_id();
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let Some(bill) = lock_bill(tx, till, bill_id).await? else {
                    return refuse("bill_not_found");
                };
                if bill.status != BillStatus::Open {
                    return refuse(BillRefusal::BillNotOpen.code());
                }
                match share_of(tx, bill_id, share_id).await? {
                    None => return refuse(BillRefusal::ShareNotFound.code()),
                    Some((state, _)) if state != "held" => {
                        return refuse(BillRefusal::ShareNotHeld.code());
                    }
                    Some(_) => {}
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_bill_shares \
                         SET state = 'released', released_at = clock_timestamp(), \
                             version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(share_id),
                )
                .await?;
                Ok(Decision::Commit {
                    result: answer(tx, bill_id, share_id).await?,
                    audit: Audit::new("release_bill_share", "restaurant_bill_share", share_id),
                    events: vec![],
                })
            })
        },
    )
    .await
}

/// `pay_bill_share` (V32, M2; V25): permission `sale.create`, only by the
/// till session's opener (`not_permitted`). Records the one payment of a held
/// share, exactly its amount (`total_mismatch`), by card or mobile money
/// unless the share is the whole bill (`split_tender_not_allowed`), and gives
/// it its own receipt number from the till's series. Its tax is the tax on
/// all paid so far less what earlier shares took, so the parts add up to the
/// bill's. The payment that covers the bill pays it under the same number,
/// closes the order, takes its products out of stock and publishes
/// `restaurant_bill.completed`. Also refused, stored: `product_not_enabled`,
/// `bill_not_found` (also another till's or another organization's),
/// `bill_not_open`, `session_closed`, `share_not_found`, `share_not_held`,
/// `tender_kind_disabled`, and for cash `underpaid` and `change_mismatch`.
/// Audited as `pay_bill_share`, or, for a recorded payment,
/// `record_external_share_tender`.
#[allow(clippy::too_many_arguments)]
pub async fn pay_bill_share(
    pool: &PgPool,
    cashier: &Cashier,
    key: IdempotencyKey,
    correlation_id: &str,
    bill_id: Uuid,
    share_id: Uuid,
    intent: TenderIntent,
    split_enabled: bool,
) -> Result<Completed, CommandError> {
    let canonical = format!("{bill_id}|{}", canonical_tender(share_id, &intent));
    let recorded = matches!(intent.kind, TenderKind::Recorded { .. });
    let action = if recorded {
        "record_external_share_tender"
    } else {
        "pay_bill_share"
    };
    let mut command = Command::new(
        "pay_bill_share",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    if recorded {
        command = command
            .sensitive()
            .target("restaurant_bill_share", share_id);
    }
    let (till, user) = (cashier.till_id(), cashier.user_id());
    CommandTx::run_pos(
        pool,
        cashier,
        CREATE,
        command,
        |tx: &mut CommandTx<Retail>| {
            let intent = intent.clone();
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                    return Ok(refusal);
                }
                let Some(bill) = lock_bill(tx, till, bill_id).await? else {
                    return refuse("bill_not_found");
                };
                // One person answers for the till at cash-up.
                if bill.session_opener != user {
                    return refuse("not_permitted");
                }
                if let Some(code) = not_payable(&bill) {
                    return refuse(code);
                }
                let amount = match share_of(tx, bill_id, share_id).await? {
                    None => return refuse(BillRefusal::ShareNotFound.code()),
                    Some((state, _)) if state != "held" => {
                        return refuse(BillRefusal::ShareNotHeld.code());
                    }
                    Some((_, amount)) => Money::new(amount, bill.total.currency()),
                };
                let takes_split = takes_split_payments(split_enabled, &bill);
                let settlement = match settle_share(bill.total, amount, intent.clone(), takes_split)
                {
                    Ok(settlement) => settlement,
                    Err(refusal) => return refuse(refusal.code()),
                };
                insert_tender(
                    tx,
                    bill_id,
                    &bill,
                    &intent,
                    settlement,
                    Some(share_id),
                    user,
                )
                .await?;
                let number = issue_receipt_number(tx, till).await?;
                // Every payment of a bill with shares is a share's, so
                // `applied` is what earlier shares paid.
                let paid_before = bill.applied.amount_minor();
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_bill_shares s \
                         SET state = 'paid', paid_at = clock_timestamp(), \
                             receipt_number = $2, version = s.version + 1, \
                             tax_minor = retail.restaurant_tax_part($3 + s.amount_minor, \
                                                                    b.tax_rate_bp) \
                                         - retail.restaurant_tax_part($3, b.tax_rate_bp) \
                         FROM retail.restaurant_bills b \
                         WHERE s.id = $1 AND b.organization_id = s.organization_id \
                           AND b.id = s.bill_id",
                    )
                    .bind(share_id)
                    .bind(&number)
                    .bind(paid_before),
                )
                .await?;
                let mut events = vec![];
                if paid_before + amount.amount_minor() == bill.total.amount_minor() {
                    events.push(complete_bill(tx, bill_id, &bill, &number, user).await?);
                }
                Ok(Decision::Commit {
                    result: answer(tx, bill_id, share_id).await?,
                    audit: Audit::new(action, "restaurant_bill_share", share_id),
                    events,
                })
            })
        },
    )
    .await
}
