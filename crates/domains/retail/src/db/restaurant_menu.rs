//! The Restaurant menu (04 §8.4; V33, decided 31 Dec 2026): groups, what the
//! menu says about each dish, the questions a waiter must ask, and dishes
//! taken off for today in one branch. A dish is a product: its name and price
//! are the catalogue's. Owners and Managers change the menu
//! (`catalogue.manage`), from the workspace or signed in at a till; every
//! member and every till reads it. Every command and read first checks the
//! organization runs Restaurant (POS-26). Every change is audited.
//!
//! Locks: a menu command holds the organization's menu alone to its commit;
//! adding a line or changing its answers shares it ([`share_menu`]), after
//! the order's own lock. So a line is checked against one menu, and a
//! question put on a dish a moment earlier is a refusal, not a failed commit.

use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, ReadTx,
    domain::Retail,
};
use scanpay_types::{IdempotencyKey, Product, new_id};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::organization_product::{require_product, require_product_for_read};
use super::product::{ProductEditor, ProductReader};
use crate::domain::restaurant_menu::{
    Answer, DishSettings, MAX_OPTIONS, MenuName, MenuRefusal, NewOption, check_group_position,
    check_new_options,
};

const MANAGE: &str = "catalogue.manage";
const READ: &str = "catalogue.read";

/// The most active groups and questions a menu has, so the menu is one
/// bounded read (Proposed, 05 §2).
const MOST_GROUPS: i64 = 100;
const MOST_CHOICES: i64 = 200;
/// The most dishes the menu says something about (Proposed, 05 §2).
const MOST_DISHES: i64 = 2_000;

macro_rules! group_json {
    () => {
        "json_build_object( \
           'group_id', g.id, \
           'name', g.name, \
           'position', g.position, \
           'status', g.status, \
           'version', g.version)"
    };
}

/// A dish `i`: a retired group reads as none, a retired question as not asked.
macro_rules! dish_json {
    () => {
        "json_build_object( \
           'product_id', i.product_ref, \
           'group_id', (SELECT g.id FROM retail.restaurant_menu_groups g \
                         WHERE g.organization_id = i.organization_id AND g.id = i.group_id \
                           AND g.status = 'active'), \
           'station', i.station, \
           'position', i.position, \
           'version', i.version, \
           'choice_ids', COALESCE((SELECT json_agg(c.id ORDER BY ic.position) \
                         FROM retail.restaurant_menu_item_choices ic \
                         JOIN retail.restaurant_choices c \
                           ON c.organization_id = ic.organization_id AND c.id = ic.choice_id \
                        WHERE ic.organization_id = i.organization_id \
                          AND ic.product_ref = i.product_ref AND c.status = 'active'), \
                        '[]'::json))"
    };
}

/// A question `c` with its active options.
macro_rules! choice_json {
    () => {
        "json_build_object( \
           'choice_id', c.id, \
           'name', c.name, \
           'status', c.status, \
           'version', c.version, \
           'options', COALESCE((SELECT json_agg(json_build_object( \
                           'option_id', o.id, \
                           'name', o.name, \
                           'price_change_minor', o.price_change_minor, \
                           'currency', o.currency::text, \
                           'position', o.position, \
                           'version', o.version) ORDER BY o.position, o.id) \
                         FROM retail.restaurant_choice_options o \
                        WHERE o.organization_id = c.organization_id AND o.choice_id = c.id \
                          AND o.status = 'active'), '[]'::json))"
    };
}

fn parse(text: &str) -> Result<Value, sqlx::Error> {
    serde_json::from_str(text).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}

fn refuse(code: &'static str) -> Result<Decision, sqlx::Error> {
    Ok(Decision::Refuse { code })
}

fn refused(refusal: MenuRefusal) -> CommandError {
    CommandError::Refused(refusal.code())
}

async fn shown(
    tx: &mut CommandTx<Retail>,
    query: &'static str,
    id: Uuid,
) -> Result<Value, sqlx::Error> {
    let text: String = tx.fetch_scalar(sqlx::query_scalar(query).bind(id)).await?;
    parse(&text)
}

