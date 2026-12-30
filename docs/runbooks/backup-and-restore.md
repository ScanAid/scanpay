# Backup and restore

**Status: partly built, not on staging and not rehearsed (28 Dec 2026).**

- WAL archiving, the base-backup script and the scratch restore are built, with a CI test that hasn't run yet (*What is built*). They aren't set up on staging.
- On staging, the only backup today is the dump `ops/deploy/staging.sh` takes before each deploy. It stays on the host. There is no off-host copy.
- This runbook says what to set up, how to restore, and how to drill it.
- Its first drill record is G1 criterion 5's evidence (06 §4) and test T15's (06 §5). Until that record exists, follow the steps as rules; they are not proven.

Hosting is Infratel Zambia (ADR-008). PostgreSQL is self-managed by Scanpay (ADR-013), so backups, WAL archiving and restores are Scanpay's job.

## Open decisions this runbook depends on

Each item has a safe default and a recommendation. None of them is decided here.

| Decision | Owner (06 §6) | Default until decided | Recommended |
| --- | --- | --- | --- |
| **RPO and RTO**: how much data may be lost, and how long a restore may take | Engineering + operations | No target. Each drill measures and records both | Propose figures after the first drill, from what it measured |
| **Off-host destination**: where copies go and who holds the encryption key | Engineering + operations; depends on Infratel's DR site (06 §2) | Copies stay on the host, which does not count as a backup for G1. `copy-off-host.sh` refuses until a destination and key are configured | Infratel's DR site once its written confirmation names it. The private key is held off the host by two named people, so losing one person doesn't lose the backups |
| **PITR tool for production** | Engineering lead | PostgreSQL's own `archive_command` and `pg_basebackup` (below), staging only | Decide before production: pgBackRest or WAL-G (checksums, retention, encryption, remote storage), or confirm the built-in tools |
| **Retention**: how long dumps, base backups and WAL are kept | Product + security (05 §4, data catalogue) | Nothing is deleted | Decide with V24's legal basis, because backups hold erased customer records until they expire |
| **What "restore a merchant's data" means for G1** | Product owner | The drill restores the whole database to a point in time and proves one drill organization's records are exact | Accept the default. Rows are never copied back into a live database for one organization (see *One organization's data*) |

## What must be backed up

- **The PostgreSQL cluster.** All ten schemas, `public._sqlx_migrations`, the roles and their grants. Roles belong to the cluster, not the database: a physical backup includes them; a `pg_dump` does not.
- **Nothing else holds business state.** D-13 is Open with no persistent uploads, and exports are streamed. The outbox and job queue are tables in the cluster.
- **Not in a database backup:**
  - The host's `.env`. It is held by whoever administers secrets (`docs/engineering/secret-rotation-record.md`).
  - The deployed commit. It is in the deploy record.
  - A restore needs both. Never put `.env` in a backup.

## Rules for every backup and restore

1. **Backups hold personal data and credential hashes.** That means customers' names and phones, users' phones, and hashed PINs and sessions.
   - Encrypt every copy before it leaves the host.
   - Store copies only where the off-host decision allows.
   - Never attach a backup to a ticket, chat, CI artifact or GitHub.
2. **A restore over the live database needs Mwapsam's approval each time.** Restoring to a scratch copy for a drill needs no approval, but its record is still written.
3. **A scratch copy never gets credentials.**
   - No `AFRICAS_TALKING_*`, `AUTH_HASH_KEY` or `PIN_PEPPER` from the live `.env`.
   - Its ports stay on loopback, and it never joins the live compose network.
   - A worker is never started against it. The worker makes no outside calls today (`apps/worker` has no HTTP or SMS client), but Phase 5 will change that.
4. **A restore loses everything after its recovery point.**
   - That includes sales, sign-ins, approvals and audit records.
   - SMS sent after that point can't be unsent.
   - Devices that synced after that point hold sales the server no longer has. The offline sales themselves are replayed by their device ids.
5. **Erasures after the recovery point are undone by the restore (V24).** Before a restore over live data, if the damaged database can still be read, list them:
   ```sql
   SELECT organization_id, id, erased_at FROM commerce.customers WHERE status = 'erased' AND erased_at > '<recovery point>';
   ```
   After the restore, erase those records again through the API. If the damaged database can't be read, record that some erasures may have been lost.
6. **Nothing is edited after a restore (R3).** Corrections are new records, made through commands.
7. **Record every restore and drill** in `docs/engineering/restore-<drill|incident>-<date>.md` with:
   - who did it, and who approved it;
   - the backup used and the recovery target;
   - the times measured;
   - each check's result;
   - anything that differed from this runbook.

   Never record codes, tokens, phone numbers or names.

## What is built (28 Dec 2026, not yet on staging)

