-- Slice 2d (decided by Mwapsam 27 Dec 2026): a receipt keeps the business
-- name, TPIN, branch phone and branch address in force when it was issued, so
-- a reprint never changes. `receipt_shops` holds them by receipt number, for
-- Retail's sales, Restaurant's bills and bill shares and Transit's ticket
-- sales alike: all three take their numbers from the till's one series, so a
-- number names one receipt in an organization.
--
-- Receipts issued before this have no row and show those details empty
-- (decided by Mwapsam 2 Jan 2027): today's are never passed off as theirs.
-- Insert only: nothing may change or delete a row (R3). No table that
-- exists is changed.
-- Tested by crates/infra/db/tests/receipt_shop_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.receipt_shops (
    organization_id uuid NOT NULL,
    number          text NOT NULL CHECK (number ~ '^[A-Z0-9]{1,8}-[A-Z0-9]{1,8}-[0-9]{6,19}$'),
    till_id         uuid NOT NULL,
    branch_ref      uuid NOT NULL,
    business_name   text NOT NULL,
    tpin            text,
    branch_phone    text,
    branch_address  text,
    recorded_at     timestamptz NOT NULL,
    PRIMARY KEY (organization_id, number),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

ALTER TABLE retail.receipt_shops ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.receipt_shops FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.receipt_shops TO retail_producer;

CREATE POLICY own_organization ON retail.receipt_shops TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
