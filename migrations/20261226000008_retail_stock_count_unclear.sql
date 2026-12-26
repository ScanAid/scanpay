-- retail: an offline sale a stock count may already cover waits for a person
-- (Phase 3; POS-22, POS-13; V17, decided by Mwapsam 26 Dec 2026).
--
-- A product's opening count is stamped with when it was *recorded*, not
-- when the shelf was counted. An offline sale made before that moment may or
-- may not be in the count, so skipping its units on the recording time alone
-- (migration 20261226000005) could understate stock without anyone seeing.
-- Instead:
--
-- 1. held_sales.reasons (and offline_sales.flags, the reasons an accepted
--    sale waited for) may now include `stock_count_unclear`: the sale was
--    made before the latest opening count of a tracked product it sells.
--    The sale is held whole; its stock is untouched until a reviewer
--    decides, at accept or resolve, whether the count already holds it
--    (`skip`) or not (`deduct`).
--
-- 2. stock_skips gains `decided_by_user_id`, the reviewer who said the count
--    already held the units. It is NULL only for a skip recorded by the
--    earlier automatic rule, which this migration replaces: no skip is made
--    without a person any more. The table stays insert-only.
--
-- The reasons and flags checks are replaced by dropping the one check on
-- each table that names `session_closed` (found by its definition, as in
-- 20261226000005) and adding it back with the new value. No backfill: no
-- sale was held for this before, and no existing row changes. Tested by the
-- retail crate's tests/offline_sales.rs and tests/held_sales.rs and
-- crates/infra/db/tests/stock_tables.rs.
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
    target regclass;
BEGIN
    FOREACH target IN ARRAY ARRAY['retail.held_sales'::regclass, 'retail.offline_sales'::regclass]
    LOOP
        FOR old_check IN
            SELECT conname FROM pg_constraint
            WHERE conrelid = target
              AND contype = 'c'
              AND pg_get_constraintdef(oid) LIKE '%session_closed%'
        LOOP
            EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', target, old_check);
        END LOOP;
    END LOOP;
END
$widen$;

ALTER TABLE retail.held_sales
    ADD CONSTRAINT held_sales_reasons_check
    CHECK (cardinality(reasons) >= 1
           AND reasons <@ ARRAY['too_old', 'price_changed', 'product_inactive', 'session_closed',
                                'sale_exists', 'stock_count_unclear']::text[]);

ALTER TABLE retail.offline_sales
    ADD CONSTRAINT offline_sales_flags_check
    CHECK (flags <@ ARRAY['too_old', 'price_changed', 'product_inactive', 'session_closed',
                          'stock_count_unclear']::text[]);

ALTER TABLE retail.stock_skips ADD COLUMN decided_by_user_id uuid;
