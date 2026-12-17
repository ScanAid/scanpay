#!/bin/sh
# Creates the Scanpay roles (ADR-017) in the local compose database and sets
# the three login passwords from the environment.
#
# The postgres image runs this once, when it initialises an empty volume. For
# a volume that already exists, run it by hand (docs/runbooks/database-roles.md):
#   docker compose exec postgres sh /docker-entrypoint-initdb.d/10-scanpay-roles.sh
set -eu

: "${SCANPAY_DB_APP_PASSWORD:?Set SCANPAY_DB_APP_PASSWORD in .env}"
: "${SCANPAY_DB_WORKER_PASSWORD:?Set SCANPAY_DB_WORKER_PASSWORD in .env}"
: "${SCANPAY_DB_MIGRATOR_PASSWORD:?Set SCANPAY_DB_MIGRATOR_PASSWORD in .env}"

psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
    -f /scanpay-ops/bootstrap.sql

# Passwords go in as psql variables, quoted by psql, never spliced into SQL.
psql -v ON_ERROR_STOP=1 --username "$POSTGRES_USER" --dbname "$POSTGRES_DB" \
    -v app="$SCANPAY_DB_APP_PASSWORD" \
    -v worker="$SCANPAY_DB_WORKER_PASSWORD" \
    -v migrator="$SCANPAY_DB_MIGRATOR_PASSWORD" <<'SQL'
ALTER ROLE scanpay_app PASSWORD :'app';
ALTER ROLE scanpay_worker PASSWORD :'worker';
ALTER ROLE scanpay_migrator PASSWORD :'migrator';
SQL