const SHOW_GROUP: &str = concat!(
    "SELECT ",
    group_json!(),
    "::text FROM retail.restaurant_menu_groups g WHERE g.id = $1"
);
const SHOW_DISH: &str = concat!(
    "SELECT ",
    dish_json!(),
    "::text FROM retail.restaurant_menu_items i WHERE i.product_ref = $1"
);
const SHOW_CHOICE: &str = concat!(
    "SELECT ",
    choice_json!(),
    "::text FROM retail.restaurant_choices c WHERE c.id = $1"
);

fn menu_lock(tx: &CommandTx<Retail>) -> String {
    format!("restaurant_menu:{}", tx.organization_id().as_uuid())
}

/// Checks the product, then holds the menu alone to commit.
async fn begin_change(tx: &mut CommandTx<Retail>) -> Result<Option<Decision>, sqlx::Error> {
    if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
        return Ok(Some(refusal));
    }
    let name = menu_lock(tx);
    tx.execute(sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))").bind(name))
        .await?;
    Ok(None)
}

/// Keeps the menu as it is until this command commits, for an order's line.
pub(super) async fn share_menu(tx: &mut CommandTx<Retail>) -> Result<(), sqlx::Error> {
    let name = menu_lock(tx);
    tx.execute(
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))").bind(name),
    )
    .await?;
    Ok(())
}

/// Every active option of every active question a dish asks, in its order.
pub(super) async fn offered(
    tx: &mut CommandTx<Retail>,
    product: Uuid,
) -> Result<Vec<Answer>, sqlx::Error> {
    let rows: Vec<(Uuid, Uuid, String, String, i64)> = tx
        .fetch_all(
            sqlx::query_as(
                "SELECT c.id, o.id, c.name, o.name, o.price_change_minor \
                 FROM retail.restaurant_menu_item_choices ic \
                 JOIN retail.restaurant_choices c \
                   ON c.organization_id = ic.organization_id AND c.id = ic.choice_id \
                 JOIN retail.restaurant_choice_options o \
                   ON o.organization_id = c.organization_id AND o.choice_id = c.id \
                 WHERE ic.product_ref = $1 AND c.status = 'active' AND o.status = 'active' \
                 ORDER BY ic.position, o.position, o.id",
            )
            .bind(product),
        )
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(choice, option, choice_name, option_name, price_change_minor)| Answer {
                choice,
                option,
                choice_name,
                option_name,
                price_change_minor,
            },
        )
        .collect())
}

/// Whether the dish is off today in the order's branch.
pub(super) async fn is_off_today(
    tx: &mut CommandTx<Retail>,
    order: Uuid,
    product: Uuid,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_menu_absences a \
               JOIN retail.till_sessions s \
                 ON s.organization_id = a.organization_id AND s.branch_ref = a.branch_ref \
               JOIN retail.restaurant_orders o \
                 ON o.organization_id = s.organization_id AND o.till_session_id = s.id \
             WHERE o.id = $1 AND a.product_ref = $2 AND a.ended_at IS NULL \
               AND a.day = (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date)",
        )
        .bind(order)
        .bind(product),
    )
    .await
}

async fn count(tx: &mut CommandTx<Retail>, query: &'static str) -> Result<i64, sqlx::Error> {
    tx.fetch_scalar(sqlx::query_scalar(query)).await
}

/// A group's or a question's status and version, checked for a change.
fn check_live(
    row: Option<(String, i32)>,
    version: i32,
    not_found: &'static str,
    retired: &'static str,
) -> Result<(), &'static str> {
    match row {
        None => Err(not_found),
        Some((status, _)) if status == "retired" => Err(retired),
        Some((_, current)) if current != version => Err("version_conflict"),
        Some(_) => Ok(()),
    }
}

async fn group_name_taken(
    tx: &mut CommandTx<Retail>,
    name: &MenuName,
    except: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_menu_groups \
             WHERE status = 'active' AND lower(name) = lower($1) AND id IS DISTINCT FROM $2)",
        )
        .bind(name.as_str())
        .bind(except),
    )
    .await
}

