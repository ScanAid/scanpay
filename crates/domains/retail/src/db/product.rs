//! The product catalogue (04 §8.4; POS-10): `create_product`,
//! `update_product` and the paged list, for a member or a till terminal.

use scanpay_tx::{
    Audit, Cashier, Command, CommandError, CommandTx, Completed, Decision, Fingerprint,
    HandlerFuture, Outcome, ReadTx, SignedIn, domain::Retail,
};
use scanpay_types::{Currency, IdempotencyKey, new_id};
use serde::Serialize;
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use super::stock::{STOCK_BRANCH, one_branch, stock_branch};
use crate::domain::product::{NewProduct, ProductChange, ProductFields, ProductFilter};
use crate::domain::product_import::{BadRow, ImportRow, ProductFile};

/// DEC-31: Owner and Manager create and edit products and prices.
const MANAGE: &str = "catalogue.manage";
/// DEC-31: every role reads products.
pub(super) const READ: &str = "catalogue.read";

/// One product, as the API returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Product {
    pub product_id: Uuid,
    pub name: String,
    pub unit_price_minor: i64,
    pub currency: String,
    pub sku: Option<String>,
    pub barcode: Option<String>,
    pub active: bool,
    pub version: i32,
    /// How many are on hand in the reader's branch (a till's own, or the
    /// business's only one), or `None` when stock isn't tracked there (POS-13)
    /// or a member's business has several branches: those levels have their
    /// own read, [`super::list_stock_levels`], and this field goes once the
    /// apps use it (decided by Mwapsam 1 Jan 2027). Below zero when more were
    /// sold than were counted.
    pub stock_on_hand: Option<i64>,
}

/// Products as [`Product`] reads them, with the stock of branch `$1`; the
/// caller adds the rest, from `$2`.
macro_rules! select_products {
    ($rest:literal) => {
        concat!(
            "SELECT p.id AS product_id, p.name, p.unit_price_minor, p.currency, p.sku, p.barcode, \
                    p.active, p.version, \
                    (SELECT l.on_hand FROM retail.stock_levels l \
                     WHERE l.organization_id = p.organization_id AND l.product_id = p.id \
                       AND l.branch_ref = $1 AND l.tracked) AS stock_on_hand \
             FROM retail.products p ",
            $rest
        )
    };
}

/// The session organization's product with the stock of `branch`, or `None`.
pub(super) async fn read_product(
    tx: &mut CommandTx<Retail>,
    product_id: Uuid,
    branch: Option<Uuid>,
) -> Result<Option<Product>, sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(select_products!("WHERE p.id = $2"))
            .bind(branch)
            .bind(product_id),
    )
    .await
}

impl Product {
    fn fields(&self) -> ProductFields {
        ProductFields {
            name: self.name.clone(),
            unit_price_minor: self.unit_price_minor,
            sku: self.sku.clone(),
            barcode: self.barcode.clone(),
            active: self.active,
        }
    }
}

/// Who changes the catalogue or a product's opening stock: a member, with
/// their own token bound to the organization, or whoever signed in at a till
/// (a Manager's PIN there is enough: decided 27 Dec 2026, slice 2e). The
/// permission is checked the same way for both; at a till the audit record
/// names the member, the cashier session and the device.
#[derive(Debug, Clone, Copy)]
pub enum ProductEditor<'a> {
    Member(&'a SignedIn),
    Terminal(&'a Cashier),
}

impl<'a> From<&'a SignedIn> for ProductEditor<'a> {
    fn from(signed_in: &'a SignedIn) -> Self {
        Self::Member(signed_in)
    }
}

impl<'a> From<&'a Cashier> for ProductEditor<'a> {
    fn from(cashier: &'a Cashier) -> Self {
        Self::Terminal(cashier)
    }
}

impl ProductEditor<'_> {
    pub(super) fn user_id(self) -> Uuid {
        match self {
            Self::Member(signed_in) => signed_in.user_id(),
            Self::Terminal(cashier) => cashier.user_id(),
        }
    }

    /// The till someone is signed in at, for what a till decides.
    pub(super) fn till_id(self) -> Option<Uuid> {
        match self {
            Self::Member(_) => None,
            Self::Terminal(cashier) => Some(cashier.till_id()),
        }
    }

    pub(super) async fn run<F>(
        self,
        pool: &PgPool,
        permission: &'static str,
        command: Command,
        handler: F,
    ) -> Result<Completed, CommandError>
    where
        F: for<'t> FnMut(&'t mut CommandTx<Retail>) -> HandlerFuture<'t> + Send,
    {
        match self {
            Self::Member(signed_in) => {
                CommandTx::run_member(pool, signed_in, permission, command, handler).await
            }
            Self::Terminal(cashier) => {
                CommandTx::run_pos(pool, cashier, permission, command, handler).await
            }
        }
    }
}

