# Secret rotation record

G0 criterion 8 (06 §5): "No secrets in repo or logs; old secrets rotated", with the evidence "scanner report + rotation record". 05 §4 adds that existing secrets are assumed exposed and are rotated during the rebuild. This file is the rotation record. It accepts nothing by itself: the security owner accepts criterion 8 on this record and the CI scanner report together (`docs/engineering/g0-evidence.md`). Status words follow `docs/engineering/verification.md`.

**Status (27 Dec 2026): inventory, consumers and procedure drafted by Claude; no rotation done yet.** Rotations are done by a person with access to the staging host. Claude has no such access and must not be given any secret values.

Facts below were read from `compose.yaml`, `ops/postgres/initdb/10-scanpay-roles.sh`, `.env.example`, `apps/*/src/config.rs` and `.github/workflows/*.yml` on 27 Dec 2026. Points marked **assumption** were not checked on the staging host and need confirming there.

## Inventory and consumers

| Secret | Stored in | Read by | When it is read |
| --- | --- | --- | --- |
| `POSTGRES_PASSWORD` (cluster superuser) | Staging `.env`; PostgreSQL (`pg_authid`) | `postgres` container: **only when the data volume is first created**. Afterwards the value in `.env` changes nothing; the live password is in the database. Also used by a person administering the cluster | Volume creation; manual administration |
| `SCANPAY_DB_APP_PASSWORD` (`scanpay_app`) | Staging `.env`; PostgreSQL | `api` container (inside `DATABASE_URL`); `postgres` container's environment (init script, first volume creation only) | API start |
| `SCANPAY_DB_WORKER_PASSWORD` (`scanpay_worker`) | As above | `worker` container (`DATABASE_URL`); `postgres` container's environment (init only) | Worker start |
| `SCANPAY_DB_MIGRATOR_PASSWORD` (`scanpay_migrator`) | As above | `migrate` container (`DATABASE_URL`); `postgres` container's environment (init only) | Each `migrate` run |
| `AUTH_HASH_KEY` | Staging `.env` | `api` container only. Not the worker or migrate | API start |
| `AFRICAS_TALKING_API_KEY` (sandbox app) | Staging `.env`; developers' local `.env`; Africa's Talking | `api` container only (sending sign-in codes) | API start |
| Staging host login (SSH keys or passwords) | Outside the repo | A person deploying or administering | — |
| Off-host backup: the `age` private key, and `SCANPAY_OFFHOST_SSH_KEY` | The private key: off the host, with its named holders (not yet created). The SSH key: on the staging host. The public key (`SCANPAY_OFFHOST_AGE_RECIPIENT`) is not a secret | `ops/backup/copy-off-host.sh` uses the public key and SSH key; the private key only decrypts, in a restore (docs/runbooks/backup-and-restore.md) | Each copy; each restore from off-host |
| `STAGING_SSH_KEY` (deploy key) and `STAGING_SSH_KNOWN_HOSTS` | GitHub `staging` environment secrets; the public half in the deploy user's `authorized_keys` on the host | `deploy.yml`, only after a reviewer approves the run (docs/runbooks/staging-deploy.md) | Each deploy |
| Cloudflare account; any API or tunnel token | Outside the repo | The TLS edge for `scanpayzambia.com`; a tunnel daemon on the host, if one is used (**assumption**: not visible from the repo) | — |
| GitHub account, personal access tokens, deploy keys | Outside the repo | A person; a `git pull` on the host if it uses a deploy key or token (**assumption**) | — |
| Live sign-in sessions from staging test runs (refresh tokens saved by `apps/loadgen` through `LOADGEN_REFRESH_TOKEN_FILE`, and any kept from the 19–20 Dec runs) | Developers' machines | Anyone holding the file | Valid up to 30 days from sign-in (05 §4) |