/// `create_menu_group` (V33): permission `catalogue.manage`. The group goes
/// last. Refusals stored: `product_not_enabled`, `menu_group_name_taken` (an
/// active one has the name, ignoring case), `too_many_menu_groups`.
pub async fn create_menu_group(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    name: &MenuName,
) -> Result<Completed, CommandError> {
    let editor = editor.into();
    let command = Command::new(
        "create_menu_group",
        key,
        Fingerprint::new(1, name.as_str().as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let name = name.clone();
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                if group_name_taken(tx, &name, None).await? {
                    return refuse("menu_group_name_taken");
                }
                if count(
                    tx,
                    "SELECT count(*) FROM retail.restaurant_menu_groups WHERE status = 'active'",
                )
                .await?
                    >= MOST_GROUPS
                {
                    return refuse("too_many_menu_groups");
                }
                let id = new_id();
                let organization = tx.organization_id().as_uuid();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_menu_groups \
                           (id, organization_id, name, position, status, created_by_user_id, \
                            created_at, version) \
                         SELECT $1, $2, $3, LEAST(COALESCE(max(position), 0) + 1, 1000), \
                                'active', $4, clock_timestamp(), 1 \
                         FROM retail.restaurant_menu_groups WHERE status = 'active'",
                    )
                    .bind(id)
                    .bind(organization)
                    .bind(name.as_str())
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_GROUP, id).await?,
                    audit: Audit::new("create_menu_group", "restaurant_menu_group", id),
                    events: vec![],
                })
            })
        })
        .await
}

async fn lock_group(
    tx: &mut CommandTx<Retail>,
    group: Uuid,
    version: i32,
) -> Result<Result<(), &'static str>, sqlx::Error> {
    let row = tx
        .fetch_optional(
            sqlx::query_as(
                "SELECT status, version FROM retail.restaurant_menu_groups \
                 WHERE id = $1 FOR UPDATE",
            )
            .bind(group),
        )
        .await?;
    Ok(check_live(
        row,
        version,
        "menu_group_not_found",
        "menu_group_retired",
    ))
}

/// `update_menu_group` (V33): permission `catalogue.manage`; a new name, a
/// new position, or both, over the group's current `version`. Before the
/// transaction: `nothing_to_change`, `position_invalid`. Refusals stored:
/// `product_not_enabled`, `menu_group_not_found`, `menu_group_retired`,
/// `version_conflict`, `menu_group_name_taken`.
#[allow(clippy::too_many_arguments)]
pub async fn update_menu_group(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    group_id: Uuid,
    version: i32,
    name: Option<&MenuName>,
    position: Option<i32>,
) -> Result<Completed, CommandError> {
    if name.is_none() && position.is_none() {
        return Err(refused(MenuRefusal::NothingToChange));
    }
    if let Some(position) = position {
        check_group_position(position).map_err(refused)?;
    }
    let editor = editor.into();
    let canonical = format!(
        "{group_id}|{version}|{}|{}",
        position.map(|p| p.to_string()).unwrap_or_default(),
        name.map(MenuName::as_str).unwrap_or_default(),
    );
    let command = Command::new(
        "update_menu_group",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let name = name.cloned();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let name = name.clone();
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_group(tx, group_id, version).await? {
                    return refuse(code);
                }
                if let Some(name) = &name
                    && group_name_taken(tx, name, Some(group_id)).await?
                {
                    return refuse("menu_group_name_taken");
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_menu_groups \
                         SET name = COALESCE($2, name), position = COALESCE($3, position), \
                             version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(group_id)
                    .bind(name.as_ref().map(MenuName::as_str))
                    .bind(position),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_GROUP, group_id).await?,
                    audit: Audit::new("update_menu_group", "restaurant_menu_group", group_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// `retire_menu_group` (V33): permission `catalogue.manage`, over the
/// group's current `version`. Final; its dishes go under "Other" and its
/// name is free. Refusals stored: `product_not_enabled`,
/// `menu_group_not_found`, `menu_group_retired`, `version_conflict`.
pub async fn retire_menu_group(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    group_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let editor = editor.into();
    let canonical = format!("{group_id}|{version}");
    let command = Command::new(
        "retire_menu_group",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                if let Err(code) = lock_group(tx, group_id, version).await? {
                    return refuse(code);
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_menu_groups \
                         SET status = 'retired', retired_by_user_id = $2, \
                             retired_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(group_id)
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_GROUP, group_id).await?,
                    audit: Audit::new("retire_menu_group", "restaurant_menu_group", group_id),
                    events: vec![],
                })
            })
        })
        .await
}

