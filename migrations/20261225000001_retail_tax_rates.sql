-- retail.tax_rates and the tax a sale keeps (04 §8.4; V23, decided by Mwapsam
-- 25 Dec 2026, half-up rounding the same day). Prices already include tax.
-- An organization has one percentage rate at a time, set by the Owner with a
-- start time; each change is a new row, never an edit, and the rate in force
-- is the row with the latest `effective_from` that has started (a later
-- created row wins a tie). The rate is held in basis points: 1600 is 16.00%.
-- Scanpay supplies no rate.
-- Tested by crates/infra/db/tests/sales_tables.rs and retail_tables.rs.
--
-- A sale snapshots the rate in force when it is created, and the tax part of
-- its payable amount, rounded half up:
--   tax = floor((payable * bp * 2 + (10000 + bp)) / (2 * (10000 + bp)))
-- The database checks that formula, so no code path can store another split.
-- Both columns are NULL for a sale made with no rate set (no breakdown), and
-- for every sale that exists before this migration. They are set at creation
-- and are not in the producer's UPDATE grant, so they never change.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.tax_rates (
    id                 uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id    uuid NOT NULL,
    rate_bp            smallint NOT NULL CHECK (rate_bp BETWEEN 0 AND 10000),
    effective_from     timestamptz NOT NULL,
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    PRIMARY KEY (organization_id, id)
);
-- The rate in force: the latest start that has passed, a later row winning a tie.
CREATE INDEX tax_rates_in_force
    ON retail.tax_rates (organization_id, effective_from DESC, created_at DESC, id DESC);

ALTER TABLE retail.pos_sales
    ADD COLUMN tax_rate_bp smallint,
    ADD COLUMN tax_minor bigint,
    ADD CONSTRAINT pos_sales_tax_split CHECK (
        (tax_rate_bp IS NULL) = (tax_minor IS NULL)
        AND (tax_rate_bp IS NULL OR (
            tax_rate_bp BETWEEN 0 AND 10000
            AND tax_minor = (payable_minor * tax_rate_bp * 2 + (10000 + tax_rate_bp))
                            / (2 * (10000 + tax_rate_bp))
        ))
    );

ALTER TABLE retail.tax_rates ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.tax_rates FORCE ROW LEVEL SECURITY;

-- Rates are only ever added: no UPDATE, no DELETE.
GRANT SELECT, INSERT ON retail.tax_rates TO retail_producer;

CREATE POLICY own_organization ON retail.tax_rates TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
