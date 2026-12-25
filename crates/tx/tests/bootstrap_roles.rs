//! The role script is cluster-wide, so two runs at once used to fail with
//! "tuple concurrently updated" (a second test run, in another process, while
//! the first was setting up). `bootstrap_roles` queues them. Needs
//! `SCANPAY_TEST_ADMIN_URL` (see `scanpay_tx::testing`).

use scanpay_tx::testing::{admin_options, bootstrap_roles};
use sqlx::{AssertSqlSafe, Connection, Executor, PgConnection};
use tokio::task::JoinSet;

const DATABASE: &str = "scanpay_bootstrap_roles_test";
const RUNS: usize = 12;

#[tokio::test(flavor = "current_thread")]
async fn runs_of_the_role_script_at_the_same_time_all_succeed() {
    let admin = admin_options();
    let mut conn = PgConnection::connect_with(&admin).await.unwrap();
    // The name is a constant above, never input.
    conn.execute(sqlx::raw_sql(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS {DATABASE} WITH (FORCE)"
    ))))
    .await
    .unwrap();
    conn.execute(sqlx::raw_sql(AssertSqlSafe(format!(
        "CREATE DATABASE {DATABASE}"
    ))))
    .await
    .unwrap();
    conn.close().await.unwrap();

    let mut runs = JoinSet::new();
    for _ in 0..RUNS {
        let admin = admin.clone();
        runs.spawn(async move {
            let mut target = PgConnection::connect_with(&admin.clone().database(DATABASE))
                .await
                .unwrap();
            let outcome = bootstrap_roles(&admin, &mut target).await;
            target.close().await.unwrap();
            outcome
        });
    }
    while let Some(done) = runs.join_next().await {
        done.unwrap().unwrap();
    }
}
