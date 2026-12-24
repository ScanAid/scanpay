-- U6 slice 1 (decided by Mwapsam 23 Dec 2026): every till belongs to a branch.
-- `branch_ref` already exists, nullable; this backfills each till with its
-- organization's default branch (read from shared.branches by the owner, no
-- cross-schema foreign key, 04 §8.4), makes it NOT NULL, and lets the producer
-- move a till to another branch (branch_ref and version only).
-- Whether the target branch exists and is active, and that the till has no open
-- till session, are checked by the command, not here.
-- Tested by crates/infra/db/tests/branch_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The owner passes RLS only without FORCE: lifted for the backfill, restored
-- straight after, in this one transaction.
ALTER TABLE retail.tills NO FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.branches NO FORCE ROW LEVEL SECURITY;
UPDATE retail.tills t
SET branch_ref = b.id
FROM shared.branches b
WHERE b.organization_id = t.organization_id AND b.is_default AND t.branch_ref IS NULL;
ALTER TABLE shared.branches FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.tills FORCE ROW LEVEL SECURITY;

ALTER TABLE retail.tills ALTER COLUMN branch_ref SET NOT NULL;

GRANT UPDATE (branch_ref, version) ON retail.tills TO retail_producer;
