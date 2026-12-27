-- Restaurant bills in the reports (POS-17, POS-18; V5; Mwapsam, 27 Dec 2026):
-- a paid bill counts in the daily totals as a sale, through its
-- `restaurant_bill.completed` event or an Owner's rebuild, so the marks of
-- what is counted take a fourth kind, `bill`. Each paid part of a split is
-- its own bill and its own mark; the order's products count once, with the
-- part paid last, and need no mark of their own.
-- Paid bills are read in the order they were paid (a rebuild's day, the
-- bills export's pages), so they are indexed in that order, as sales are.
-- No backfill: no Restaurant organization is live. A bill paid before this
-- migration, or while a worker built before it was running, was published
-- to no consumer and is not in the totals: an Owner's rebuild of its day
-- (`POST /v1/reports/rebuild`) counts it.
-- DEPLOY ORDER: a worker built before this migration has no consumer for
-- `restaurant_bill.completed` and publishes those events as done, so stop
-- every old worker before migrating (docs/runbooks/deploy-order.md).
-- Tested by crates/infra/db/tests/report_tables.rs and
-- crates/domains/retail/tests/restaurant_bill_reports.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.report_counted
    DROP CONSTRAINT report_counted_kind_check,
    ADD CONSTRAINT report_counted_kind_check
        CHECK (kind IN ('sale', 'return', 'refund', 'bill'));

CREATE INDEX restaurant_bills_paid ON retail.restaurant_bills
    (organization_id, completed_at, id) WHERE status = 'paid';
