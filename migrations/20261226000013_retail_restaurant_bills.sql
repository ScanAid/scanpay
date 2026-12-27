-- retail.restaurant_bills, restaurant_bill_lines and restaurant_bill_tenders
-- (04 §8.4; V5, decided by Mwapsam 26 Dec 2026; this slice chosen the same
-- day: one whole-order bill, tenders as a sale's, receipt numbers from the
-- till's one series, a void by the producer or `till.manage`, reports later).
-- An order is the work and a bill is the money:
--   * A bill is produced from an open order and freezes its live lines, their
--     prices and the tax in force (V23) into `restaurant_bill_lines`. The
--     order becomes `billed` and takes no more lines.
--   * Tenders attach to the bill, by a sale's rules (V25). The tender that
--     covers it makes it `paid` in the same transaction, with its receipt
--     number from the till's counter (the same series as sales, V28), and
--     the order `closed`.
--   * Before any tender a bill can be `voided` with a reason, which reopens
--     the order. Paid and voided are final. One live bill an order (split
--     bills are a later slice).
--   * A bill's cash enters the till session as one `bill_in` movement, the
--     cash kept (received less change), so cash-up counts it unchanged.
--   * A paid bill's tracked products leave stock as `bill` movements, exactly
--     its units, once each, as a completed sale's do.
-- This extends two shared records (cash and stock movements) with Restaurant
-- kinds; it does not change Retail's sale lifecycle (04 §8.4).
-- Tested by crates/infra/db/tests/restaurant_bill_tables.rs and
-- crates/domains/retail/tests/restaurant_bills.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Bills.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bills (
    id                  uuid NOT NULL,
    organization_id     uuid NOT NULL,
    order_id            uuid NOT NULL,
    till_session_id     uuid NOT NULL,
    till_id             uuid NOT NULL,
    status              text NOT NULL CHECK (status IN ('open', 'paid', 'voided')),
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    total_minor         bigint NOT NULL CHECK (total_minor BETWEEN 1 AND 1000000000),
    tax_rate_bp         smallint,
    tax_minor           bigint,
    receipt_number      text CHECK (receipt_number ~ '^[A-Z0-9]{1,8}-[A-Z0-9]{1,8}-[0-9]{6,19}$'),
    completed_at        timestamptz,
    produced_by_user_id uuid NOT NULL,
    device_ref          uuid,
    cashier_session_ref uuid,
    produced_at         timestamptz NOT NULL,
    void_reason         text CHECK (void_reason IS NULL
                                    OR (char_length(void_reason) BETWEEN 1 AND 200
                                        AND void_reason = btrim(void_reason))),
    voided_by_user_id   uuid,
    voided_at           timestamptz,
    version             integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, order_id)
        REFERENCES retail.restaurant_orders (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id),
    -- The tax part, as a sale keeps it (V23: prices include tax, half up).
    CHECK ((tax_rate_bp IS NULL) = (tax_minor IS NULL)),
    CHECK (tax_rate_bp IS NULL OR (
        tax_rate_bp BETWEEN 0 AND 10000
        AND tax_minor = (total_minor * tax_rate_bp * 2 + (10000 + tax_rate_bp))
                        / (2 * (10000 + tax_rate_bp)))),
    -- A paid bill has its receipt number and when; an open or voided one none.
    CHECK ((status = 'paid') = (receipt_number IS NOT NULL)),
    CHECK ((status = 'paid') = (completed_at IS NOT NULL)),
    -- A voided bill says why, who and when; the others say none of it.
    CHECK ((status = 'voided') = (void_reason IS NOT NULL)),
    CHECK ((status = 'voided') = (voided_by_user_id IS NOT NULL)),
    CHECK ((status = 'voided') = (voided_at IS NOT NULL))
);

-- One live bill an order; a voided one frees the order for the next.
CREATE UNIQUE INDEX restaurant_bills_one_live_per_order
    ON retail.restaurant_bills (organization_id, order_id) WHERE status <> 'voided';
