-- retail.pos_sales.customer_ref (04 §8.4; V24, decided by Mwapsam 24 Dec 2026):
-- a sale may name the customer it was made for. The column holds the id only,
-- never a name or phone, and there is no foreign key across schemas (04 §8.4):
-- the command checks the customer through commerce.customer_v1. It is set when
-- the sale is created and never changes: it is not in the producer's UPDATE
-- grant. NULL is a walk-in sale. Erasing a customer leaves the link in place;
-- the customer's record then reads "Erased customer".
-- Tested by crates/infra/db/tests/sales_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.pos_sales ADD COLUMN customer_ref uuid;

-- A customer's purchase history: their sales, newest first.
CREATE INDEX pos_sales_by_customer
    ON retail.pos_sales (organization_id, customer_ref, created_at DESC, id DESC)
    WHERE customer_ref IS NOT NULL;
