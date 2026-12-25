-- U6 (closing a branch, 24 Dec 2026): `retail.till_v1` also shows each till's
-- branch, so shared can refuse to close a branch that still has an active till
-- without reading retail's table. One column added at the end; the view keeps
-- its owner (retail_contract), its security barrier and its one reader
-- (shared_producer). Tested by crates/infra/db/tests/branch_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The view belongs to retail_contract, so only that role can replace it;
-- scanpay_owner holds it with SET only (bootstrap.sql), as in
-- 20261218000002.
SET ROLE retail_contract;
CREATE OR REPLACE VIEW retail.till_v1 WITH (security_barrier) AS
    SELECT id, organization_id, code, name, status, branch_ref
    FROM retail.tills
    WHERE organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;
SET ROLE scanpay_owner;