/// `create_product` (04 §8.4; POS-10): permission `catalogue.manage`. The
/// product starts active at version 1. A SKU or barcode another product of
/// the organization holds, active or not, is refused (`sku_taken`,
/// `barcode_taken`), and the refusal is stored. No event: nothing consumes
/// one yet.
pub async fn create_product(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    request: &NewProduct,
) -> Result<Completed, CommandError> {
    let command = Command::new(
        "create_product",
        key,
        Fingerprint::new(1, &request.canonical()),
        correlation_id,
    );
    let editor = editor.into();
    let creator = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let request = request.clone();
            Box::pin(async move {
                let id = new_id();
                // ON CONFLICT, so a taken SKU or barcode is a refusal, not an
                // error that would abort the transaction. A concurrent create
                // waits on the unique index; at READ COMMITTED the check
                // below then sees the winner's row.
                let inserted = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO retail.products \
                             (id, organization_id, name, active, unit_price_minor, currency, sku, \
                              barcode, created_by_user_id, created_at, updated_at, version) \
                             VALUES ($1, $2, $3, true, $4, $5, $6, $7, $8, clock_timestamp(), \
                                     clock_timestamp(), 1) \
                             ON CONFLICT DO NOTHING",
                        )
                        .bind(id)
                        .bind(tx.organization_id().as_uuid())
                        .bind(request.name())
                        .bind(request.unit_price_minor())
                        .bind(request.currency().as_str())
                        .bind(request.sku())
                        .bind(request.barcode())
                        .bind(creator),
                    )
                    .await?;
                if inserted == 0 {
                    let code = if sku_held(tx, request.sku(), None).await? {
                        "sku_taken"
                    } else {
                        "barcode_taken"
                    };
                    return Ok(Decision::Refuse { code });
                }
                let product = Product {
                    product_id: id,
                    name: request.name().to_owned(),
                    unit_price_minor: request.unit_price_minor(),
                    currency: request.currency().as_str().to_owned(),
                    sku: request.sku().map(str::to_owned),
                    barcode: request.barcode().map(str::to_owned),
                    active: true,
                    version: 1,
                    stock_on_hand: None,
                };
                Ok(Decision::Commit {
                    result: json!(product),
                    audit: Audit::new("create_product", "product", id),
                    events: vec![],
                })
            })
        })
        .await
}

/// What an import came to.
#[derive(Debug)]
pub enum Imported {
    /// The command's outcome. Nothing else was added with it.
    Done(Completed),
    /// Nothing was added: every bad row of the file, by row.
    BadRows(Vec<BadRow>),
    /// Nothing was added: this key was refused for rows the shop had, and it
    /// has none of them any more. The refusal stays with the key, so the file
    /// needs a new one.
    KeyRefused,
}

/// The stored refusal of an import whose products the shop already has.
const TAKEN: &str = "import_rows_taken";

/// `import_products` (slice 2e; POS-10; Mwapsam, 2 Jan 2027): permission
/// `catalogue.manage`. Adds every product of a file in one transaction, or
/// none: one bad row stops the file, and every bad row is named, both what the
/// file shows alone and what the shop already has (`sku_taken`,
/// `barcode_taken`, and `name_taken` for a row with neither code, which
/// nothing else would tell from one added before). So sending a file again
/// adds nothing twice, whatever its key; with the same key and file the stored
/// answer is returned. One audit record names the import; the file is never
/// kept (D-13).
pub async fn import_products(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    file: ProductFile,
) -> Result<Imported, CommandError> {
    let editor = editor.into();
    let ProductFile { rows, mut bad } = file;
    if bad.is_empty() {
        let done = add_products(pool, editor, key, correlation_id, &rows).await?;
        if !matches!(&done.outcome, Outcome::Refused(code) if code == TAKEN) {
            return Ok(Imported::Done(done));
        }
    }
    bad.extend(taken(pool, editor, &rows).await?);
    if bad.is_empty() {
        return Ok(Imported::KeyRefused);
    }
    bad.sort_unstable();
    Ok(Imported::BadRows(bad))
}