async fn product_exists(tx: &mut CommandTx<Retail>, product: Uuid) -> Result<bool, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM retail.products WHERE id = $1)")
            .bind(product),
    )
    .await
}

/// `set_menu_dish` (V33): permission `catalogue.manage`. Replaces what the
/// menu says about a product: its group, who makes it, its position and the
/// questions it asks. What was ordered before keeps its answers. Before the
/// transaction: `position_invalid`, `too_many_choices`, `choice_repeated`.
/// Refusals stored: `product_not_enabled`, `product_not_found`,
/// `version_conflict` (0 for a product the menu says nothing of yet),
/// `menu_group_not_found` and `choice_not_found` (also a retired one),
/// `too_many_menu_dishes`.
pub async fn set_menu_dish(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    settings: &DishSettings,
) -> Result<Completed, CommandError> {
    settings.check().map_err(refused)?;
    let editor = editor.into();
    let canonical = format!(
        "{product_id}|{}|{}|{}|{}|{}",
        settings.version,
        settings.group.map(|g| g.to_string()).unwrap_or_default(),
        settings.station.as_str(),
        settings.position.map(|p| p.to_string()).unwrap_or_default(),
        settings
            .choices
            .iter()
            .map(Uuid::to_string)
            .collect::<Vec<_>>()
            .join(","),
    );
    let command = Command::new(
        "set_menu_dish",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let settings = settings.clone();
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                if !product_exists(tx, product_id).await? {
                    return refuse("product_not_found");
                }
                let current: Option<(i32,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT version FROM retail.restaurant_menu_items \
                             WHERE product_ref = $1 FOR UPDATE",
                        )
                        .bind(product_id),
                    )
                    .await?;
                if current.map_or(0, |(version,)| version) != settings.version {
                    return refuse("version_conflict");
                }
                if let Some(group) = settings.group {
                    let active: bool = tx
                        .fetch_scalar(
                            sqlx::query_scalar(
                                "SELECT EXISTS (SELECT 1 FROM retail.restaurant_menu_groups \
                                 WHERE id = $1 AND status = 'active')",
                            )
                            .bind(group),
                        )
                        .await?;
                    if !active {
                        return refuse("menu_group_not_found");
                    }
                }
                let active: i64 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT count(*) FROM retail.restaurant_choices \
                             WHERE id = ANY($1) AND status = 'active'",
                        )
                        .bind(&settings.choices),
                    )
                    .await?;
                if active != settings.choices.len() as i64 {
                    return refuse("choice_not_found");
                }
                let organization = tx.organization_id().as_uuid();
                if current.is_some() {
                    tx.execute(
                        sqlx::query(
                            "UPDATE retail.restaurant_menu_items \
                             SET group_id = $2, station = $3, position = COALESCE($4, position), \
                                 updated_by_user_id = $5, updated_at = clock_timestamp(), \
                                 version = version + 1 \
                             WHERE product_ref = $1",
                        )
                        .bind(product_id)
                        .bind(settings.group)
                        .bind(settings.station.as_str())
                        .bind(settings.position)
                        .bind(user),
                    )
                    .await?;
                    tx.execute(
                        sqlx::query(
                            "DELETE FROM retail.restaurant_menu_item_choices \
                             WHERE product_ref = $1",
                        )
                        .bind(product_id),
                    )
                    .await?;
                } else {
                    if count(tx, "SELECT count(*) FROM retail.restaurant_menu_items").await?
                        >= MOST_DISHES
                    {
                        return refuse("too_many_menu_dishes");
                    }
                    tx.execute(
                        sqlx::query(
                            "INSERT INTO retail.restaurant_menu_items \
                               (organization_id, product_ref, group_id, station, position, \
                                updated_by_user_id, updated_at, version) \
                             SELECT $1, $2, $3, $4, \
                                    COALESCE($5, LEAST(COALESCE(max(position), 0) + 1, 100000)), \
                                    $6, clock_timestamp(), 1 \
                             FROM retail.restaurant_menu_items",
                        )
                        .bind(organization)
                        .bind(product_id)
                        .bind(settings.group)
                        .bind(settings.station.as_str())
                        .bind(settings.position)
                        .bind(user),
                    )
                    .await?;
                }
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_menu_item_choices \
                           (organization_id, product_ref, choice_id, position) \
                         SELECT $1, $2, x.id, x.position::smallint \
                         FROM unnest($3::uuid[]) WITH ORDINALITY AS x(id, position)",
                    )
                    .bind(organization)
                    .bind(product_id)
                    .bind(&settings.choices),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_DISH, product_id).await?,
                    audit: Audit::new("set_menu_dish", "restaurant_menu_dish", product_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// Adds `options` to a question after the ones it has.
async fn insert_options(
    tx: &mut CommandTx<Retail>,
    choice: Uuid,
    options: &[NewOption],
    user: Uuid,
) -> Result<(), sqlx::Error> {
    let organization = tx.organization_id().as_uuid();
    let ids: Vec<Uuid> = options.iter().map(|_| new_id()).collect();
    let names: Vec<&str> = options.iter().map(|o| o.name.as_str()).collect();
    let changes: Vec<i64> = options.iter().map(|o| o.price_change_minor).collect();
    tx.execute(
        sqlx::query(
            "INSERT INTO retail.restaurant_choice_options \
               (id, organization_id, choice_id, name, price_change_minor, currency, position, \
                status, created_by_user_id, created_at, version) \
             SELECT x.id, $1, $2, x.name, x.change, 'ZMW', \
                    LEAST(x.nth + (SELECT COALESCE(max(position), 0) \
                                     FROM retail.restaurant_choice_options \
                                    WHERE choice_id = $2 AND status = 'active'), 1000)::int, \
                    'active', $6, clock_timestamp(), 1 \
             FROM unnest($3::uuid[], $4::text[], $5::bigint[]) WITH ORDINALITY \
                  AS x(id, name, change, nth)",
        )
        .bind(organization)
        .bind(choice)
        .bind(&ids)
        .bind(&names)
        .bind(&changes)
        .bind(user),
    )
    .await?;
    Ok(())
}

/// `create_choice` (V33): permission `catalogue.manage`. A question and its
/// 1 to 20 options, in order (`options_required`, `too_many_options`, before
/// the transaction). Refusals stored: `product_not_enabled`,
/// `choice_name_taken`, `option_name_taken` (two of them, ignoring case),
/// `too_many_menu_choices`.
pub async fn create_choice(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    name: &MenuName,
    options: &[NewOption],
) -> Result<Completed, CommandError> {
    check_new_options(options).map_err(refused)?;
    let editor = editor.into();
    // A name holds no control character, so a line break parts them.
    let canonical = options.iter().fold(name.as_str().to_owned(), |text, o| {
        format!("{text}\n{}|{}", o.price_change_minor, o.name.as_str())
    });
    let command = Command::new(
        "create_choice",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let name = name.clone();
            let options = options.to_vec();
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_choices \
                             WHERE status = 'active' AND lower(name) = lower($1))",
                        )
                        .bind(name.as_str()),
                    )
                    .await?;
                if taken {
                    return refuse("choice_name_taken");
                }
                // Lowered by PostgreSQL, as the index does.
                let names: Vec<&str> = options.iter().map(|o| o.name.as_str()).collect();
                let distinct: i64 = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT count(DISTINCT lower(n)) FROM unnest($1::text[]) n",
                        )
                        .bind(&names),
                    )
                    .await?;
                if distinct != options.len() as i64 {
                    return refuse("option_name_taken");
                }
                if count(
                    tx,
                    "SELECT count(*) FROM retail.restaurant_choices WHERE status = 'active'",
                )
                .await?
                    >= MOST_CHOICES
                {
                    return refuse("too_many_menu_choices");
                }
                let id = new_id();
                let organization = tx.organization_id().as_uuid();
                tx.execute(
                    sqlx::query(
                        "INSERT INTO retail.restaurant_choices \
                           (id, organization_id, name, status, created_by_user_id, created_at, \
                            version) \
                         VALUES ($1, $2, $3, 'active', $4, clock_timestamp(), 1)",
                    )
                    .bind(id)
                    .bind(organization)
                    .bind(name.as_str())
                    .bind(user),
                )
                .await?;
                insert_options(tx, id, &options, user).await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_CHOICE, id).await?,
                    audit: Audit::new("create_choice", "restaurant_choice", id),
                    events: vec![],
                })
            })
        })
        .await
}

