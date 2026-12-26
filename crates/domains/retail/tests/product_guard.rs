//! POS-26 (V1 amended 17 Dec 2026): every command of a product's module
//! checks, on the server, that the organization runs that product, and
//! refuses `product_not_enabled` otherwise. The product comes from
//! `organization_product_v1`, never from the request, and a missing setting
//! refuses (fail closed). Against real PostgreSQL with the real roles.
//!
//! Needs `SCANPAY_TEST_ADMIN_URL`. Uses `scanpay_retail_product_guard_test`.

use scanpay_retail::db::require_product;
use scanpay_tx::{
    Audit, Command, CommandError, CommandTx, Completed, Decision, Fingerprint, SignedIn,
    domain::Retail, testing,
};
use scanpay_types::{OrganizationId, Product};
use serde_json::json;
use uuid::Uuid;

mod common;
use common::{key, options, pool, refused, signed_in, succeeded, user};

/// A command that only asks whether the organization runs `wanted`, as a
/// Restaurant, Fuel or Transit command will before doing anything else.
async fn ask(
    org: OrganizationId,
    owner: &SignedIn,
    wanted: Product,
) -> Result<Completed, CommandError> {
    let _ = org;
    let command = Command::new("probe_product", key(), Fingerprint::new(1, b"probe"), "req");
    CommandTx::run_member(
        &pool().await,
        owner,
        "tax.read",
        command,
        move |tx: &mut CommandTx<Retail>| {
            Box::pin(async move {
                if let Some(refusal) = require_product(tx, wanted).await? {
                    return Ok(refusal);
                }
                Ok(Decision::Commit {
                    result: json!({ "product": wanted.as_str() }),
                    audit: Audit::new("probe_product", "organization", Uuid::nil()),
                    events: vec![],
                })
            })
        },
    )
    .await
}

async fn running(n: u32, product: Option<Product>) -> (OrganizationId, SignedIn) {
    let options = options().await;
    let owner = user(n).await;
    let org = testing::seed_organization(&options, owner.user_id, "active").await;
    match product {
        Some(product) => testing::seed_product(&options, org, product).await,
        None => testing::clear_product(&options, org).await,
    }
    let signed_in = signed_in(&pool().await, &owner, org).await;
    (org, signed_in)
}

#[tokio::test]
async fn pos_26_a_command_passes_when_the_organization_runs_its_product() {
    for (n, product) in [
        (1, Product::Retail),
        (2, Product::Restaurant),
        (3, Product::Fuel),
        (4, Product::Transit),
    ] {
        let (org, owner) = running(n, Some(product)).await;
        let result = succeeded(ask(org, &owner, product).await);
        assert_eq!(result["product"], product.as_str());
    }
}

#[tokio::test]
async fn pos_26_a_command_of_another_product_is_refused_product_not_enabled() {
    let (org, owner) = running(5, Some(Product::Retail)).await;
    for wanted in [Product::Restaurant, Product::Fuel, Product::Transit] {
        assert_eq!(
            refused(ask(org, &owner, wanted).await),
            "product_not_enabled",
            "{wanted:?}"
        );
    }
    let (org, owner) = running(6, Some(Product::Restaurant)).await;
    for wanted in [Product::Retail, Product::Fuel, Product::Transit] {
        assert_eq!(
            refused(ask(org, &owner, wanted).await),
            "product_not_enabled",
            "{wanted:?}"
        );
    }
}

#[tokio::test]
async fn pos_26_an_organization_with_no_setting_is_refused() {
    let (org, owner) = running(7, None).await;
    assert_eq!(
        refused(ask(org, &owner, Product::Restaurant).await),
        "product_not_enabled"
    );
    assert_eq!(
        refused(ask(org, &owner, Product::Retail).await),
        "product_not_enabled"
    );
}

#[tokio::test]
async fn pos_26_another_organizations_product_is_never_seen() {
    // A restaurant next door does not make this retail shop one.
    let (_, _restaurant) = running(8, Some(Product::Restaurant)).await;
    let (org, shop) = running(9, Some(Product::Retail)).await;
    assert_eq!(
        refused(ask(org, &shop, Product::Restaurant).await),
        "product_not_enabled"
    );
}

#[tokio::test]
async fn pos_26_a_refusal_is_stored_so_a_retry_gets_the_same_answer() {
    let (org, owner) = running(10, Some(Product::Retail)).await;
    let command = || Command::new("probe_product", key(), Fingerprint::new(1, b"probe"), "req");
    let same_key = command();
    let run = |command: Command| {
        let owner = owner.clone();
        async move {
            CommandTx::run_member(
                &pool().await,
                &owner,
                "tax.read",
                command,
                move |tx: &mut CommandTx<Retail>| {
                    Box::pin(async move {
                        if let Some(refusal) = require_product(tx, Product::Restaurant).await? {
                            return Ok(refusal);
                        }
                        unreachable!("a retail organization never passes");
                    })
                },
            )
            .await
        }
    };
    let _ = org;
    let first = run(same_key.clone()).await.unwrap();
    let again = run(same_key).await.unwrap();
    assert_eq!(first.outcome, again.outcome);
    assert!(again.replayed);
}
