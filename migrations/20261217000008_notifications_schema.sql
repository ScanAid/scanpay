-- The notifications schema (ADR-012), owned by scanpay_owner (ADR-017 option B).
-- Only notifications's own roles may use it, and they create nothing in it. Tables,
-- their grants and row-level security come with notifications's own migrations.
--
-- Needs the roles from ops/postgres/bootstrap.sql. Runs as scanpay_migrator,
-- whose sessions act as scanpay_owner (docs/runbooks/database-roles.md).

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE SCHEMA notifications;

GRANT USAGE ON SCHEMA notifications TO notifications_producer, notifications_contract;
