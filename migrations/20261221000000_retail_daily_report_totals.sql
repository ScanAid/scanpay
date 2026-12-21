-- retail's report read models (Phase 2; POS-17; 05 §4: reports come from
-- read models, never from scans of the live tables): what each member and
-- each product did on one day. The Retail product's reporting contract only;
-- another industry module brings its own (04 §8.4).
--
-- Filled by the worker, never by a request: retail's consumers of
-- `pos_sale.completed`, `return.authorized` and `cash_refund.executed` each
-- add one event's figures once (a system command keyed by the event id). So
-- the totals can trail the sales by the worker's delay, and are rebuilt from
-- the sales, returns and refunds if ever wrong; they are not financial
-- records.
--
-- A day is a calendar day in Africa/Lusaka. A sale counts on the day it was
-- completed, a return on the day it was authorized, a refund on the day it
-- was paid out, so a day's figures never change because of a later return.
-- A member's figures are the sales they tendered, the returns they recorded
-- and the refunds they paid out.
--
-- Nothing recorded before this migration is counted: only staging test data
-- exists. No branch column until U6 is decided. No tax (V23), cash only
-- (V25). Tested by crates/infra/db/tests/report_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.daily_member_totals (
    organization_id uuid NOT NULL,
    day             date NOT NULL,
    currency        char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    user_ref        uuid NOT NULL,
    sales_count     bigint NOT NULL DEFAULT 0 CHECK (sales_count >= 0),
    sales_minor     bigint NOT NULL DEFAULT 0 CHECK (sales_minor >= 0),
    returns_count   bigint NOT NULL DEFAULT 0 CHECK (returns_count >= 0),
    returns_minor   bigint NOT NULL DEFAULT 0 CHECK (returns_minor >= 0),
    refunds_count   bigint NOT NULL DEFAULT 0 CHECK (refunds_count >= 0),
    refunds_minor   bigint NOT NULL DEFAULT 0 CHECK (refunds_minor >= 0),
    PRIMARY KEY (organization_id, day, currency, user_ref)
);

CREATE TABLE retail.daily_product_totals (
    organization_id   uuid NOT NULL,
    day               date NOT NULL,
    currency          char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    product_ref       uuid NOT NULL,
    quantity_sold     bigint NOT NULL DEFAULT 0 CHECK (quantity_sold >= 0),
    sales_minor       bigint NOT NULL DEFAULT 0 CHECK (sales_minor >= 0),
    quantity_returned bigint NOT NULL DEFAULT 0 CHECK (quantity_returned >= 0),
    returns_minor     bigint NOT NULL DEFAULT 0 CHECK (returns_minor >= 0),
    PRIMARY KEY (organization_id, day, currency, product_ref),
    FOREIGN KEY (product_ref, organization_id) REFERENCES retail.products (id, organization_id)
);

-- ---------------------------------------------------------------------------
-- Isolation and grants. A row's key never changes and rows are never deleted.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.daily_member_totals ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.daily_member_totals FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.daily_product_totals ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.daily_product_totals FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.daily_member_totals TO retail_producer;
GRANT UPDATE (sales_count, sales_minor, returns_count, returns_minor, refunds_count, refunds_minor)
    ON retail.daily_member_totals TO retail_producer;
GRANT SELECT, INSERT ON retail.daily_product_totals TO retail_producer;
GRANT UPDATE (quantity_sold, sales_minor, quantity_returned, returns_minor)
    ON retail.daily_product_totals TO retail_producer;

CREATE POLICY own_organization ON retail.daily_member_totals TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.daily_product_totals TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
