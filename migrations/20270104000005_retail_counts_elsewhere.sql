-- A count of a disconnected till's drawer (slice 2c; Mwapsam, 2 Jan 2027) is
-- made in no cashier session of that till: by an Owner or Manager at another
-- till or on their own phone. Its `cashier_session_ref` is null, so it is never
-- put down to the cashier signed in at the other till; `counted_by_user_id` and
-- the audit record say who counted and where. Existing rows are unchanged.
-- Tested by crates/domains/retail/tests/disconnected_tills.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.till_session_counts ALTER COLUMN cashier_session_ref DROP NOT NULL;