- **`compose.yaml`**: the `postgres` service can archive WAL. It is off unless `SCANPAY_WAL_ARCHIVE_MODE=on`, so local development is unchanged.
  - The archive is `/wal-archive` and base backups go to `/base-backups`. Each is a named volume unless `.env` names a host directory (`SCANPAY_WAL_ARCHIVE_DIR`, `SCANPAY_BASE_BACKUP_DIR`).
  - The service hands both to the image's `postgres` user before it starts.
  - `archive_command` is `test ! -f /wal-archive/%f && cp %p /wal-archive/%f`, the PostgreSQL manual's example. It doesn't fsync and doesn't compress. That is acceptable for staging and is why the production tool is Open.
  - `archive_timeout` defaults to 300 s (`SCANPAY_WAL_ARCHIVE_TIMEOUT`). While the database is writing, the archive is never more than 5 minutes behind (the RPO before the off-host copy). The cost is up to one 16 MB segment each time.
- **`ops/backup/base-backup.sh`** takes one base backup (`pg_basebackup`, tar, gzip, WAL streamed in) into `/base-backups/base-<UTC time>`. It refuses when archiving is off. It also fails when the archiver's last attempt failed, so cron reports it. A failed backup leaves only a `.partial` directory.
- **`ops/backup/restore-scratch.sh`** does Restore A and its checks.
- **CI's `container` job** is meant to prove both on every pull request, with archiving on. It hasn't run yet: the first pull request is its first run. It writes a marker row before a target time and another after it, restores to that time, and expects only the first. It also expects the restored schema version to be the newest migration and the restore checks to pass.
- **`ops/backup/copy-off-host.sh`** copies everything off the host, each file once. That is every WAL file, every finished base backup and every pre-deploy dump.
  - **Encryption:** each file is encrypted on the host with [`age`](https://age-encryption.org) to a public key, so the private key never sits on the host.
  - **Sending:** `rsync` sends the files to an SSH destination or a local path, under `wal/`, `base/<backup>/` and `dumps/`.
  - **Nothing is lost or overwritten.** The script never deletes or overwrites anything at the destination. A file counts as copied only after `rsync` has delivered it (`~/scanpay-backups/offhost/copied.txt`).
  - **It refuses** when no destination is configured.
  - **The method is Proposed.** `age` and `rsync` are recommendations, not decisions.
  - **CI test:** encrypted copies arrive and decrypt to the originals, and a second run copies nothing. This hasn't run yet either.
- **`ops/deploy/staging.sh`** runs `migrate` with `--no-deps` and refuses when PostgreSQL isn't running, so a deploy never recreates PostgreSQL by accident.

## One-time setup on the host (not done)

Recreating PostgreSQL restarts the database, so this needs Mwapsam's approval. Do it at a quiet moment and write a record of it.

1. **Create the two directories** on the host, outside the repository and on a disk with room for a week of WAL (for example `/srv/scanpay-backups/wal-archive` and `/srv/scanpay-backups/base-backups`). Put their paths in `.env` with `SCANPAY_WAL_ARCHIVE_MODE=on` (`.env.example` shows the four settings).
2. **Recreate PostgreSQL on its own:** `docker compose up -d --no-deps --force-recreate postgres`. The API and worker reconnect. Restart them with `--no-deps --force-recreate api worker` if they don't.
3. **Check that archiving works:**
   ```sh
   docker compose exec -T postgres sh -c 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atc "SELECT pg_switch_wal(); SELECT archived_count, failed_count, last_archived_wal FROM pg_stat_archiver"'
   ```
   `failed_count` stays 0, and the file named in `last_archived_wal` is in the archive directory.
4. **Take the first base backup:** `bash ops/backup/base-backup.sh`. Then schedule it daily from the compose directory, for example in the deploy user's crontab:
   ```
   15 2 * * * cd <deploy dir> && bash ops/backup/base-backup.sh >> ~/scanpay-backups/base-backup.log 2>&1
   ```
   A new base backup also limits how much WAL a restore must replay.
   - This assumes the image's default `local replication all trust` line in `pg_hba.conf`. Step 4 failing on authentication means it isn't there.
   - Nothing deletes old base backups or WAL until retention is decided. Watch the disk.
5. **Copy off the host,** once the destination is decided. Until then, record in each drill that no off-host copy exists.
   1. **Make the key.** Off the host, on a machine the key holders control, run `age-keygen -o scanpay-backup.key`. Keep the private key off the host, in two places held by the named key holders, and record who holds it in `docs/engineering/secret-rotation-record.md`. Only the public key (`age1…`, printed by `age-keygen -y`) goes on the host.
   2. **Prepare the destination.** It needs an SSH user that may write only into one directory and can't delete (for example `rrsync -wo <dir>` in its `authorized_keys`). Create the directory.
   3. **Prepare the host.** Install `age`, `rsync` and `flock`. Add the destination's host key to the deploy user's `known_hosts`, checked against the destination itself. Then set in `.env`: `SCANPAY_OFFHOST_TARGET=<user>@<host>:<dir>`, `SCANPAY_OFFHOST_AGE_RECIPIENT=age1…` and `SCANPAY_OFFHOST_SSH_KEY=<key file>`.
   4. **Run it once by hand,** then every 5 minutes from cron:
      ```
      */5 * * * * cd <deploy dir> && bash ops/backup/copy-off-host.sh >> ~/scanpay-backups/offhost.log 2>&1
      ```
      Each run copies only what is new. A run that finds the last one still going leaves it alone. The first run may take a while: it spools at most 100 encrypted files at a time.
6. **Watch it.** Alert when the backup log shows `FAILED`, when `pg_stat_archiver.failed_count` rises, or when no base backup is newer than 26 hours (05 §6). The alerting stack isn't built; until it is, check all three by hand at each deploy.

## Restore A: the whole database to a scratch copy (drills, inspection)

Changes nothing live. From the compose directory:

```sh
bash ops/backup/restore-scratch.sh restore base-<UTC time> '<recovery target, UTC, e.g. 2026-12-28 10:15:00+00>'
```

- **The backup:** pick a base backup taken before the target time.
- **The target:** leave it out to recover to the end of the archive.
- **The scratch copy:** the script restores into a container `scanpay-restore`, on a volume `scanpay_restore`.
  - It uses the live service's image, with no network, no published port and no credentials.
  - It reads the live volumes read-only, and never archives.
- **Checks:** it waits for recovery to reach the target and promote, then runs checks 1–4 below.
  - It prints the schema version, the restore time and the pending outbox events.
  - It fails if row-level security isn't forced or a role bypasses it.
- **Inspecting:** the superuser and roles are the live ones, restored with the cluster. Connect over the container's socket, never with a live password: `docker exec -it scanpay-restore psql -U <POSTGRES_USER> -d <POSTGRES_DB>`.
- **Removing:** `bash ops/backup/restore-scratch.sh remove`.

If the target is after the end of the archive, PostgreSQL stops with `recovery ended before configured recovery target was reached` and the script fails. Choose an earlier target or wait for the archive.

**From a pre-deploy dump instead.** This is the fallback when no WAL archive covers the time. It restores only to the dump's moment.

1. Start an empty `postgres:17` container with new, throwaway `SCANPAY_DB_*_PASSWORD` values, so the init script creates the roles, as the CI `container` job does.
2. Then run `docker exec -i <container> pg_restore -U <user> -d <db> --exit-on-error --single-transaction < <dump>`.

If `pg_restore` stops on an object the init script already created, record which one in the drill. That case hasn't been tried.

## Restoring from the off-host copy

When the host is lost, work on a new host, or on a scratch machine for a drill:

1. Copy `wal/`, `base/<backup>/` and the dump you need back from the destination.
2. Decrypt them with the private key, which comes from a key holder and is deleted from that machine afterwards:
   ```sh
   find <copy> -name '*.age' -exec sh -c 'age -d -i <key file> -o "${1%.age}" "$1" && rm "$1"' sh {} \;
   ```
3. Put the WAL files in the new host's archive directory and the backup directory in its base-backup directory.
4. Restore as Restore A (scratch) or B (live).

The new host needs the roles' passwords from the `.env` holder, because the roles come back with the cluster.

## Restore B: the live database (incident)

Only with Mwapsam's approval, and only after the target was proven by Restore A on a scratch copy. Choose the recovery point **before** the damage: an accidental change, or corruption first seen at a known time.

1. **List the erasures** after the recovery point (rule 5), if the database can still be read.
2. **Stop everything that writes:** `docker compose --profile staging stop api worker`. Then stop PostgreSQL: `docker compose stop postgres`.
3. **Keep the damaged cluster** as evidence and for later reading. Find the volume (`docker volume ls`, named `<project>_scanpay_postgres_data`), then:
   ```sh
   docker run --rm -v <project>_scanpay_postgres_data:/data:ro -v ~/scanpay-backups:/out postgres:17 \
     tar -czf /out/damaged-$(date -u +%Y%m%dT%H%M%SZ).tar.gz -C /data .
   ```
4. **Empty the live volume** only once step 3's archive is written and its size checked: `docker run --rm -v <project>_scanpay_postgres_data:/data postgres:17 find /data -mindepth 1 -delete`. Then fill it as `restore-scratch.sh` fills its scratch volume. That means unpacking `base.tar.gz` and `pg_wal.tar.gz`, appending `restore_command`, `recovery_target_action = 'promote'` and `recovery_target_time` to `postgresql.auto.conf`, touching `recovery.signal`, and handing the files to `postgres`:
   ```sh
   docker run --rm --volumes-from <live postgres container>:ro -v <project>_scanpay_postgres_data:/restore postgres:17 sh -c '
     cd /restore && tar -xzf /base-backups/<base>/base.tar.gz && mkdir -p pg_wal && tar -xzf /base-backups/<base>/pg_wal.tar.gz -C pg_wal
     printf "%s\n" "restore_command = '\''cp /wal-archive/%f %p'\''" "recovery_target_action = '\''promote'\''" "recovery_target_time = '\''<target>'\''" >> postgresql.auto.conf
     touch recovery.signal && chown -R postgres:postgres /restore && chmod 0700 /restore'
   ```
   `--volumes-from` needs the stopped live container, which still exists after `stop`. Mounting it read-only mounts its data volume read-only at its own path, not at `/restore`.
5. **Start PostgreSQL with compose** (`docker compose up -d postgres`). Wait for the recovery to stop at the target and promote (`docker compose logs -f postgres`).
6. **Run the checks** (below).
7. **Start the worker, then the API** (`docker compose --profile staging up -d --no-deps worker`, then `… api`). The order is the one deploy-order uses. The binaries refuse a schema behind their build. The worker delivers the outbox events left undelivered at the recovery point; their effects were rolled back with everything else, so delivering them again is correct.
8. **Finish up:**
   - Run the `Staging smoke` workflow.
   - Erase the listed customers again.
   - Take a new base backup at once. The restored cluster starts a new timeline, and older WAL won't apply to it.
9. **Tell the affected merchants** what was lost: the window between the recovery point and the stop. Write the incident record.

## One organization's data

The database is shared by every organization, so a single organization can't be restored on its own without overwriting the others.

- To see what one organization had, use Restore A to a scratch copy at a time before the loss, and read its rows there (`WHERE organization_id = '<id>'`, as the superuser).
- **Its rows are never copied back into the live database.** That would edit records (R3), bypass each domain's single writer, the outbox and aggregate versions, and leave its reports and audit trail inconsistent.
- What was lost is recreated as new records through the API, by the merchant or by operations under approval. Anything the API can't recreate is a decision for Mwapsam, recorded in the incident record.

## Checks after any restore

Run them as the superuser on the restored copy. Record each result.

1. The schema matches a build. `SELECT max(version) FROM public._sqlx_migrations WHERE success` is the latest migration of the build to run against it.
2. Row-level security is still forced on every table:
   ```sql
   SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
   WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'public') AND NOT c.relforcerowsecurity
     AND (n.nspname, c.relname) NOT IN (('organization', 'roles'), ('organization', 'permissions'), ('organization', 'role_permissions'));
   ```
   It returns no rows.
3. The roles are intact. `SELECT rolname FROM pg_roles WHERE rolbypassrls AND NOT rolsuper` returns no rows, and the ADR-017 roles exist (`docs/runbooks/database-roles.md`).
4. Pending work is there. Count the undelivered outbox events (`SELECT count(*) FROM shared.outbox_events WHERE published_at IS NULL`) and note the oldest. T15: "pending work and evidence recovered".
5. The data is right at the target. For a drill, the drill organization's records match what was written down before the backup (below). For an incident, spot-check the latest sale and audit record before the recovery point.
6. **For Restore B only:** the API's `/health` answers, and the smoke suite passes.

## Drill (G1 criterion 5, T15)

Proposed procedure. It runs on staging, against a scratch copy (Restore A), and changes nothing live.

1. **Write down known data.** As the Owner of a new organization named "… (Restore drill)":
   - open a till session;
   - make three cash sales of known amounts;
   - record a return and pay out its refund (self-approved under N1);
   - note the ids and the time, `T1` (UTC).
2. **Make one more sale after `T1`.** It must be absent from the restore.
3. Check that a base backup older than `T1` exists. Wait until `pg_stat_archiver.last_archived_time` is after the extra sale.
4. **Restore A to `T1`.** The script prints the restore time: this is the measured RTO for a database of this size, plus the time to choose the backup.
   - Expect: the three sales, the return and the refund are present and exact;
   - the extra sale is absent;
   - every check passes.
5. **Measure the data-loss window.** Compare the time of the last committed transaction you can recover with the moment the archive stopped receiving. That window is the measured RPO, without the off-host copy.
6. **Restore the latest pre-deploy dump to a scratch container** the same way, and run the checks.
7. **Record the drill and remove the scratch copies.** Once off-host copies exist, the drill restores from them (*Restoring from the off-host copy*), not from the host. Until then, the record says the drill restored from on-host copies only. That is a gap against G1, which is for the owner to accept or not.

Repeat the drill after any change to the backup setup, and before the pilot (05 §6: "drilled on a schedule and before the pilot"; the schedule follows RTO).