-- A receipt number is used once in the organization.
CREATE UNIQUE INDEX restaurant_bills_receipt_number
    ON retail.restaurant_bills (organization_id, receipt_number)
    WHERE receipt_number IS NOT NULL;
-- A till session's unpaid bills (a session cannot close with one).
CREATE INDEX restaurant_bills_open_by_session
    ON retail.restaurant_bills (organization_id, till_session_id) WHERE status = 'open';

ALTER TABLE retail.restaurant_bills ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bills FORCE ROW LEVEL SECURITY;

-- A bill is produced, then paid or voided: never deleted, and what it
-- charged never changes.
GRANT SELECT, INSERT ON retail.restaurant_bills TO retail_producer;
GRANT UPDATE (status, receipt_number, completed_at, void_reason, voided_by_user_id, voided_at,
              version)
    ON retail.restaurant_bills TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bills TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- Bill lines: the order's live lines as they were when the bill was
-- produced. Written only with their bill.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bill_lines (
    organization_id  uuid NOT NULL,
    bill_id          uuid NOT NULL,
    line_no          smallint NOT NULL CHECK (line_no BETWEEN 1 AND 1000),
    product_ref      uuid NOT NULL,
    product_name     text NOT NULL CHECK (char_length(product_name) BETWEEN 1 AND 200),
    unit_price_minor bigint NOT NULL CHECK (unit_price_minor BETWEEN 1 AND 100000000),
    quantity         integer NOT NULL CHECK (quantity BETWEEN 1 AND 9999),
    line_total_minor bigint NOT NULL,
    PRIMARY KEY (organization_id, bill_id, line_no),
    FOREIGN KEY (organization_id, bill_id)
        REFERENCES retail.restaurant_bills (organization_id, id),
    FOREIGN KEY (product_ref, organization_id)
        REFERENCES retail.products (id, organization_id),
    CHECK (line_total_minor = unit_price_minor * quantity)
);

ALTER TABLE retail.restaurant_bill_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_lines FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.restaurant_bill_lines TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bill_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A line joins only an open bill. Lines are frozen with their bill: one
-- added later would break the total checked at commit below.
CREATE FUNCTION retail.restaurant_bill_lines_with_their_bill() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill_status text;
BEGIN
    SELECT b.status INTO bill_status
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id;
    IF bill_status IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'bill %: its lines are written when it is produced', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_lines_with_their_bill() FROM PUBLIC;

CREATE TRIGGER with_their_bill BEFORE INSERT ON retail.restaurant_bill_lines
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_lines_with_their_bill();

-- At commit, a produced bill has lines and they add up to its total.
CREATE FUNCTION retail.restaurant_bill_lines_match_total() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill  uuid;
    total bigint;
    lines numeric;
BEGIN
    -- Only the branch taken reads its field, so each table names its own.
    IF TG_TABLE_NAME = 'restaurant_bills' THEN
        bill := NEW.id;
    ELSE
        bill := NEW.bill_id;
    END IF;
    SELECT b.total_minor INTO total FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = bill;
    SELECT sum(l.line_total_minor) INTO lines FROM retail.restaurant_bill_lines l
     WHERE l.organization_id = NEW.organization_id AND l.bill_id = bill;
    IF lines IS DISTINCT FROM total THEN
        RAISE EXCEPTION 'bill %: its lines add up to its total', bill
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_lines_match_total() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER lines_match_total AFTER INSERT ON retail.restaurant_bills
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_lines_match_total();
CREATE CONSTRAINT TRIGGER lines_match_total AFTER INSERT ON retail.restaurant_bill_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_lines_match_total();