**Not secrets for this record:**
- CI's database passwords (`ci_admin`, `ci-app`, `ci-worker`, `ci-migrator` in `ci.yml`). They are throwaway values for a database that exists only during the CI job.
- `SCANPAY_TEST_ADMIN_URL` and the role passwords in each developer's local `.env`. They protect a local compose database only. Local `.env` is ignored by git (`.gitignore` line 3), and `git log --all -- .env` shows no commit.
- **One GitHub workflow reads secrets: `deploy.yml`**, which reads `STAGING_SSH_KEY` and `STAGING_SSH_KNOWN_HOSTS` from the `staging` environment (added 28 Dec 2026). `ci.yml` and `staging-smoke.yml` use none. Rotating the deploy key: add a new key to the host's `authorized_keys`, replace the secret, run a deploy, then remove the old key.

### Two compose behaviours that shape the procedure

1. **The `postgres` service's environment contains all three role passwords.** Editing any `SCANPAY_DB_*_PASSWORD` in `.env` changes that environment. A later plain `docker compose --profile staging up -d` then **recreates the postgres container**, which restarts the database (the data volume survives, and the init script does not run again). The procedure therefore recreates one service at a time with `--no-deps`. The postgres container is recreated deliberately at the end, at a quiet moment, so it doesn't keep the old values in its environment.
2. **`up -d api` without `--no-deps` also runs `migrate` first**, because `api` depends on it. That is harmless only if the checked-out code is the reviewed build already deployed. Use `--no-deps` for rotations.

### What rotating `AUTH_HASH_KEY` does

Read from the code on 27 Dec 2026 (`crates/domains/shared/src/domain/auth.rs`, `cashier.rs`, `device.rs`, and their `src/db/` callers). Not shown by a test:

- **Users keep their accounts.** Phone numbers are stored in plain form in `shared.user_identifiers` and looked up by value.
- **Access and refresh tokens keep working.** They are stored as unkeyed SHA-256 hashes.
- **Existing cashier sessions keep working.** A cashier token is looked up by the unkeyed SHA-256 of the token presented.
- **OTP codes issued before the change stop working** (they last 5 minutes). The user asks for a new code.
- **Device enrollment codes issued before the change stop working** (they last 10 minutes). The administrator issues a new one.
- **Per-phone OTP limits start again.** They count challenges by the keyed phone hash, so a phone can get up to five more codes in the hour of the change.
- **A retried request that straddles the change gets an unusable result.** A same-key retry of starting a cashier session or issuing an enrollment code rebuilds the token or code from the stored id with the *new* key. It then doesn't match the stored hash. The cashier starts a new session, or the administrator issues a new code.

## Rotation procedure

Order matters. Accounts that give access to the host come first: rotating application secrets while a leaked host or GitHub credential still works would change nothing. Within the host, rotate from the least to the most disruptive. Run each command on the staging host from the compose directory.

**0. Before starting**
- Pick a quiet time and tell anyone testing on staging.
- Note the running image tag (`docker compose --profile staging ps`) and the commit checked out. A rotation must not deploy new code.
- Take a database dump to a place off the host. No backups exist yet (a G0 gap). A rotation doesn't touch data, but step 6 restarts PostgreSQL.
- Run the `Staging smoke` workflow once, to have a passing baseline.

**1. GitHub.** Review the account's sessions, SSH keys, personal access tokens and the repository's deploy keys. Revoke what isn't needed and replace what is. Confirm two-factor sign-in is on.

**2. Cloudflare.** Review account members and API tokens. Roll any token in use and update wherever it is used (a tunnel daemon on the host, for example). Confirm two-factor sign-in is on.

**3. Host login.** Add a new SSH key, sign in with it, then remove the old keys from `authorized_keys`. Change any password login, or disable password login. Check `~/.ssh/authorized_keys` for keys nobody can name.

**4. Database role passwords**, one role at a time, in this order:
1. `scanpay_migrator`. Nothing runs as it between deploys.
   - In PostgreSQL: `docker compose exec postgres psql -U "<POSTGRES_USER>" -d "<POSTGRES_DB>"`, then `\password scanpay_migrator`.
   - Put the new value in `SCANPAY_DB_MIGRATOR_PASSWORD` in `.env`.
   - Check: `docker compose --profile staging run --rm migrate` reports nothing pending. It must be run from the deployed commit only.
2. `scanpay_worker`.
   - `\password scanpay_worker`; update `.env`.
   - `docker compose --profile staging up -d --no-deps --force-recreate worker`
   - Check: the worker's log shows it connected and the outbox dispatcher running, with no `28P01`.
