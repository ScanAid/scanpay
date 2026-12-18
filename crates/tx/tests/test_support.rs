//! How the database tests find `SCANPAY_TEST_ADMIN_URL`: the environment
//! first (CI), then the workspace `.env` (local runs from any shell).

use std::path::PathBuf;

use scanpay_tx::testing::admin_url_from;

fn dotenv(name: &str, contents: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("scanpay-tx-{name}-{}.env", std::process::id()));
    std::fs::write(&path, contents).unwrap();
    path
}

#[test]
fn the_environment_wins_over_the_file() {
    let path = dotenv("wins", "SCANPAY_TEST_ADMIN_URL=postgres://file@h/db\n");
    let url = admin_url_from(Some("postgres://env@h/db".into()), &path);
    assert_eq!(url.as_deref(), Some("postgres://env@h/db"));
}

#[test]
fn without_the_environment_the_file_is_read() {
    let path = dotenv(
        "file",
        "# a comment\nDATABASE_URL=postgres://app@h/db\nSCANPAY_TEST_ADMIN_URL=postgres://file@h/db\n",
    );
    let url = admin_url_from(None, &path);
    assert_eq!(url.as_deref(), Some("postgres://file@h/db"));
}

#[test]
fn neither_gives_none() {
    let path = dotenv("none", "DATABASE_URL=postgres://app@h/db\n");
    assert_eq!(admin_url_from(None, &path), None);
    assert_eq!(admin_url_from(None, &path.with_extension("missing")), None);
}

/// The role script is cluster-wide, so preparing two databases at once (two
/// test files in one binary) must not run it concurrently: PostgreSQL then
/// fails one with "tuple concurrently updated".
#[tokio::test]
async fn two_databases_can_be_prepared_at_once() {
    for _ in 0..3 {
        tokio::join!(
            scanpay_tx::testing::database("scanpay_tx_support_a_test"),
            scanpay_tx::testing::database("scanpay_tx_support_b_test"),
        );
    }
}