/// The columns of `rows`, one array each, as `unnest` takes them.
struct Columns {
    names: Vec<String>,
    prices: Vec<i64>,
    skus: Vec<Option<String>>,
    barcodes: Vec<Option<String>>,
}

impl Columns {
    fn of(rows: &[ImportRow]) -> Self {
        let products = || rows.iter().map(|row| &row.product);
        Self {
            names: products().map(|p| p.name().to_owned()).collect(),
            prices: products().map(NewProduct::unit_price_minor).collect(),
            skus: products().map(|p| p.sku().map(str::to_owned)).collect(),
            barcodes: products().map(|p| p.barcode().map(str::to_owned)).collect(),
        }
    }
}

async fn add_products(
    pool: &PgPool,
    editor: ProductEditor<'_>,
    key: IdempotencyKey,
    correlation_id: &str,
    rows: &[ImportRow],
) -> Result<Completed, CommandError> {
    let mut canonical = Vec::new();
    for row in rows {
        canonical.extend(row.product.canonical());
        canonical.push(b'\n');
    }
    let command = Command::new(
        "import_products",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    let creator = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let columns = Columns::of(rows);
            Box::pin(async move {
                let org = tx.organization_id().as_uuid();
                // Imports of one shop take turns, so two can't both find a name
                // free; the unique indexes settle SKUs and barcodes.
                tx.execute(
                    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                        .bind(format!("import_products:{org}")),
                )
                .await?;
                let name_held: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.products p \
                             JOIN unnest($1::text[], $2::text[], $3::text[]) \
                                  AS f (name, sku, barcode) \
                               ON lower(p.name) = lower(f.name) \
                             WHERE f.sku IS NULL AND f.barcode IS NULL)",
                        )
                        .bind(&columns.names)
                        .bind(&columns.skus)
                        .bind(&columns.barcodes),
                    )
                    .await?;
                if name_held {
                    return Ok(Decision::Refuse { code: TAKEN });
                }
                let ids: Vec<Uuid> = columns.names.iter().map(|_| new_id()).collect();
                let inserted = tx
                    .execute(
                        sqlx::query(
                            "INSERT INTO retail.products \
                             (id, organization_id, name, active, unit_price_minor, currency, sku, \
                              barcode, created_by_user_id, created_at, updated_at, version) \
                             SELECT f.id, $1, f.name, true, f.price, $2, f.sku, f.barcode, $3, \
                                    t.now, t.now, 1 \
                             FROM unnest($4::uuid[], $5::text[], $6::bigint[], $7::text[], \
                                         $8::text[]) AS f (id, name, price, sku, barcode), \
                                  (SELECT clock_timestamp() AS now) t \
                             ON CONFLICT DO NOTHING",
                        )
                        .bind(org)
                        .bind(Currency::Zmw.as_str())
                        .bind(creator)
                        .bind(&ids)
                        .bind(&columns.names)
                        .bind(&columns.prices)
                        .bind(&columns.skus)
                        .bind(&columns.barcodes),
                    )
                    .await?;
                if inserted != ids.len() as u64 {
                    // Rolled back whole, with the refusal stored.
                    return Ok(Decision::Refuse { code: TAKEN });
                }
                let import = new_id();
                Ok(Decision::Commit {
                    result: json!({ "import_id": import, "products_added": inserted }),
                    audit: Audit::new("import_products", "product_import", import),
                    events: vec![],
                })
            })
        })
        .await
}

/// Which of `rows` the shop already has, and by what.
async fn taken(
    pool: &PgPool,
    editor: ProductEditor<'_>,
    rows: &[ImportRow],
) -> Result<Vec<BadRow>, CommandError> {
    let mut tx = match editor {
        ProductEditor::Member(member) => {
            ReadTx::<Retail>::begin_member(pool, member, Some(MANAGE)).await?
        }
        ProductEditor::Terminal(cashier) => {
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(MANAGE)).await?
        }
    };
    let columns = Columns::of(rows);
    let held: Vec<(i64, bool, bool)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT * FROM ( \
                   SELECT f.n, \
                     EXISTS (SELECT 1 FROM retail.products p WHERE p.sku = f.sku) AS sku, \
                     EXISTS (SELECT 1 FROM retail.products p WHERE p.barcode = f.barcode) \
                       AS barcode \
                   FROM unnest($1::text[], $2::text[]) WITH ORDINALITY AS f (sku, barcode, n)) h \
                 WHERE h.sku OR h.barcode",
            )
            .bind(&columns.skus)
            .bind(&columns.barcodes),
        )
        .await?;
    let names: Vec<(i64,)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT DISTINCT f.n \
                 FROM unnest($1::text[], $2::text[], $3::text[]) WITH ORDINALITY \
                      AS f (name, sku, barcode, n) \
                 JOIN retail.products p ON lower(p.name) = lower(f.name) \
                 WHERE f.sku IS NULL AND f.barcode IS NULL",
            )
            .bind(&columns.names)
            .bind(&columns.skus)
            .bind(&columns.barcodes),
        )
        .await?;
    tx.finish().await?;
    let at = |n: i64| usize::try_from(n - 1).ok().and_then(|i| rows.get(i));
    let coded = held
        .into_iter()
        .map(|(n, sku, _)| (n, if sku { "sku_taken" } else { "barcode_taken" }));
    let named = names.into_iter().map(|(n,)| (n, "name_taken"));
    Ok(coded
        .chain(named)
        .filter_map(|(n, code)| at(n).map(|row| BadRow { row: row.row, code }))
        .collect())
}

