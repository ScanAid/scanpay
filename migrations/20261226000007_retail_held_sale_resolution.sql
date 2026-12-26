-- retail: how a reviewer resolves a held sale whose id an online sale
-- already uses (`sale_exists`; Phase 3; POS-22; V17, decided by Mwapsam
-- 26 Dec 2026).
--
-- A held sale decided as before is `accepted` or `rejected` with no
-- resolution. One held as `sale_exists` can also be resolved three ways, and
-- the way is recorded here, with the sale it ended up as or was matched to:
--
--   duplicate   the online sale is the same, paid transaction: the hold is
--               closed (status `rejected`, with the reviewer's reason) and
--               nothing is recorded twice; `resolved_sale_id` is that sale.
--   reconciled  the online sale is the same transaction and still open: it
--               is completed with the device's cash (status `accepted`);
--               `resolved_sale_id` is that sale.
--   new_sale    a different transaction: it is accepted as a sale under a
--               new id the server issues (status `accepted`);
--               `resolved_sale_id` is the new sale. The held row keeps the
--               original id and provisional reference.
--
-- A paid sale is never voided by any of these. Columns are filled once, with
-- the decision (the decided-once trigger already refuses any later change),
-- so the trigger is unchanged. retail_producer gains UPDATE on the two new
-- columns only. A held sale decided before this has neither (NULL both); no
-- backfill. Tested by the retail crate's tests/held_sales.rs and
-- crates/infra/db/tests/retail_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.held_sales
    ADD COLUMN resolution text
        CHECK (resolution IN ('duplicate', 'reconciled', 'new_sale')),
    ADD COLUMN resolved_sale_id uuid,
    ADD CONSTRAINT held_sales_resolution_consistent CHECK (
        (resolution IS NULL) = (resolved_sale_id IS NULL)
        AND (resolution IS NULL
             OR status = CASE resolution WHEN 'duplicate' THEN 'rejected' ELSE 'accepted' END)
    ),
    ADD CONSTRAINT held_sales_resolved_sale_fk
        FOREIGN KEY (resolved_sale_id, organization_id)
        REFERENCES retail.pos_sales (id, organization_id);

GRANT UPDATE (resolution, resolved_sale_id) ON retail.held_sales TO retail_producer;
