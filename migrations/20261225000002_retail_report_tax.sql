-- Reports: the tax part of each day's sales and returns (04 §8.4; V23,
-- decided by Mwapsam 25 Dec 2026, half-up rounding the same day). Each daily
-- member total keeps, beside the sales and returns it already holds:
--   taxed_sales_minor    the payable amount of sales made with a rate set
--   tax_minor            the tax part of those sales, as the sale kept it
--   taxed_returns_minor  the value of returns of those sales
--   returns_tax_minor    the tax part of those returns, worked out half up at
--                        the rate its sale was made at
-- A sale made with no rate set has no breakdown, so what is untaxed is the
-- rest: sales_minor less taxed_sales_minor, and returns_minor less
-- taxed_returns_minor. No backfill is needed: every total that exists before
-- this migration is of sales made before any rate, and reads as untaxed. The
-- product totals gain nothing: the tax is worked out on a whole sale, not on
-- its lines.
-- Tested by crates/infra/db/tests/report_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.daily_member_totals
    ADD COLUMN taxed_sales_minor   bigint NOT NULL DEFAULT 0 CHECK (taxed_sales_minor >= 0),
    ADD COLUMN tax_minor           bigint NOT NULL DEFAULT 0 CHECK (tax_minor >= 0),
    ADD COLUMN taxed_returns_minor bigint NOT NULL DEFAULT 0 CHECK (taxed_returns_minor >= 0),
    ADD COLUMN returns_tax_minor   bigint NOT NULL DEFAULT 0 CHECK (returns_tax_minor >= 0),
    ADD CONSTRAINT daily_member_totals_sales_tax
        CHECK (tax_minor <= taxed_sales_minor AND taxed_sales_minor <= sales_minor),
    ADD CONSTRAINT daily_member_totals_returns_tax
        CHECK (returns_tax_minor <= taxed_returns_minor AND taxed_returns_minor <= returns_minor);

GRANT UPDATE (taxed_sales_minor, tax_minor, taxed_returns_minor, returns_tax_minor)
    ON retail.daily_member_totals TO retail_producer;