-- ---------------------------------------------------------------------------
-- Bill tenders: a sale's tender shape (V25), attached to a bill.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bill_tenders (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    bill_id             uuid NOT NULL,
    origin              text NOT NULL CHECK (origin IN ('cash', 'recorded_external')),
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor        bigint NOT NULL CHECK (amount_minor > 0),
    cash_received_minor bigint NOT NULL,
    change_minor        bigint NOT NULL CHECK (change_minor >= 0),
    method              text,
    reference           text,
    recorded_by_user_id uuid NOT NULL,
    recorded_at         timestamptz NOT NULL,
    FOREIGN KEY (organization_id, bill_id)
        REFERENCES retail.restaurant_bills (organization_id, id),
    CHECK (
        (origin = 'cash'
            AND method IS NULL AND reference IS NULL
            AND cash_received_minor = amount_minor + change_minor)
        OR
        (origin = 'recorded_external'
            AND method IS NOT NULL
            AND method IN ('mobile_money', 'card', 'bank_transfer', 'other')
            AND cash_received_minor = 0 AND change_minor = 0
            AND (reference IS NULL
                 OR (char_length(reference) BETWEEN 1 AND 64 AND reference !~ '[[:cntrl:]]')))
    )
);
CREATE INDEX restaurant_bill_tenders_by_bill
    ON retail.restaurant_bill_tenders (organization_id, bill_id);

ALTER TABLE retail.restaurant_bill_tenders ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_tenders FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.restaurant_bill_tenders TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bill_tenders TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A tender joins an open bill, in its currency, never past its total, and a
-- bill takes at most 10.
CREATE FUNCTION retail.restaurant_bill_tenders_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill_status   text;
    bill_currency text;
    bill_total    bigint;
    applied       numeric;
    held          bigint;
BEGIN
    SELECT b.status, b.currency, b.total_minor INTO bill_status, bill_currency, bill_total
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id
       FOR UPDATE;
    IF bill_status IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'bill % is not open', NEW.bill_id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.currency <> bill_currency THEN
        RAISE EXCEPTION 'a tender is in its bill''s currency' USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0), count(*) INTO applied, held
      FROM retail.restaurant_bill_tenders t
     WHERE t.organization_id = NEW.organization_id AND t.bill_id = NEW.bill_id;
    IF applied + NEW.amount_minor > bill_total THEN
        RAISE EXCEPTION 'bill %: its tenders can''t add up to more than it charges', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF held >= 10 THEN
        RAISE EXCEPTION 'bill %: a bill takes at most 10 tenders', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_tenders_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.restaurant_bill_tenders
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_tenders_fit();

-- At commit, a bill its tenders cover is paid.
CREATE FUNCTION retail.restaurant_bill_covered_is_paid() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM retail.restaurant_bills b
                WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id
                  AND b.status = 'open'
                  AND b.total_minor = (SELECT coalesce(sum(t.amount_minor), 0)
                                         FROM retail.restaurant_bill_tenders t
                                        WHERE t.organization_id = b.organization_id
                                          AND t.bill_id = b.id)) THEN
        RAISE EXCEPTION 'bill % is covered by its tenders and must be paid with its receipt',
            NEW.bill_id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_covered_is_paid() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER covered_is_paid AFTER INSERT ON retail.restaurant_bill_tenders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_covered_is_paid();

-- A bill moves from open to paid (its tenders cover it exactly) or to voided
-- (it holds no tender); paid and voided are final.
CREATE FUNCTION retail.restaurant_bills_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    applied numeric;
    held    bigint;
BEGIN
    IF OLD.status <> 'open' THEN
        RAISE EXCEPTION 'bill % is %', OLD.id, OLD.status USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0), count(*) INTO applied, held
      FROM retail.restaurant_bill_tenders t
     WHERE t.organization_id = OLD.organization_id AND t.bill_id = OLD.id;
    IF NEW.status = 'paid' THEN
        IF applied <> OLD.total_minor THEN
            RAISE EXCEPTION 'bill %: its tenders must cover it exactly', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.status = 'voided' THEN
        IF held <> 0 THEN
            RAISE EXCEPTION 'bill %: a bill with a tender can''t be voided', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        RAISE EXCEPTION 'a bill cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a bill change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bills_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.restaurant_bills
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bills_transition();

