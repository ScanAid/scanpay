#!/usr/bin/env bash
# Takes one base backup of the compose PostgreSQL cluster into its
# /base-backups volume, and checks that WAL archiving is healthy
# (docs/runbooks/backup-and-restore.md). Run on the host from the compose
# directory, daily by cron, and by CI:
#   cd <deploy dir> && bash ops/backup/base-backup.sh
#
# Prints `backup: <name>` on success. Exits non-zero, so cron reports it, when
# archiving is off or failing, or the backup fails. A failed backup leaves only
# a `<name>.partial` directory, never a name a restore would pick up.
# Copying backups off the host is a separate step (off-host destination Open).
set -euo pipefail

pg_query() {
  docker compose exec -T postgres sh -c \
    'psql -X -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atc "$1"' sh "$1"
}

log() { printf '%s  %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; }
fail() { log "FAILED: $*"; exit 1; }

[ "$(pg_query "SHOW archive_mode")" = on ] \
  || fail "WAL archiving is off: set SCANPAY_WAL_ARCHIVE_MODE=on in .env and recreate postgres (runbook, One-time setup)"

name="base-$(date -u +%Y%m%dT%H%M%SZ)"
log "taking base backup $name"
docker compose exec -T postgres sh -c '
  set -e
  umask 077
  pg_basebackup -U "$POSTGRES_USER" -D "/base-backups/$1.partial" \
    --format=tar --gzip --wal-method=stream --checkpoint=fast --label="$1"
  mv "/base-backups/$1.partial" "/base-backups/$1"' sh "$name" \
  || fail "pg_basebackup failed"

# Close the current WAL segment so everything up to now reaches the archive,
# then look at the archiver's own record.
pg_query "SELECT pg_switch_wal()" > /dev/null
status="$(pg_query "SELECT archived_count, failed_count, coalesce(last_archived_time::text, 'never'),
  coalesce(last_failed_time > coalesce(last_archived_time, '-infinity'), false) FROM pg_stat_archiver")"
IFS='|' read -r archived failed last_archived failing <<< "$status"
log "WAL archive: $archived archived, $failed failed, last archived $last_archived"
[ "$failing" = f ] || fail "the last WAL archive attempt failed; check the archive directory's space and ownership"

size="$(docker compose exec -T postgres du -sh "/base-backups/$name" | cut -f1)"
log "base backup $name done ($size)"
echo "backup: $name"
