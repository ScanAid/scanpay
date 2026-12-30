#!/usr/bin/env bash
# Restore A of docs/runbooks/backup-and-restore.md: restores a base backup and
# the WAL archive into a scratch PostgreSQL container, to a chosen time or to
# the end of the archive, then runs the runbook's checks. Changes nothing live.
# Run on the host from the compose directory (and by CI):
#   bash ops/backup/restore-scratch.sh restore <base backup name> ['<UTC time>']
#   bash ops/backup/restore-scratch.sh remove
#
# The scratch container has no network and no published port, gets no
# credentials, and never archives WAL (archive_mode is a command-line setting
# of the live service, not part of the restored files). It reads the live
# volumes read-only. Inspect it with
#   docker exec -it scanpay-restore psql -U <POSTGRES_USER> -d <POSTGRES_DB>
set -euo pipefail

container=scanpay-restore
volume=scanpay_restore
timeout_s="${SCANPAY_RESTORE_TIMEOUT:-600}"

log() { printf '%s  %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; }
fail() { log "FAILED: $*"; exit 1; }

remove() {
  docker rm -f "$container" > /dev/null 2>&1 || true
  docker volume rm "$volume" > /dev/null 2>&1 || true
  log "scratch restore removed"
}

restore() {
  local base="${1:?usage: restore-scratch.sh restore <base backup name> ['<UTC time>']}"
  local target="${2:-}"
  case "$base" in base-[0-9]*Z) ;; *) fail "not a base backup name: $base" ;; esac
  case "$target" in *[!0-9:.+\ -]*) fail "the target is a UTC time such as '2026-12-28 10:15:00+00'" ;; esac

  if docker container inspect "$container" > /dev/null 2>&1 || docker volume inspect "$volume" > /dev/null 2>&1; then
    fail "a scratch restore already exists; remove it first (restore-scratch.sh remove)"
  fi

  local live image pg_user pg_db
  live="$(docker compose ps -q postgres)"
  [ -n "$live" ] || fail "the compose postgres service is not running"
  image="$(docker inspect --format '{{.Config.Image}}' "$live")"
  pg_user="$(docker exec "$live" printenv POSTGRES_USER)"
  pg_db="$(docker exec "$live" printenv POSTGRES_DB)"
  started="$(date +%s)"

  log "restoring $base into $container${target:+ to $target} (image $image)"
  docker volume create "$volume" > /dev/null
  docker run --rm --network none --volumes-from "$live:ro" -v "$volume:/restore" "$image" sh -c '
    set -e
    test -f "/base-backups/$1/base.tar.gz"
    cd /restore
    tar -xzf "/base-backups/$1/base.tar.gz"
    mkdir -p pg_wal
    tar -xzf "/base-backups/$1/pg_wal.tar.gz" -C pg_wal
    {
      echo "restore_command = '\''cp /wal-archive/%f %p'\''"
      echo "recovery_target_action = '\''promote'\''"
      if [ -n "$2" ]; then echo "recovery_target_time = '\''$2'\''"; fi
    } >> postgresql.auto.conf
    touch recovery.signal
    chown -R postgres:postgres /restore
    chmod 0700 /restore' sh "$base" "$target" \
    || fail "could not unpack $base"

  docker run -d --name "$container" --network none --volumes-from "$live:ro" \
    -e PGDATA=/restore -v "$volume:/restore" "$image" > /dev/null

  # Recovery is over when the server accepts connections and has promoted.
  local deadline=$(( $(date +%s) + timeout_s )) state=""
  until [ "$state" = f ]; do
    [ "$(docker inspect --format '{{.State.Running}}' "$container")" = true ] \
      || fail "the scratch server stopped during recovery (docker logs $container)"
    [ "$(date +%s)" -lt "$deadline" ] || fail "recovery did not finish within ${timeout_s}s"
    sleep 2
    state="$(docker exec "$container" psql -X -U "$pg_user" -d "$pg_db" -Atc "SELECT pg_is_in_recovery()" 2>/dev/null || true)"
  done
  log "recovered and promoted in $(( $(date +%s) - started ))s"

  q() { docker exec "$container" psql -X -q -v ON_ERROR_STOP=1 -U "$pg_user" -d "$pg_db" -Atc "$1"; }

  # The runbook's checks. Version and pending work are reported; the others
  # must hold.
  echo "schema version: $(q "SELECT max(version) FROM public._sqlx_migrations WHERE success")"
  # Three tables are platform-wide reference data, not tenant rows, and have no
  # row-level security by design (20261218000000_organization_memberships.sql).
  local unforced bypass
  unforced="$(q "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'public')
      AND n.nspname NOT LIKE 'pg_toast%' AND NOT c.relforcerowsecurity
      AND (n.nspname, c.relname) NOT IN
        (('organization', 'roles'), ('organization', 'permissions'), ('organization', 'role_permissions'))")"
  echo "tables without forced row-level security: $unforced"
  bypass="$(q "SELECT count(*) FROM pg_roles WHERE rolbypassrls AND NOT rolsuper")"
  echo "non-superuser roles that bypass row-level security: $bypass"
  echo "undelivered outbox events: $(q "SELECT count(*) FROM shared.outbox_events WHERE published_at IS NULL")"
  echo "restore time: $(( $(date +%s) - started ))s"
  [ "$unforced" = 0 ] || fail "row-level security is not forced on $unforced table(s)"
  [ "$bypass" = 0 ] || fail "$bypass role(s) bypass row-level security"
  log "checks passed; inspect with: docker exec -it $container psql -U $pg_user -d $pg_db; remove with: restore-scratch.sh remove"
}

case "${1:-}" in
  restore) shift; restore "$@" ;;
  remove) remove ;;
  *) echo "usage: restore-scratch.sh restore <base backup name> ['<UTC time>'] | remove" >&2; exit 2 ;;
esac
