# Runbook: database roles (ADR-017)

Creates and maintains the PostgreSQL roles from ADR-017 option B (accepted 17 Dec 2026). The script is `ops/postgres/bootstrap.sql`:

- It needs **PostgreSQL 17** (A1).
- It is idempotent, so running it again is safe.
- It sets no passwords.

Roles are never created by migrations (A5).

| Role | Logs in | Used by |
| --- | --- | --- |
| `scanpay_migrator` | Yes | `apps/migrate` only. Its sessions act as `scanpay_owner`, so every object a migration creates is owned by `scanpay_owner` |
| `scanpay_app` | Yes | `apps/api`. No privileges of its own; each transaction runs `SET LOCAL ROLE <domain>_producer` |
| `scanpay_worker` | Yes | `apps/worker`. As the API, plus `shared_dispatcher` and `shared_job_runner` |
| `scanpay_owner`, `scanpay_ledger` | No | Own the schemas, tables and posting functions |
| `<domain>_producer`, `<domain>_contract` | No | Each domain's writer, and the owner of its contract views |
| `shared_auth`, `shared_dispatcher`, `shared_job_runner` | No | Authentication lookups (A2); the outbox and job workers (A3) |

## Local: a new compose volume

1. Copy the three `SCANPAY_DB_*_PASSWORD` lines from `.env.example` into `.env`, with your own values. Compose refuses to start until all three are set. This is deliberate: if the init script failed on an empty value, the volume would already be initialised, and the image never runs init scripts again.
2. Run `docker compose up -d`. On an empty volume, the image runs `ops/postgres/initdb/10-scanpay-roles.sh`, which creates the roles and sets the passwords.
3. Migrate as the migrator:
   ```sh
   DATABASE_URL=postgres://scanpay_migrator:<password>@127.0.0.1:5432/scanpay cargo run -p migrate
   ```
   To avoid typing the password, keep the migrator's URL in `.env` as `MIGRATOR_DATABASE_URL` (nothing reads that name; it is only for these commands) and pass it in for one run, so it never appears on screen.

   Git Bash:
   ```sh
   DATABASE_URL="$(grep '^MIGRATOR_DATABASE_URL=' .env | cut -d= -f2-)" cargo run -p migrate
   ```
   PowerShell:
   ```powershell
   $env:DATABASE_URL = ((Select-String -Path .env -Pattern '^MIGRATOR_DATABASE_URL=').Line -split '=', 2)[1]; cargo run -p migrate; Remove-Item Env:DATABASE_URL
   ```
   Plain `cargo run -p migrate` (or `--bin migrate`) reads `DATABASE_URL` from `.env`, which is the API's `scanpay_app` URL, and fails with `permission denied for schema public`. That refusal is intended: only `scanpay_migrator` may apply migrations.
4. In `.env`, set the API to connect as `scanpay_app` (`DATABASE_URL=postgres://scanpay_app:…`), and delete any `DATABASE_ALLOW_PRIVILEGED_ROLE` line: the setting was removed, and the binaries refuse to start while it is set.

## Local: a volume that already exists

The image runs its init scripts only on an empty volume.

1. Add the three passwords to `.env`, as in step 1 above.
2. Recreate the container so it picks up the new environment and mounts: `docker compose up -d --force-recreate postgres`. The data in the volume is kept.
3. Run the script by hand:
   ```sh
   docker compose exec postgres sh /docker-entrypoint-initdb.d/10-scanpay-roles.sh
   ```
   This also takes ownership of the existing `public._sqlx_migrations` table for `scanpay_owner`.
   On Windows Git Bash, prefix the command with `MSYS_NO_PATHCONV=1`; otherwise Git Bash rewrites the container path into a Windows path and the script isn't found.
4. Continue from step 3 of the previous section.

**After `bootstrap.sql` changes**, run step 3 again before migrating. On servers, rerun it as in the staging or servers section. For example, migration `20261217000010` needs the contract roles granted to `scanpay_owner` (added 17 Dec 2026), and fails without them.

Running `migrate` as the compose superuser now fails on purpose: each schema migration refuses to run unless the session's current role is `scanpay_owner`. The guard checks `current_user`. It refuses any role, a superuser included, that runs the migrations as itself. It does **not** stop a superuser who first runs `SET ROLE scanpay_owner`, because a superuser can become any role; that case is controlled by who holds superuser credentials (this runbook, servers section), not by the migrations. Tested by `adr017_migrations_refuse_to_run_as_any_role_but_scanpay_owner`.