async fn lock_choice(
    tx: &mut CommandTx<Retail>,
    choice: Uuid,
) -> Result<Option<(String, i32)>, sqlx::Error> {
    tx.fetch_optional(
        sqlx::query_as(
            "SELECT status, version FROM retail.restaurant_choices WHERE id = $1 FOR UPDATE",
        )
        .bind(choice),
    )
    .await
}

/// How many active options the question has.
async fn active_options(tx: &mut CommandTx<Retail>, choice: Uuid) -> Result<i64, sqlx::Error> {
    tx.fetch_scalar(
        sqlx::query_scalar(
            "SELECT count(*) FROM retail.restaurant_choice_options \
             WHERE choice_id = $1 AND status = 'active'",
        )
        .bind(choice),
    )
    .await
}

/// `retire_choice` (V33): permission `catalogue.manage`, over the question's
/// current `version`. Final: no dish asks it any more, and lines that
/// answered it keep their answers. Refusals stored: `product_not_enabled`,
/// `choice_not_found`, `choice_retired`, `version_conflict`.
pub async fn retire_choice(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    choice_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let editor = editor.into();
    let canonical = format!("{choice_id}|{version}");
    let command = Command::new(
        "retire_choice",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                let row = lock_choice(tx, choice_id).await?;
                if let Err(code) = check_live(row, version, "choice_not_found", "choice_retired") {
                    return refuse(code);
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_choices \
                         SET status = 'retired', retired_by_user_id = $2, \
                             retired_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(choice_id)
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_CHOICE, choice_id).await?,
                    audit: Audit::new("retire_choice", "restaurant_choice", choice_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// `add_choice_option` (V33): permission `catalogue.manage`. One more option,
/// last. An option's name and price never change: retire it and add another.
/// Refusals stored: `product_not_enabled`, `choice_not_found`,
/// `choice_retired`, `option_name_taken`, `too_many_options` (20 active).
pub async fn add_choice_option(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    choice_id: Uuid,
    option: &NewOption,
) -> Result<Completed, CommandError> {
    let editor = editor.into();
    let canonical = format!(
        "{choice_id}|{}|{}",
        option.price_change_minor,
        option.name.as_str()
    );
    let command = Command::new(
        "add_choice_option",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            let option = option.clone();
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                match lock_choice(tx, choice_id).await? {
                    None => return refuse("choice_not_found"),
                    Some((status, _)) if status == "retired" => return refuse("choice_retired"),
                    Some(_) => {}
                }
                let taken: bool = tx
                    .fetch_scalar(
                        sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM retail.restaurant_choice_options \
                             WHERE choice_id = $1 AND status = 'active' \
                               AND lower(name) = lower($2))",
                        )
                        .bind(choice_id)
                        .bind(option.name.as_str()),
                    )
                    .await?;
                if taken {
                    return refuse("option_name_taken");
                }
                if active_options(tx, choice_id).await? >= MAX_OPTIONS as i64 {
                    return refuse(MenuRefusal::TooManyOptions.code());
                }
                insert_options(tx, choice_id, std::slice::from_ref(&option), user).await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_CHOICE, choice_id).await?,
                    audit: Audit::new("add_choice_option", "restaurant_choice", choice_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// `retire_choice_option` (V33): permission `catalogue.manage`, over the
/// option's current `version`. Final; lines that chose it keep it. Refusals
/// stored: `product_not_enabled`, `choice_not_found`, `choice_retired`,
/// `option_not_found` (also another question's), `option_retired`,
/// `version_conflict`, `last_option` (retire the question instead).
pub async fn retire_choice_option(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    choice_id: Uuid,
    option_id: Uuid,
    version: i32,
) -> Result<Completed, CommandError> {
    let editor = editor.into();
    let canonical = format!("{choice_id}|{option_id}|{version}");
    let command = Command::new(
        "retire_choice_option",
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                match lock_choice(tx, choice_id).await? {
                    None => return refuse("choice_not_found"),
                    Some((status, _)) if status == "retired" => return refuse("choice_retired"),
                    Some(_) => {}
                }
                let row = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT status, version FROM retail.restaurant_choice_options \
                             WHERE id = $1 AND choice_id = $2 FOR UPDATE",
                        )
                        .bind(option_id)
                        .bind(choice_id),
                    )
                    .await?;
                if let Err(code) = check_live(row, version, "option_not_found", "option_retired") {
                    return refuse(code);
                }
                if active_options(tx, choice_id).await? <= 1 {
                    return refuse(MenuRefusal::LastOption.code());
                }
                tx.execute(
                    sqlx::query(
                        "UPDATE retail.restaurant_choice_options \
                         SET status = 'retired', retired_by_user_id = $2, \
                             retired_at = clock_timestamp(), version = version + 1 \
                         WHERE id = $1",
                    )
                    .bind(option_id)
                    .bind(user),
                )
                .await?;
                Ok(Decision::Commit {
                    result: shown(tx, SHOW_CHOICE, choice_id).await?,
                    audit: Audit::new("retire_choice_option", "restaurant_choice", choice_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// The branch a dish goes off or on in: the till's own, or for a member the
/// one named, else the default.
const BRANCH: &str = "SELECT b.id FROM shared.branch_v1 b \
     WHERE CASE WHEN $1::uuid IS NOT NULL \
                THEN b.id = (SELECT t.branch_ref FROM retail.tills t WHERE t.id = $1) \
                     AND ($2::uuid IS NULL OR b.id = $2) \
                WHEN $2 IS NOT NULL THEN b.id = $2 AND b.status = 'active' \
                ELSE b.is_default END";

/// `take_dish_off_today` (V33): permission `catalogue.manage`. The dish
/// can't be added to an order in one branch until it is put back or the day
/// ends in Lusaka; lines already ordered stay. At a till the branch is the
/// till's; a member names one, or it is the default. Refusals stored:
/// `product_not_enabled`, `branch_not_found` (at a till also any other
/// branch), `product_not_found`, `dish_already_off`.
pub async fn take_dish_off_today(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    branch_id: Option<Uuid>,
) -> Result<Completed, CommandError> {
    change_today(
        pool,
        editor.into(),
        key,
        correlation_id,
        product_id,
        branch_id,
        true,
    )
    .await
}

/// `put_dish_back` (V33): as [`take_dish_off_today`], the other way.
/// Refused `dish_not_off` if it isn't off today.
pub async fn put_dish_back(
    pool: &PgPool,
    editor: impl Into<ProductEditor<'_>>,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    branch_id: Option<Uuid>,
) -> Result<Completed, CommandError> {
    change_today(
        pool,
        editor.into(),
        key,
        correlation_id,
        product_id,
        branch_id,
        false,
    )
    .await
}

async fn change_today(
    pool: &PgPool,
    editor: ProductEditor<'_>,
    key: IdempotencyKey,
    correlation_id: &str,
    product_id: Uuid,
    branch_id: Option<Uuid>,
    off: bool,
) -> Result<Completed, CommandError> {
    let action = if off {
        "take_dish_off_today"
    } else {
        "put_dish_back"
    };
    let canonical = format!(
        "{product_id}|{}",
        branch_id.map(|b| b.to_string()).unwrap_or_default()
    );
    let command = Command::new(
        action,
        key,
        Fingerprint::new(1, canonical.as_bytes()),
        correlation_id,
    );
    let user = editor.user_id();
    let till = editor.till_id();
    editor
        .run(pool, MANAGE, command, |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = begin_change(tx).await? {
                    return Ok(refusal);
                }
                let branch: Option<(Uuid,)> = tx
                    .fetch_optional(sqlx::query_as(BRANCH).bind(till).bind(branch_id))
                    .await?;
                let Some((branch,)) = branch else {
                    return refuse("branch_not_found");
                };
                if !product_exists(tx, product_id).await? {
                    return refuse("product_not_found");
                }
                let running: Option<(Uuid,)> = tx
                    .fetch_optional(
                        sqlx::query_as(
                            "SELECT id FROM retail.restaurant_menu_absences \
                             WHERE branch_ref = $1 AND product_ref = $2 AND ended_at IS NULL \
                               AND day = (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date",
                        )
                        .bind(branch)
                        .bind(product_id),
                    )
                    .await?;
                match (off, running) {
                    (true, Some(_)) => return refuse("dish_already_off"),
                    (false, None) => return refuse("dish_not_off"),
                    (true, None) => {
                        let organization = tx.organization_id().as_uuid();
                        tx.execute(
                            sqlx::query(
                                "WITH n AS MATERIALIZED (SELECT clock_timestamp() AS at) \
                                 INSERT INTO retail.restaurant_menu_absences \
                                   (id, organization_id, branch_ref, product_ref, day, \
                                    taken_off_by_user_id, taken_off_at) \
                                 SELECT $1, $2, $3, $4, \
                                        (n.at AT TIME ZONE 'Africa/Lusaka')::date, $5, n.at \
                                 FROM n",
                            )
                            .bind(new_id())
                            .bind(organization)
                            .bind(branch)
                            .bind(product_id)
                            .bind(user),
                        )
                        .await?;
                    }
                    (false, Some((id,))) => {
                        tx.execute(
                            sqlx::query(
                                "UPDATE retail.restaurant_menu_absences \
                                 SET ended_at = clock_timestamp(), ended_by_user_id = $2 \
                                 WHERE id = $1",
                            )
                            .bind(id)
                            .bind(user),
                        )
                        .await?;
                    }
                }
                Ok(Decision::Commit {
                    result: serde_json::json!({
                        "product_id": product_id,
                        "branch_id": branch,
                        "off_today": off,
                    }),
                    audit: Audit::new(action, "restaurant_menu_dish", product_id),
                    events: vec![],
                })
            })
        })
        .await
}

/// The whole menu: active groups and questions, every dish the menu says
/// something about, and what is off today in one branch (the till's; for a
/// member the one named, else the default). A product not among `dishes` is
/// under "Other" and made in the kitchen. Permission `catalogue.read` (every
/// role). `product_not_enabled` outside Restaurant; `branch_not_found`.
pub async fn read_menu(
    pool: &PgPool,
    reader: ProductReader<'_>,
    branch_id: Option<Uuid>,
) -> Result<Value, CommandError> {
    let (mut tx, till) = match reader {
        ProductReader::Member(signed_in) => (
            ReadTx::<Retail>::begin_member(pool, signed_in, Some(READ)).await?,
            None,
        ),
        ProductReader::Terminal(cashier) => (
            ReadTx::<Retail>::begin_pos(pool, cashier, Some(READ)).await?,
            Some(cashier.till_id()),
        ),
    };
    require_product_for_read(&mut tx, Product::Restaurant).await?;
    let branch: Option<(Uuid,)> = tx
        .fetch_optional(sqlx::query_as(BRANCH).bind(till).bind(branch_id))
        .await?;
    let Some((branch,)) = branch else {
        return Err(CommandError::Refused("branch_not_found"));
    };
    let (text,): (String,) = tx
        .fetch_optional(
            sqlx::query_as(concat!(
                "SELECT json_build_object( \
                   'branch_id', $1, \
                   'groups', COALESCE((SELECT json_agg(",
                group_json!(),
                " ORDER BY g.position, lower(g.name), g.id) \
                      FROM retail.restaurant_menu_groups g WHERE g.status = 'active'), \
                      '[]'::json), \
                   'dishes', COALESCE((SELECT json_agg(",
                dish_json!(),
                " ORDER BY i.position, i.product_ref) \
                      FROM retail.restaurant_menu_items i), '[]'::json), \
                   'choices', COALESCE((SELECT json_agg(",
                choice_json!(),
                " ORDER BY lower(c.name), c.id) \
                      FROM retail.restaurant_choices c WHERE c.status = 'active'), '[]'::json), \
                   'off_today', COALESCE((SELECT json_agg(a.product_ref ORDER BY a.product_ref) \
                      FROM retail.restaurant_menu_absences a \
                      WHERE a.branch_ref = $1 AND a.ended_at IS NULL \
                        AND a.day = (clock_timestamp() AT TIME ZONE 'Africa/Lusaka')::date), \
                      '[]'::json))::text"
            ))
            .bind(branch),
        )
        .await?
        .ok_or(CommandError::Database(sqlx::Error::RowNotFound))?;
    tx.finish().await?;
    parse(&text).map_err(CommandError::Database)
}
