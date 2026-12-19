# db

Database startup shared by every binary: opening the pool, refusing a role that bypasses row-level security (always, local development included), and checking or applying the migrations embedded from `migrations/`.

The API and worker also call `check_runtime_role`, which refuses a login role that owns, or is a member of a role that owns, any schema or table (ADR-017): for example the migrator's credentials given to the API by mistake. `migrate` does not call it, because the migrator acts as `scanpay_owner`. The check runs once at startup and guards against configuration mistakes; the database's privileges are what enforce the role layout while the binaries run.

Only `apps/migrate` applies migrations. The API and worker check that every embedded migration is applied, succeeded and unchanged, and refuse to start otherwise.

Like the other infra crates, it holds no business rules and owns no domain tables.

`build.rs` rebuilds the crate when `migrations/` changes, so the binaries never embed a stale set. `tests/roles.rs` holds ADR-017's gate tests against real PostgreSQL; they need `SCANPAY_TEST_ADMIN_URL` (see `docs/runbooks/database-roles.md`).