/// Whether a product of the session organization other than `except` holds
/// `sku`.
async fn sku_held(
    tx: &mut CommandTx<Retail>,
    sku: Option<&str>,
    except: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let Some(sku) = sku else { return Ok(false) };
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.products \
             WHERE sku = $1 AND id IS DISTINCT FROM $2)",
        )
        .bind(sku)
        .bind(except),
    )
    .await
}

/// Whether a product of the session organization other than `except` holds
/// `barcode`.
async fn barcode_held(
    tx: &mut CommandTx<Retail>,
    barcode: Option<&str>,
    except: Uuid,
) -> Result<bool, sqlx::Error> {
    let Some(barcode) = barcode else {
        return Ok(false);
    };
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.products WHERE barcode = $1 AND id <> $2)",
        )
        .bind(barcode)
        .bind(except),
    )
    .await
}

/// `update_product` (04 §8.4; POS-10): permission `catalogue.manage`.
/// Refused `product_not_found` (also another organization's product),
/// `version_conflict` when the product changed since the caller read it,
/// and `sku_taken` or `barcode_taken`; every refusal is stored. A change
/// that changes nothing succeeds and keeps the version. A price change is
/// kept in `product_price_changes`, with who made it. Sales snapshot the
/// name and price, so an update never changes a recorded sale.
///
/// Two updates racing to give different products one SKU or barcode: the
/// loser fails on the unique index and its whole transaction rolls back
/// (an error, not a stored refusal); its retry finds the winner's value and
/// is refused.
pub async fn update_product(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    change: &ProductChange,
) -> Result<Completed, CommandError> {
    let mut canonical = product_id.as_bytes().to_vec();
    canonical.extend(change.canonical());
    let command = Command::new(
        "update_product",
        key,
        Fingerprint::new(1, &canonical),
        correlation_id,
    );
    let editor = editor.into();
    let changer = editor.user_id();
    let till = editor.till_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let change = change.clone();
            Box::pin(async move {
                let branch = stock_branch(tx, till, None).await?.ok();
                let current: Option<Product> = tx
                    .fetch_optional(
                        sqlx::query_as(select_products!("WHERE p.id = $2 FOR UPDATE OF p"))
                            .bind(branch)
                            .bind(product_id),
                    )
                    .await?;
                let Some(current) = current else {
                    return Ok(Decision::Refuse {
                        code: "product_not_found",
                    });
                };
                if current.version != change.version() {
                    return Ok(Decision::Refuse {
                        code: "version_conflict",
                    });
                }
                let before = current.fields();
                let after = change.apply(&before);
                let audit = Audit::new("update_product", "product", product_id);
                if after == before {
                    return Ok(Decision::Commit {
                        result: json!(current),
                        audit,
                        events: vec![],
                    });
                }
                if after.sku != before.sku
                    && sku_held(tx, after.sku.as_deref(), Some(product_id)).await?
                {
                    return Ok(Decision::Refuse { code: "sku_taken" });
                }
                if after.barcode != before.barcode
                    && barcode_held(tx, after.barcode.as_deref(), product_id).await?
                {
                    return Ok(Decision::Refuse {
                        code: "barcode_taken",
                    });
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.products SET name = $2, unit_price_minor = $3, sku = $4, \
                         barcode = $5, active = $6, updated_at = clock_timestamp(), \
                         version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(product_id)
                    .bind(&after.name)
                    .bind(after.unit_price_minor)
                    .bind(&after.sku)
                    .bind(&after.barcode)
                    .bind(after.active),
                )
                .await?;
                if after.unit_price_minor != before.unit_price_minor {
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.product_price_changes \
                             (id, organization_id, product_id, old_price_minor, new_price_minor, \
                              currency, changed_by_user_id, changed_at) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, clock_timestamp())",
                        )
                        .bind(new_id())
                        .bind(tx.organization_id().as_uuid())
                        .bind(product_id)
                        .bind(before.unit_price_minor)
                        .bind(after.unit_price_minor)
                        .bind(&current.currency)
                        .bind(changer),
                    )
                    .await?;
                }
                let updated = Product {
                    name: after.name,
                    unit_price_minor: after.unit_price_minor,
                    sku: after.sku,
                    barcode: after.barcode,
                    active: after.active,
                    version: current.version + 1,
                    ..current
                };
                Ok(Decision::Commit {
                    result: json!(updated),
                    audit,
                    events: vec![],
                })
            })
        })
        .await
}