## Local: running the tests

The database tests take `SCANPAY_TEST_ADMIN_URL` from the environment if it is set (CI sets it in the workflow), and otherwise read it from the workspace `.env` without loading the file into the environment (`scanpay_tx::testing::admin_url_from`). So locally, with the value in `.env`, plain `cargo test` works from any shell. Use a disposable or development cluster only: the tests drop and recreate their own databases.

## Staging with compose

On a host that runs the compose stack (`compose.yaml`, profile `staging`), the roles are created the same way as locally: by the init script, from the passwords in the host's `.env`.

1. In the host's `.env`, set `SCANPAY_ENV=staging`, `LOG_FORMAT=json`, `POSTGRES_*`, `AUTH_HASH_KEY`, `PIN_PEPPER` (its own `openssl rand -base64 32`; changing it later makes every PIN fail) and the three `SCANPAY_DB_*_PASSWORD` values (`.env.example` lists them). Generate each role password with `openssl rand -hex 32`: compose puts the passwords into the database URLs unencoded, so a password containing characters such as `@`, `/` or `:` breaks the URL. Make the file readable by the deploying user only (`chmod 600 .env`). It holds the superuser's password, and anyone with that password can get around the `scanpay_owner` migration guard described above.
2. Run `docker compose --profile staging up -d --build`. On an empty volume, the image runs `ops/postgres/initdb/10-scanpay-roles.sh`, which creates the roles and sets the passwords. Then `migrate` applies the migrations as `scanpay_migrator`. The API and worker start only after it succeeds, each with its own URL (A6). There is no separate migrate step.
3. **A volume that already exists** gets no init script. Run it by hand, as for a local volume (`docker compose exec postgres sh /docker-entrypoint-initdb.d/10-scanpay-roles.sh`), then `docker compose --profile staging up -d`.
4. **After `bootstrap.sql` changes**, run the script by hand as in step 3, then migrate again: `docker compose --profile staging run --rm migrate`. When you deploy a new image, `up -d` reruns `migrate` before the API and worker are replaced.

**After the volume exists, the role passwords live in PostgreSQL, not in `.env`.** Editing a `SCANPAY_DB_*_PASSWORD` value in `.env` does not change the role's password: the binary that uses it then fails to connect (28P01). To change one, follow [Rotating a password](#rotating-a-password).

## Servers without compose

1. Connect as a superuser to each Scanpay database and run the script:
   ```sh
   psql -v ON_ERROR_STOP=1 -d <database> -f ops/postgres/bootstrap.sql
   ```
2. Set each login password from the secret store, without echoing it: run `\password scanpay_app` in psql, and the same for `scanpay_worker` and `scanpay_migrator`. Store each password only in the secret store, and give each binary only its own URL (A6).
3. Run `migrate` with the migrator's URL, then start the API and the worker with their own URLs.
4. **Never** give `scanpay_migrator`, `scanpay_app` or `scanpay_worker` SUPERUSER, BYPASSRLS, CREATEROLE or CREATEDB. The binaries refuse a superuser or BYPASSRLS role in every deployment, local included.

## Rotating a password

1. Set the new password with `\password <role>` as a superuser. On a compose host: `docker compose exec postgres psql -U "<POSTGRES_USER>" -d "<POSTGRES_DB>"`, then `\password <role>`.
2. Update the secret store. On a compose host, that is the matching `SCANPAY_DB_*_PASSWORD` in `.env`.
3. Restart the binary that uses it. On a compose host, recreate its container so it reads the new value: `docker compose --profile staging up -d --force-recreate <api|worker>`. `migrate` reads the value on its next run.

Connections that are already open stay open until they close. To rotate with no downtime, add a second login role first; that isn't needed before G1.

## Checking a database

The gate tests in `crates/infra/db/tests/roles.rs` describe the expected state. They run in CI on every push. To run them locally against the compose cluster:

```sh
SCANPAY_TEST_ADMIN_URL=postgres://<superuser>:<password>@127.0.0.1:5432/<db> cargo test -p scanpay-db --test roles
```

They create the roles cluster-wide and recreate the `scanpay_roles_test` database. Run them only against a disposable or development cluster, never staging or production.
