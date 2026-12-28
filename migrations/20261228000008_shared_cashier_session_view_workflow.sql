-- shared.cashier_session_v1 for workflow (slice 2; ADR-018, decided by
-- Mwapsam 26 Dec 2026: a manager's PIN at an enrolled terminal is a step-up
-- for one command). A manager decides an approval at a till where a cashier
-- is signed in; workflow's command and its till listing check, inside their
-- transaction, that the till's cashier session is still live and its device
-- active, exactly as retail's POS commands do. The view already shows only
-- the context organization's active sessions; nothing else changes.
--
-- Tested by crates/infra/db/tests/pos_session_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The view belongs to shared_contract, so only that role can grant on it;
-- scanpay_owner holds it with SET only (bootstrap.sql), as in
-- 20261218000002.
SET ROLE shared_contract;
GRANT SELECT ON shared.cashier_session_v1 TO workflow_producer;
SET ROLE scanpay_owner;
