#!/usr/bin/env bash
# Deploys one reviewed commit of main to the staging host. Run ON the host by
# .github/workflows/deploy.yml, which copies this file there from the commit
# being deployed and runs it with no standard input:
#   bash <private directory>/staging.sh <commit> <deploy dir>
# Never feed it to `bash -s` on standard input: `docker compose exec` reads
# standard input, swallows the rest of the script, and bash exits 0.
#
# It scripts the safe manual deploy (docs/engineering/staging-verification-checklist.md
# §A, docs/runbooks/staging-deploy.md) and always takes the order
# docs/runbooks/deploy-order.md requires: stop every worker (and the API, when
# a migration is waiting), migrate, start the new workers, then the new API.
#
# Prints the deploy record to stdout. Never prints .env values, connection
# strings or container logs.
set -euo pipefail

commit="${1:?usage: staging.sh <commit sha> <deploy dir>}"
deploy_dir="${2:?usage: staging.sh <commit sha> <deploy dir>}"
backup_dir="${SCANPAY_BACKUP_DIR:-$HOME/scanpay-backups}"

case "$commit" in
  *[!0-9a-f]*|'') echo "error: commit must be a full lowercase SHA" >&2; exit 2 ;;
esac
test "${#commit}" -eq 40 || { echo "error: commit must be a full 40-character SHA" >&2; exit 2; }

