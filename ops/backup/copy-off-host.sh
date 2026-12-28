#!/usr/bin/env bash
# Copies backups off the host, encrypted (docs/runbooks/backup-and-restore.md,
# Off-host copy). Run on the host from the compose directory, every few
# minutes by cron, and by CI:
#   cd <deploy dir> && bash ops/backup/copy-off-host.sh
#
# What it copies, each file once:
#   wal/<segment>.age            every file in the WAL archive (/wal-archive)
#   base/<backup>/<file>.age     every finished base backup (/base-backups)
#   dumps/<dump>.age             every pre-deploy dump in SCANPAY_BACKUP_DIR
#
# Each file is encrypted on this host with `age` to a public key before it
# leaves; the private key is never on this host. Nothing is ever deleted or
# overwritten at the destination. A file counts as copied only after rsync
# has delivered it; the record of that is SCANPAY_BACKUP_DIR/offhost/copied.txt.
#
# Settings, from the environment or else the same name in ./.env (only these
# lines are read):
#   SCANPAY_OFFHOST_TARGET         rsync destination: user@host:/path, or a local path
#   SCANPAY_OFFHOST_AGE_RECIPIENT  age public key (age1...) the copies are encrypted to
#   SCANPAY_OFFHOST_SSH_KEY        optional: SSH key file for a remote destination;
#                                  its host key must already be in known_hosts
# The destination and who holds the private key are Open decisions: with no
# destination configured, the script refuses and copies nothing.
#
# Prints `copied: <n>`. Exits non-zero, so cron reports it, on any failure.
set -euo pipefail

log() { printf '%s  %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*" >&2; }
fail() { log "FAILED: $*"; exit 1; }

setting() {
  local value="${!1:-}"
  if [ -z "$value" ] && [ -f .env ]; then
    value="$(grep -E "^$1=" .env | tail -n 1 | cut -d= -f2- || true)"
  fi
  printf '%s' "$value"
}

target="$(setting SCANPAY_OFFHOST_TARGET)"
recipient="$(setting SCANPAY_OFFHOST_AGE_RECIPIENT)"
ssh_key="$(setting SCANPAY_OFFHOST_SSH_KEY)"
backup_dir="${SCANPAY_BACKUP_DIR:-$HOME/scanpay-backups}"
batch_size=100

[ -n "$target" ] || fail "no off-host destination is configured (SCANPAY_OFFHOST_TARGET); the destination is an Open decision"
case "$recipient" in age1*) ;; *) fail "SCANPAY_OFFHOST_AGE_RECIPIENT must be an age public key (age1...)" ;; esac
for tool in age rsync flock; do
  command -v "$tool" > /dev/null || fail "$tool is not installed"
done

state="$backup_dir/offhost"
spool="$state/spool"
ledger="$state/copied.txt"
umask 077
mkdir -p "$spool"
touch "$ledger"

# One copy at a time; a cron run that finds another still going leaves it be.
exec 9> "$state/lock"
if ! flock -n 9; then
  log "another copy is running"
  echo "copied: 0"
  exit 0
fi
# Left over from a run that failed before its rsync: encrypted again below.
find "$spool" -mindepth 1 -delete

rsync_ssh=()
if [ -n "$ssh_key" ]; then
  rsync_ssh=(-e "ssh -i $ssh_key -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=yes")
fi

# Everything that should be off the host, as <kind>/<path>. `docker compose
# exec` reads standard input, so every call here and below gets /dev/null.
candidates() {
  docker compose exec -T postgres sh -c 'cd /wal-archive && find . -maxdepth 1 -type f | sed "s|^\./|wal/|"' < /dev/null || return 1
  docker compose exec -T postgres sh -c '
    cd /base-backups || exit 1
    for d in base-*; do
      case "$d" in *.partial) continue ;; esac
      [ -d "$d" ] || continue
      for f in "$d"/*; do if [ -f "$f" ]; then echo "base/$f"; fi; done
    done' < /dev/null || return 1
  if [ -d "$backup_dir" ]; then
    find "$backup_dir" -maxdepth 1 -type f -name 'pre-deploy-*.dump' -printf 'dumps/%f\n' || return 1
  fi
}

# Encrypts one item into the spool.
encrypt() {
  local item="$1" out="$spool/$1.age"
  mkdir -p "$(dirname "$out")"
  case "$item" in
    wal/*) docker compose exec -T postgres cat "/wal-archive/${item#wal/}" < /dev/null | age -r "$recipient" -o "$out" ;;
    base/*) docker compose exec -T postgres cat "/base-backups/${item#base/}" < /dev/null | age -r "$recipient" -o "$out" ;;
    dumps/*) age -r "$recipient" -o "$out" "$backup_dir/${item#dumps/}" ;;
  esac
}

# Sends the spool, records what arrived, empties the spool.
copied=0
pending=()
flush() {
  [ "${#pending[@]}" -gt 0 ] || return 0
  rsync -a --ignore-existing --partial-dir=.rsync-partial "${rsync_ssh[@]}" "$spool/" "$target/" \
    || fail "rsync to the destination failed; nothing in this batch is recorded as copied"
  printf '%s\n' "${pending[@]}" >> "$ledger"
  copied=$(( copied + ${#pending[@]} ))
  pending=()
  find "$spool" -mindepth 1 -delete
}

list="$(candidates)" || fail "could not list the backups to copy"
while IFS= read -r item <&3; do
  [ -n "$item" ] || continue
  grep -Fxq -- "$item" "$ledger" && continue
  encrypt "$item" || fail "could not encrypt $item"
  pending+=("$item")
  [ "${#pending[@]}" -lt "$batch_size" ] || flush
done 3< <(printf '%s\n' "$list" | sort)
flush

log "off-host copy done: $copied new file(s), $(wc -l < "$ledger") in all"
echo "copied: $copied"