/// Who reads the catalogue: a member, with their own token bound to the
/// organization, or a till terminal, with its cashier token (02 §6.2: the
/// terminal caches the catalogue to build sales).
#[derive(Debug, Clone, Copy)]
pub enum ProductReader<'a> {
    Member(&'a SignedIn),
    Terminal(&'a Cashier),
}

impl ProductReader<'_> {
    /// The till read from, if it is one.
    pub(super) fn till_id(self) -> Option<Uuid> {
        match self {
            Self::Member(_) => None,
            Self::Terminal(cashier) => Some(cashier.till_id()),
        }
    }
}

/// One page of the catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProductPage {
    pub products: Vec<Product>,
    /// The last product's id when more follow; pass it as `after` for the
    /// next page.
    pub next_cursor: Option<Uuid>,
    /// Send the first page's back as `changed_since` to read only what
    /// changed after it.
    pub as_of: String,
}

/// The time a reader may next ask for changes since: before the list is read,
/// by twice the 5 s a command's transaction may last (`transaction_timeout`,
/// scanpay-tx). A change is stamped before it commits, so without that a
/// change being saved during this read would be missed by every later one.
pub(super) const AS_OF: &str = "SELECT to_char((clock_timestamp() - interval '10 seconds') \
                     AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

/// The session organization's products by id, after `after`, at most
/// `limit` (the caller bounds it), narrowed by `filter` (POS-10, POS-13).
/// Stock never makes a product changed (decided 27 Dec 2026): every sale
/// would. Stock levels get their own read.
/// Permission `catalogue.read` (every role).
pub async fn list_products(
    pool: &PgPool,
    reader: ProductReader<'_>,
    after: Option<Uuid>,
    limit: u16,
    filter: &ProductFilter,
) -> Result<ProductPage, CommandError> {
    let mut tx = match reader {
        ProductReader::Member(signed_in) => {
            ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?
        }
        ProductReader::Terminal(cashier) => {
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(READ)).await?
        }
    };
    let as_of = tx.fetch_scalar(sqlx::query_scalar(AS_OF)).await?;
    let branches = tx
        .fetch_all(
            sqlx::query_as(STOCK_BRANCH)
                .bind(reader.till_id())
                .bind(None::<Uuid>),
        )
        .await?;
    let branch = one_branch(branches).ok();
    // strpos and starts_with, not LIKE, so a % or _ in a search is a character.
    let mut products: Vec<Product> = tx
        .fetch_all(
            sqlx::query_as(select_products!(
                "WHERE ($2::uuid IS NULL OR p.id > $2) AND (NOT $3 OR p.active) \
                   AND ($5::text IS NULL OR p.barcode = $5) \
                   AND ($6::text IS NULL OR strpos(lower(p.name), lower($6)) > 0 \
                        OR strpos(p.sku, upper($6)) > 0 OR starts_with(p.barcode, $6)) \
                   AND ($7::text IS NULL OR p.updated_at >= $7::timestamptz) \
                 ORDER BY p.id LIMIT $4"
            ))
            .bind(branch)
            .bind(after)
            .bind(filter.active_only())
            .bind(i64::from(limit) + 1)
            .bind(filter.barcode())
            .bind(filter.search())
            .bind(filter.changed_since()),
        )
        .await?;
    tx.finish().await?;
    let more = products.len() > usize::from(limit);
    products.truncate(usize::from(limit));
    let next_cursor = more
        .then(|| products.last().map(|p| p.product_id))
        .flatten();
    Ok(ProductPage {
        products,
        next_cursor,
        as_of,
    })
}