3. `scanpay_app`.
   - `\password scanpay_app`; update `.env`.
   - `docker compose --profile staging up -d --no-deps --force-recreate api`
   - Check: `/health` answers, and a signed-in request succeeds.

   Connections already open keep working until they close (`docs/runbooks/database-roles.md`). Each binary fails to start (`28P01`) if `.env` and PostgreSQL disagree, so a mismatch shows at once.

**5. `AUTH_HASH_KEY`.** Generate a new value with `openssl rand -base64 32`, put it in `.env`, then `docker compose --profile staging up -d --no-deps --force-recreate api`. Effects are listed above. Check: a sign-in by SMS works end to end.

**6. `POSTGRES_PASSWORD` and the postgres container.**
- `\password <POSTGRES_USER>` in psql; update `POSTGRES_PASSWORD` in `.env`.
- Then, at the quiet moment, `docker compose --profile staging up -d --no-deps --force-recreate postgres`. This restarts the database with the current values in its environment. The API and worker reconnect, or are restarted with `--no-deps --force-recreate api worker` if they don't.
- **Assumption to confirm first:** `docker compose exec postgres psql -U <POSTGRES_USER>` connects over the container's local socket without a password (the postgres image's default `trust` for local connections). If it doesn't, have the current password ready before changing it.

**7. Africa's Talking.** In the dashboard, generate a new API key for the sandbox app. Put it in staging `.env`, then `up -d --no-deps --force-recreate api`, and update developers' local `.env`. Check that a sign-in code arrives. **Assumption:** generating a new key invalidates the old one at once. If the dashboard keeps both, revoke the old one.

**8. Test sessions.** Delete local refresh-token files from performance and staging runs. End any session still needed by reusing its spent refresh token, which ends the whole sign-in (as the 19 Dec runs did). Or let them expire, recording the date they will.

**9. After.**
- Run the `Staging smoke` workflow.
- Prove one old database password is dead: a connection with it is refused with `28P01`.
- Check `docker compose --profile staging ps` shows the same image tag as step 0.
- Fill in the table below. Record dates and how each was checked, never values.

## Access the person rotating needs

- SSH to the staging host as a user who can run `docker compose` in the deploy directory (the `docker` group, or sudo).
- Read and write access to the staging `.env`.
- The current PostgreSQL superuser name. Its password too, unless the assumption in step 6 holds.
- Admin access to the Africa's Talking account, the Cloudflare account and the GitHub organization `ScanAid`.

Claude needs no access for this. If Claude is to help check results, paste command output with any secret removed: `docker compose ps`, worker and API log lines, and the smoke report.

## Rotations

One row per secret. "Checked by" is what proved the new value is live and the old one dead.

| Date | Step | Secret | Done by | Checked by |
| --- | --- | --- | --- | --- |
| | 1 | GitHub sessions, tokens, deploy keys | | |
| | 2 | Cloudflare tokens | | |
| | 3 | Host login | | |
| | 4.1 | `SCANPAY_DB_MIGRATOR_PASSWORD` | | `migrate` reports nothing pending |
| | 4.2 | `SCANPAY_DB_WORKER_PASSWORD` | | Worker log: dispatcher connected |
| | 4.3 | `SCANPAY_DB_APP_PASSWORD` | | `/health`; a signed-in request |
| | 5 | `AUTH_HASH_KEY` | | A sign-in by SMS |
| | 6 | `POSTGRES_PASSWORD`; postgres container recreated | | Old password refused `28P01` |
| | 7 | `AFRICAS_TALKING_API_KEY` | | A code arrives; old key revoked |
| | 8 | Test-run sessions | | Files deleted; sessions ended or expiry date recorded |
| | 9 | — | | Smoke workflow run linked here |

## Still needed for criterion 8

1. The rotations above, done and recorded.
2. The first CI scanner report: the `gitleaks-report` artifact from a GitHub run of `security: secrets`, filed or linked here. The step that keeps it is prepared but not confirmed by a CI run.
3. A secret store. Staging reads `.env`, while 05 §4 asks for a managed secret store. That is a separate G0 checklist item, but values moved by hand into a store later should be rotated again then.
4. The security owner's acceptance.
