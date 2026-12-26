-- retail: two follow-ups to the offline review queue (Phase 3; POS-22, POS-23,
-- POS-13; V17 as decided by Mwapsam 25 Dec 2026, and his decisions of
-- 26 Dec 2026 on a code review of the sync path).
--
-- 1. A held sale may now wait for a reason of `sale_exists`: a device synced
--    a sale whose id an online sale already uses (for example the answer to
--    `POST /v1/sales` was lost, and the cashier finished the sale offline
--    under the same id). It is held whole, never overwriting the online
--    sale; held_sales keeps its own row under the same id, so both exist. It
--    cannot be accepted over the existing sale (the command refuses
--    `sale_exists`); a reviewer who finds a duplicate rejects it.
--    held_sales.reasons is widened to allow it. offline_sales.flags is not:
--    a sale with this reason is never accepted.
--
-- 2. stock_skips: an offline sale made before a product's latest opening
--    count is not taken out of stock again when it syncs (the count was taken
--    after the units had left the shelf). The units are skipped, and this
--    insert-only table keeps the decision per sale and product: how many
--    units, when the device made the sale and when the count was recorded.
--    retail_producer holds SELECT and INSERT only; row-level security is
--    forced. The financial record of the sale is unchanged.
--
-- No backfill: no sale was held or skipped before this. Tested by the retail
-- crate's tests/offline_sales.rs and tests/held_sales.rs and
-- crates/infra/db/tests/retail_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

DO $widen$
DECLARE
    old_check text;
BEGIN
    FOR old_check IN
        SELECT conname FROM pg_constraint
        WHERE conrelid = 'retail.held_sales'::regclass
          AND contype = 'c'
          AND pg_get_constraintdef(oid) LIKE '%session_closed%'
    LOOP
        EXECUTE format('ALTER TABLE retail.held_sales DROP CONSTRAINT %I', old_check);
    END LOOP;
END
$widen$;

ALTER TABLE retail.held_sales
    ADD CONSTRAINT held_sales_reasons_check
    CHECK (cardinality(reasons) >= 1
           AND reasons <@ ARRAY['too_old', 'price_changed', 'product_inactive', 'session_closed',
                                'sale_exists']::text[]);

CREATE TABLE retail.stock_skips (
    organization_id  uuid NOT NULL,
    sale_id          uuid NOT NULL,
    product_id       uuid NOT NULL,
    quantity         bigint NOT NULL CHECK (quantity > 0),
    made_at          timestamptz NOT NULL,
    counted_at       timestamptz NOT NULL,
    recorded_at      timestamptz NOT NULL,
    PRIMARY KEY (organization_id, sale_id, product_id),
    CHECK (counted_at > made_at),
    FOREIGN KEY (sale_id, organization_id) REFERENCES retail.pos_sales (id, organization_id)
);

ALTER TABLE retail.stock_skips ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.stock_skips FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.stock_skips TO retail_producer;

CREATE POLICY own_organization ON retail.stock_skips TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
