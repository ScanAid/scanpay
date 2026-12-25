-- U6 slice 3 (decided by Mwapsam 23 Dec 2026): reports by branch. The daily
-- totals gain `branch_ref`, a part of each row's key, so every figure is kept
-- per branch and a report is read for one branch or for all of them.
-- A sale counts in the branch of its till session, a return in the branch of
-- its sale, a refund in the branch of the till session that paid it out
-- (written by `count_in_reports`, not by this migration).
-- Totals written before this migration cannot be split: every till was in its
-- organization's default branch until U6, so they are given that branch. The
-- default branch is read from shared.branches by the owner, with no
-- cross-schema foreign key (04 §8.4).
-- `branch_ref` is part of the key and, like the rest of it, is never updated:
-- the UPDATE column grants are unchanged.
-- Tested by crates/infra/db/tests/report_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.daily_member_totals ADD COLUMN branch_ref uuid;
ALTER TABLE retail.daily_product_totals ADD COLUMN branch_ref uuid;

-- The owner passes RLS only without FORCE: lifted for the backfill, restored
-- straight after, in this one transaction.
ALTER TABLE retail.daily_member_totals NO FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.daily_product_totals NO FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.branches NO FORCE ROW LEVEL SECURITY;
UPDATE retail.daily_member_totals d
SET branch_ref = b.id
FROM shared.branches b
WHERE b.organization_id = d.organization_id AND b.is_default AND d.branch_ref IS NULL;
UPDATE retail.daily_product_totals d
SET branch_ref = b.id
FROM shared.branches b
WHERE b.organization_id = d.organization_id AND b.is_default AND d.branch_ref IS NULL;
ALTER TABLE shared.branches FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.daily_product_totals FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.daily_member_totals FORCE ROW LEVEL SECURITY;

ALTER TABLE retail.daily_member_totals ALTER COLUMN branch_ref SET NOT NULL;
ALTER TABLE retail.daily_product_totals ALTER COLUMN branch_ref SET NOT NULL;

ALTER TABLE retail.daily_member_totals DROP CONSTRAINT daily_member_totals_pkey;
ALTER TABLE retail.daily_member_totals
    ADD PRIMARY KEY (organization_id, day, currency, branch_ref, user_ref);
ALTER TABLE retail.daily_product_totals DROP CONSTRAINT daily_product_totals_pkey;
ALTER TABLE retail.daily_product_totals
    ADD PRIMARY KEY (organization_id, day, currency, branch_ref, product_ref);
