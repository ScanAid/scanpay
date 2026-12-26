-- retail.restaurant_orders and retail.restaurant_order_lines (04 §8.4; V5,
-- decided by Mwapsam 26 Dec 2026): an open order is the work, a bill (a later
-- slice) is the money. An order is opened at a till in an open till session,
-- at one table or none (takeaway), and ends here only by being cancelled with
-- a reason; billing, kitchen tickets and modifiers are later slices.
--   * The order id is device-generated (UUID v7) and is its own idempotency
--     key, as a sale id is. The call number (1, 2, 3 ...) is the server's, per
--     till session, for staff to call out; it is not a receipt number.
--   * A table has at most one open order; a takeaway order has no table and
--     is not limited.
--   * Lines are never edited or deleted (R3): each add, quantity change or
--     removal is a new record in `restaurant_order_lines`, with who and when,
--     and the price and name kept as they were when the line was added.
--   * No cross-schema key (04 §8.4): the command checks the product and the
--     product setting. The product check (`product_not_enabled`) is the
--     command's, through organization_product_v1.
-- Tested by crates/infra/db/tests/restaurant_order_tables.rs and
-- crates/domains/retail/tests/restaurant_orders.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.restaurant_orders (
    id                   uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id      uuid NOT NULL,
    till_session_id      uuid NOT NULL,
    table_id             uuid,
    call_number          integer NOT NULL CHECK (call_number BETWEEN 1 AND 99999),
    created_by_user_id   uuid NOT NULL,
    device_ref           uuid,
    cashier_session_ref  uuid,
    status               text NOT NULL CHECK (status IN ('open', 'cancelled')),
    created_at           timestamptz NOT NULL,
    cancel_reason        text CHECK (cancel_reason IS NULL
                                     OR (char_length(cancel_reason) BETWEEN 1 AND 200
                                         AND cancel_reason = btrim(cancel_reason))),
    cancelled_by_user_id uuid,
    cancelled_at         timestamptz,
    version              integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    FOREIGN KEY (organization_id, table_id)
        REFERENCES retail.restaurant_tables (organization_id, id),
    -- A cancelled order says why, who and when; an open one says none of it.
    CHECK ((status = 'cancelled') = (cancel_reason IS NOT NULL)),
    CHECK ((status = 'cancelled') = (cancelled_by_user_id IS NOT NULL)),
    CHECK ((status = 'cancelled') = (cancelled_at IS NOT NULL))
);

-- A call number is used once in its till session.
CREATE UNIQUE INDEX restaurant_orders_call_number
    ON retail.restaurant_orders (organization_id, till_session_id, call_number);
-- A table has at most one open order. A cancelled order frees it.
CREATE UNIQUE INDEX restaurant_orders_one_open_per_table
    ON retail.restaurant_orders (organization_id, table_id)
    WHERE status = 'open' AND table_id IS NOT NULL;
-- A till session's open orders (a session cannot close with one).
CREATE INDEX restaurant_orders_open_by_session
    ON retail.restaurant_orders (organization_id, till_session_id)
    WHERE status = 'open';

ALTER TABLE retail.restaurant_orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_orders FORCE ROW LEVEL SECURITY;

-- An order is opened and cancelled: never deleted, never moved to another
-- table, session or call number, and its opener never changes.
GRANT SELECT, INSERT ON retail.restaurant_orders TO retail_producer;
GRANT UPDATE (status, cancel_reason, cancelled_by_user_id, cancelled_at, version)
    ON retail.restaurant_orders TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_orders TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Cancelling is final: a cancelled order never changes again.
CREATE FUNCTION retail.restaurant_orders_cancelled_is_final() RETURNS trigger
    LANGUAGE plpgsql AS $fn$
BEGIN
    IF OLD.status = 'cancelled' THEN
        RAISE EXCEPTION 'a cancelled order never changes'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$fn$;

CREATE TRIGGER cancelled_is_final BEFORE UPDATE ON retail.restaurant_orders
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_orders_cancelled_is_final();

-- ---------------------------------------------------------------------------
-- Order lines: an append-only record of what was added, changed or removed.
-- `line_no` names a line within its order; `seq` orders the records. An `add`
-- keeps the product, its name and the catalogue price at that moment (V4a); a
-- `set_quantity` or `remove` refers to its line by `line_no` and repeats what
-- the line was, so each record reads on its own.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_order_lines (
    organization_id     uuid NOT NULL,
    order_id            uuid NOT NULL,
    seq                 integer NOT NULL CHECK (seq > 0),
    line_no             smallint NOT NULL CHECK (line_no BETWEEN 1 AND 1000),
    action              text NOT NULL CHECK (action IN ('add', 'set_quantity', 'remove')),
    product_ref         uuid NOT NULL,
    product_name        text NOT NULL CHECK (char_length(product_name) BETWEEN 1 AND 200),
    unit_price_minor    bigint NOT NULL CHECK (unit_price_minor BETWEEN 1 AND 100000000),
    quantity            integer,
    recorded_by_user_id uuid NOT NULL,
    device_ref          uuid,
    cashier_session_ref uuid,
    recorded_at         timestamptz NOT NULL,
    PRIMARY KEY (organization_id, order_id, seq),
    FOREIGN KEY (organization_id, order_id)
        REFERENCES retail.restaurant_orders (organization_id, id),
    FOREIGN KEY (product_ref, organization_id)
        REFERENCES retail.products (id, organization_id),
    -- A removal has no quantity; an add or a change has one, 1 to 9999.
    CHECK ((action = 'remove') = (quantity IS NULL)),
    CHECK (quantity IS NULL OR quantity BETWEEN 1 AND 9999)
);

ALTER TABLE retail.restaurant_order_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_order_lines FORCE ROW LEVEL SECURITY;

-- Records are only ever added.
GRANT SELECT, INSERT ON retail.restaurant_order_lines TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_order_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- No record is added to an order that is not open.
CREATE FUNCTION retail.restaurant_order_lines_order_is_open() RETURNS trigger
    LANGUAGE plpgsql AS $fn$
DECLARE
    current_status text;
BEGIN
    SELECT status INTO current_status
      FROM retail.restaurant_orders
     WHERE organization_id = NEW.organization_id AND id = NEW.order_id;
    IF current_status IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'an order takes lines only while it is open'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$fn$;

CREATE TRIGGER order_is_open BEFORE INSERT ON retail.restaurant_order_lines
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_order_lines_order_is_open();