log() { printf '%s  %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$*"; }
fail() { log "FAILED: $*"; exit 1; }

cd "$deploy_dir"
compose() { docker compose --profile staging "$@"; }

# One query as the postgres container's own user, over its local socket. The
# user and database names come from the container's environment.
pg_query() {
  compose exec -T postgres sh -c \
    'psql -X -q -v ON_ERROR_STOP=1 -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atc "$1"' sh "$1"
}

# Applied migration versions, one per line (empty on a database never migrated).
applied_migrations() {
  local exists
  exists="$(pg_query "SELECT to_regclass('public._sqlx_migrations') IS NOT NULL")" || return 1
  [ "$exists" = t ] || return 0
  pg_query "SELECT version FROM public._sqlx_migrations WHERE success ORDER BY version" || return 1
}

container_of() { compose ps -q "$1"; }

# ---------------------------------------------------------------- preflight
log "deploy of $commit to $deploy_dir"
test -f .env || fail ".env is missing in $deploy_dir"
grep -Eq '^SCANPAY_ENV=staging[[:space:]]*$' .env || fail ".env must set SCANPAY_ENV=staging"
grep -Eq '^LOG_FORMAT=json[[:space:]]*$' .env || fail ".env must set LOG_FORMAT=json"
grep -Eq '^API_TRUSTED_PROXIES=.+' .env || fail ".env must set API_TRUSTED_PROXIES (docs/api/README.md, Behind a proxy)"
test -z "$(git status --porcelain --untracked-files=no)" || fail "the checkout has local changes; deploy only reviewed code"
# The deploy never recreates PostgreSQL: a change to its service (for example
# WAL archiving) is applied on its own, deliberately (backup-and-restore.md).
test -n "$(compose ps -q --status running postgres)" || fail "postgres is not running"

# The API's container even if it is stopped: a failed deploy can have left it so.
previous_api="$(compose ps -a -q api | head -n 1)"
previous_image="$(docker inspect --format '{{.Config.Image}}' "$previous_api" 2>/dev/null || true)"
previous_tag="${previous_image##*:}"
api_was_running="$(compose ps -q --status running api)"
previous_commit="$(git rev-parse HEAD)"
log "running now: commit $previous_commit, image ${previous_image:-none}"

# ---------------------------------------------------------------- 1. checkout
git fetch --quiet origin main
git merge-base --is-ancestor "$commit" origin/main || fail "$commit is not on origin/main"
git checkout --quiet --detach "$commit"
test "$(git rev-parse HEAD)" = "$commit" || fail "checkout did not land on $commit"

# ---------------------------------------------------------------- 2-3. build
export SCANPAY_IMAGE_TAG="${commit:0:12}"
log "building image scanpay:$SCANPAY_IMAGE_TAG"
compose build --quiet migrate
built_image_id="$(docker image inspect --format '{{.Id}}' "scanpay:$SCANPAY_IMAGE_TAG")" \
  || fail "the built image scanpay:$SCANPAY_IMAGE_TAG is missing"

# ---------------------------------------------------------------- backup
# Migrations are forward-only (V21) and no other backups exist yet. The dump
# stays on this host; copying it off the host is still a manual step.
umask 077
mkdir -p "$backup_dir"
dump="$backup_dir/pre-deploy-$(date -u +%Y%m%dT%H%M%SZ)-${commit:0:12}.dump"
log "dumping the database to $dump"
compose exec -T postgres sh -c 'pg_dump -U "$POSTGRES_USER" -d "$POSTGRES_DB" --format=custom' > "$dump" \
  || fail "pg_dump failed; nothing was changed"
test -s "$dump" || fail "the dump is empty; nothing was changed"

before="$(applied_migrations)" || fail "could not read the applied migrations; nothing was changed"

# What this deploy will apply: the migrations in the checkout that the
# database doesn't have.
pending="$(comm -23 \
  <(find migrations -maxdepth 1 -name '*.sql' -printf '%f\n' | cut -d_ -f1 | sort) \
  <(printf '%s\n' "$before" | sed '/^$/d' | sort))"

# Whether the previous build can serve the schema as it is now: it was serving
# it, or its own commit (its tag) holds every migration the database has. After
# a deploy that stopped halfway, it may not.
previous_fits() {
  local own
  [ -n "$previous_tag" ] || return 1
  [ -z "$api_was_running" ] || return 0
  own="$(git ls-tree --name-only "$previous_tag" migrations/ 2>/dev/null)" && [ -n "$own" ] || return 1
  [ -z "$(comm -13 \
    <(sed 's|^migrations/||' <<<"$own" | cut -d_ -f1 | sort) \
    <(sed '/^$/d' <<<"$before" | sort))" ]
}

# ---------------------------------------------------------------- 4. stop
log "stopping every worker"
compose stop worker
test -z "$(compose ps -q --status running worker)" || fail "a worker is still running"
worker_stopped_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
# An older API can fail on a newer schema (stock per branch, 20270102000000),
# so it never runs across a migration, whatever the migration. With none
# waiting it serves until the new one replaces it.
api_stopped_at="not stopped (no migration waiting)"
if [ -n "$pending" ]; then
  log "stopping the API: migrations are waiting"
  compose stop api
  test -z "$(compose ps -q --status running api)" || fail "the API is still running; nothing was migrated. The worker is left STOPPED"
  api_stopped_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
fi

# ---------------------------------------------------------------- 5. migrate
log "running migrate"
if ! compose run --rm --no-deps migrate; then
  stopped="The worker is left STOPPED"
  [ -n "$(compose ps -q --status running api)" ] || stopped="The worker and the API are left STOPPED"
  recover="Fix forward, or restore $dump with Mwapsam's approval (staging-verification-checklist.md §A, After)"
  after="$(applied_migrations)" \
    || fail "migrate failed, and what it applied could not be read. $stopped. $recover"
  [ "$after" = "$before" ] || fail "migrate failed after applying some migrations. $stopped. $recover"
  if previous_fits; then
    log "migrate failed and applied nothing: restarting the previous worker and API (scanpay:$previous_tag)"
    SCANPAY_IMAGE_TAG="$previous_tag" compose up -d --no-deps worker api
    fail "migrate failed; the previous build is running again"
  fi
  fail "migrate failed and applied nothing, but no previous build is known to fit this schema (an earlier deploy may have stopped halfway). $stopped. $recover"
fi
after="$(applied_migrations)"
applied="$(comm -13 <(printf '%s\n' "$before" | sed '/^$/d') <(printf '%s\n' "$after" | sed '/^$/d'))"

# The service's running container must be one created from the image this
# deploy built: the same image id, not only the same name. A worker that is
# merely running, or an API that answers /health, could still be the old one.
check_replaced() {
  local service="$1" container running_image running_name
  container="$(container_of "$service")"
  [ -n "$container" ] || fail "no $service container is running"
  running_image="$(docker inspect --format '{{.Image}}' "$container")"
  running_name="$(docker inspect --format '{{.Config.Image}} (created {{.Created}})' "$container")"
  [ "$running_image" = "$built_image_id" ] \
    || fail "$service was not replaced: it runs $running_name, not scanpay:$SCANPAY_IMAGE_TAG"
  log "$service runs scanpay:$SCANPAY_IMAGE_TAG"
}

# ---------------------------------------------------------------- 6. new workers
# A worker that doesn't start, or doesn't stay up, fails the deploy, but only
# after the new API is up: the old one may be stopped, and can't serve this
# schema. Events wait for a worker.
worker_problem=
log "starting the new worker"
worker_started_at="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
if (compose up -d --no-deps --force-recreate worker && check_replaced worker); then
  sleep 10
  state="$(docker inspect --format '{{.State.Running}} {{.RestartCount}}' "$(container_of worker)" || true)"
  [ "$state" = "true 0" ] || worker_problem="it is not running steadily (running, restarts: $state)"
else
  worker_problem="it did not start from the new image"
fi
[ -z "$worker_problem" ] || log "the new worker has a problem: $worker_problem. Starting the API all the same"

# ---------------------------------------------------------------- 7. new API
log "starting the new API"
compose up -d --no-deps --force-recreate api
check_replaced api
api_addr="$(compose port api 3000)"
healthy=no
for _ in $(seq 1 30); do
  if curl -fsS -o /dev/null "http://$api_addr/health"; then healthy=yes; break; fi
  sleep 2
done
[ "$healthy" = yes ] || fail "the new API does not answer /health"
[ -z "$worker_problem" ] \
  || fail "the new API is serving, but the new worker has a problem: $worker_problem. Nothing it delivers happens until it is fixed"

# ---------------------------------------------------------------- record
cat <<RECORD

## Deploy record

| | |
| --- | --- |
| Commit | \`$commit\` |
| Image | \`scanpay:$SCANPAY_IMAGE_TAG\` |
| Previous | commit \`$previous_commit\`, image \`${previous_image:-none}\` |
| Database dump (on the host) | \`$dump\` |
| Worker stopped | $worker_stopped_at |
| Worker started | $worker_started_at |
| API stopped | $api_stopped_at |
| API | answers /health |

Migrations applied:

\`\`\`
${applied:-none}
\`\`\`

Still to do by hand: copy the dump off the host, and any post-deploy step
docs/runbooks/deploy-order.md names for the migrations above (for example,
rebuilding report days).
RECORD