-- ---------------------------------------------------------------------------
-- Orders: `billed` while their bill is unpaid, `closed` once it is paid.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.restaurant_orders DROP CONSTRAINT restaurant_orders_status_check;
ALTER TABLE retail.restaurant_orders
    ADD CONSTRAINT restaurant_orders_status_check
        CHECK (status IN ('open', 'billed', 'closed', 'cancelled'));

-- A billed order still holds its table until its bill is paid or voided.
DROP INDEX retail.restaurant_orders_one_open_per_table;
CREATE UNIQUE INDEX restaurant_orders_one_live_per_table
    ON retail.restaurant_orders (organization_id, table_id)
    WHERE status IN ('open', 'billed') AND table_id IS NOT NULL;

-- An order moves open → billed (with an open bill), billed → open (its bill
-- voided), billed → closed (its bill paid) or open → cancelled; closed and
-- cancelled are final. This replaces the trigger that only kept cancelled
-- final.
DROP TRIGGER cancelled_is_final ON retail.restaurant_orders;
DROP FUNCTION retail.restaurant_orders_cancelled_is_final();

CREATE FUNCTION retail.restaurant_orders_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill_status text;
BEGIN
    SELECT b.status INTO bill_status FROM retail.restaurant_bills b
     WHERE b.organization_id = OLD.organization_id AND b.order_id = OLD.id
       AND b.status <> 'voided';
    IF OLD.status = NEW.status THEN
        RAISE EXCEPTION 'order %: a change moves its status', OLD.id
            USING ERRCODE = 'check_violation';
    ELSIF OLD.status = 'open' AND NEW.status = 'billed' THEN
        IF bill_status IS DISTINCT FROM 'open' THEN
            RAISE EXCEPTION 'order %: billed needs its open bill', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF OLD.status = 'billed' AND NEW.status = 'open' THEN
        IF bill_status IS NOT NULL THEN
            RAISE EXCEPTION 'order %: it reopens only when its bill is voided', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF OLD.status = 'billed' AND NEW.status = 'closed' THEN
        IF bill_status IS DISTINCT FROM 'paid' THEN
            RAISE EXCEPTION 'order %: it closes only when its bill is paid', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NOT (OLD.status = 'open' AND NEW.status = 'cancelled') THEN
        RAISE EXCEPTION 'an order cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'an order change moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_orders_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.restaurant_orders
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_orders_transition();

-- ---------------------------------------------------------------------------
-- Cash: a bill's cash kept, one movement a cash tender.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.cash_movements DROP CONSTRAINT cash_movements_kind_check;
ALTER TABLE retail.cash_movements
    ADD CONSTRAINT cash_movements_kind_check
        CHECK (kind IN ('float_in', 'sale_in', 'change_out', 'refund_out', 'abandon_out',
                        'bill_in'));

-- ---------------------------------------------------------------------------
-- Stock: a paid bill's tracked products leave stock as `bill` movements.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.stock_movements ADD COLUMN bill_id uuid;
ALTER TABLE retail.stock_movements
    ADD CONSTRAINT stock_movements_bill_fkey FOREIGN KEY (organization_id, bill_id)
        REFERENCES retail.restaurant_bills (organization_id, id);

-- The kind list and the per-kind quantity rule are replaced to add `bill`.
-- The quantity rule was declared without a name, so it is found by what it
-- says.
ALTER TABLE retail.stock_movements DROP CONSTRAINT stock_movements_kind_check;
DO $drop$
DECLARE
    rule text;
BEGIN
    SELECT c.conname INTO STRICT rule
      FROM pg_constraint c
     WHERE c.conrelid = 'retail.stock_movements'::regclass AND c.contype = 'c'
       AND pg_get_constraintdef(c.oid) LIKE '%opening_count%'
       AND pg_get_constraintdef(c.oid) LIKE '%CASE%';
    EXECUTE format('ALTER TABLE retail.stock_movements DROP CONSTRAINT %I', rule);
