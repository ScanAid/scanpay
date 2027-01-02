-- retail: the till session an offline sale was made in (Phase 3, slice 2f;
-- POS-22, V17; decided by Mwapsam 27 Dec 2026 and 1 Jan 2027: one cashier's
-- cash never lands on another's).
--
-- Who made an offline sale was worked out from who uploaded it and the
-- device's clock. A clock that runs fast can move a sale into the next
-- cashier's session. The app now names the session itself, and its opener is
-- who made the sale.
--
--   * held_sales and transit_held_ticket_sales gain `till_session_ref`, the
--     session a waiting sale says it was made in. It is a session of the
--     sale's own till and organization (the foreign key), written once: the
--     producer has no UPDATE on it. NULL for an app that doesn't send one,
--     and for every sale held before this: nothing is backfilled.
--   * A sale that named a session that doesn't fit (unknown, another till's,
--     or the time is outside it) waits as `made_by_unverified` and keeps no
--     session, so nobody is taken to have made it. An accepted sale keeps the
--     reason as a flag, like every other reason.
--   * Two small indexes of what still waits at a till, for the check that a
--     cashier's own waiting sales are decided before the till is closed.
--
-- The reasons and flags checks are replaced as in 20261226000008: the one
-- check on each table that names `session_closed` is dropped by its
-- definition and added back with the new value.
-- An older API works on this unchanged. Run it before an API that names
-- sessions (docs/runbooks/deploy-order.md).
-- Tested by crates/infra/db/tests/offline_sale_session_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Why a sale waited.
-- ---------------------------------------------------------------------------

DO $widen$
DECLARE
    old_check text;
    target regclass;
BEGIN
    FOREACH target IN ARRAY ARRAY['retail.held_sales'::regclass,
                                  'retail.offline_sales'::regclass,
                                  'retail.transit_held_ticket_sales'::regclass,
                                  'retail.transit_offline_ticket_sales'::regclass]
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
                                'made_by_unverified', 'sale_exists',
                                'stock_count_unclear']::text[]);

ALTER TABLE retail.offline_sales
    ADD CONSTRAINT offline_sales_flags_check
    CHECK (flags <@ ARRAY['too_old', 'price_changed', 'product_inactive', 'session_closed',
                          'made_by_unverified', 'stock_count_unclear']::text[]);

ALTER TABLE retail.transit_held_ticket_sales
    ADD CONSTRAINT transit_held_ticket_sales_reasons_check
    CHECK (cardinality(reasons) >= 1
           AND reasons <@ ARRAY['too_old', 'fare_changed', 'trip_full', 'seat_taken',
                                'trip_departed', 'trip_cancelled', 'session_closed',
                                'made_by_unverified', 'sale_exists']::text[]);

ALTER TABLE retail.transit_offline_ticket_sales
    ADD CONSTRAINT transit_offline_ticket_sales_flags_check
    CHECK (flags <@ ARRAY['too_old', 'fare_changed', 'trip_full', 'seat_taken',
                          'trip_departed', 'trip_cancelled', 'session_closed',
                          'made_by_unverified']::text[]);

-- ---------------------------------------------------------------------------
-- The session a waiting sale was made in, one of its own till.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.till_sessions
    ADD CONSTRAINT till_sessions_of_a_till UNIQUE (id, organization_id, till_id);

ALTER TABLE retail.held_sales
    ADD COLUMN till_session_ref uuid,
    ADD CONSTRAINT held_sales_session_fkey
        FOREIGN KEY (till_session_ref, organization_id, till_id)
        REFERENCES retail.till_sessions (id, organization_id, till_id),
    ADD CONSTRAINT held_sales_unverified_names_no_session
        CHECK (till_session_ref IS NULL OR NOT reasons @> ARRAY['made_by_unverified']::text[]);

ALTER TABLE retail.transit_held_ticket_sales
    ADD COLUMN till_session_ref uuid,
    ADD CONSTRAINT transit_held_ticket_sales_session_fkey
        FOREIGN KEY (till_session_ref, organization_id, till_id)
        REFERENCES retail.till_sessions (id, organization_id, till_id),
    ADD CONSTRAINT transit_held_ticket_sales_unverified_names_no_session
        CHECK (till_session_ref IS NULL OR NOT reasons @> ARRAY['made_by_unverified']::text[]);

-- What still waits at a till.
CREATE INDEX held_sales_waiting
    ON retail.held_sales (organization_id, till_id) WHERE status = 'held';
CREATE INDEX transit_held_ticket_sales_waiting
    ON retail.transit_held_ticket_sales (organization_id, till_id) WHERE status = 'held';

-- As before, and the session named is one of the things that never change.
CREATE OR REPLACE FUNCTION retail.held_sales_decided_once() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'held' THEN
        RAISE EXCEPTION 'a held sale is decided once' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'held' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a held sale moves to accepted or rejected, its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.organization_id, NEW.sale_id, NEW.device_ref, NEW.till_id, NEW.synced_by_user_id,
        NEW.cashier_session_ref, NEW.provisional_ref, NEW.made_at, NEW.held_at, NEW.reasons,
        NEW.currency, NEW.lines, NEW.payable_minor, NEW.cash_received_minor, NEW.change_minor,
        NEW.till_session_ref)
       IS DISTINCT FROM
       (OLD.organization_id, OLD.sale_id, OLD.device_ref, OLD.till_id, OLD.synced_by_user_id,
        OLD.cashier_session_ref, OLD.provisional_ref, OLD.made_at, OLD.held_at, OLD.reasons,
        OLD.currency, OLD.lines, OLD.payable_minor, OLD.cash_received_minor, OLD.change_minor,
        OLD.till_session_ref)
    THEN
        RAISE EXCEPTION 'only a held sale''s decision changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