END
$drop$;

ALTER TABLE retail.stock_movements
    ADD CONSTRAINT stock_movements_kind_check
        CHECK (kind IN ('opening_count', 'received', 'adjustment', 'sale', 'return', 'bill')),
    ADD CONSTRAINT stock_movements_bill_check CHECK ((kind = 'bill') = (bill_id IS NOT NULL)),
    ADD CONSTRAINT stock_movements_quantity_check CHECK (CASE kind
               WHEN 'opening_count' THEN on_hand_after BETWEEN 0 AND 1000000
               WHEN 'received'      THEN quantity BETWEEN 1 AND 1000000
               WHEN 'adjustment'    THEN quantity <> 0 AND quantity BETWEEN -1000000 AND 1000000
               WHEN 'sale'          THEN quantity < 0
               WHEN 'bill'          THEN quantity < 0
               ELSE quantity > 0
           END);

-- A bill moves a product once.
CREATE UNIQUE INDEX stock_movements_once_per_bill
    ON retail.stock_movements (organization_id, bill_id, product_id) WHERE bill_id IS NOT NULL;

-- As before, and a `bill` movement is exactly what its paid bill sold.
CREATE OR REPLACE FUNCTION retail.stock_movements_continue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    level retail.stock_levels%ROWTYPE;
    prior bigint;
    units bigint;
BEGIN
    SELECT * INTO level FROM retail.stock_levels l
     WHERE l.organization_id = NEW.organization_id AND l.product_id = NEW.product_id;
    IF NOT FOUND THEN
        RETURN NEW; -- the foreign key refuses it
    END IF;
    IF NOT level.tracked OR level.last_seq <> NEW.seq OR level.on_hand <> NEW.on_hand_after THEN
        RAISE EXCEPTION 'product %: a movement matches its tracked level', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.seq = 1 THEN
        prior := 0;
        IF NEW.kind <> 'opening_count' THEN
            RAISE EXCEPTION 'product %: stock starts with an opening count', NEW.product_id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        SELECT m.on_hand_after INTO prior FROM retail.stock_movements m
         WHERE m.organization_id = NEW.organization_id AND m.product_id = NEW.product_id
           AND m.seq = NEW.seq - 1;
    END IF;
    IF prior IS NULL OR prior + NEW.quantity <> NEW.on_hand_after THEN
        RAISE EXCEPTION 'product %: a movement continues the one before it', NEW.product_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.kind = 'sale' THEN
        SELECT -sum(l.quantity) INTO units
          FROM retail.pos_sales s
          JOIN retail.sale_lines l ON l.organization_id = s.organization_id AND l.sale_id = s.id
         WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
           AND s.state = 'completed' AND l.product_ref = NEW.product_id;
    ELSIF NEW.kind = 'return' THEN
        SELECT sum(r.quantity) INTO units
          FROM retail.return_lines r
          JOIN retail.sale_lines l ON l.organization_id = r.organization_id
                                  AND l.sale_id = r.sale_id AND l.line_no = r.line_no
         WHERE r.organization_id = NEW.organization_id AND r.return_id = NEW.return_id
           AND r.restock AND l.product_ref = NEW.product_id;
    ELSIF NEW.kind = 'bill' THEN
        SELECT -sum(l.quantity) INTO units
          FROM retail.restaurant_bills b
          JOIN retail.restaurant_bill_lines l ON l.organization_id = b.organization_id
                                             AND l.bill_id = b.id
         WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id
           AND b.status = 'paid' AND l.product_ref = NEW.product_id;
    ELSE
        units := NEW.quantity;
    END IF;
    -- A movement without its sale, return or bill falls to the table's checks.
    IF units IS DISTINCT FROM NEW.quantity THEN
        RAISE EXCEPTION 'product %: a % moves exactly its own units', NEW.product_id, NEW.kind
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
