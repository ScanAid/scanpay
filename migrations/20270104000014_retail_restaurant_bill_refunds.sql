-- Refunds of a paid Restaurant bill (04 §8.4; V5; POS-14, POS-15; task 47 of
-- the project manager's list, 2 Jan 2027: "it works as Retail refunds do:
-- choose the dishes, a manager approves with a PIN, and cash is paid out of
-- the drawer").
--   * A cashier at any till of the organization names dishes of a paid bill,
--     how many of each, and why: a refund is `requested`. The bill itself
--     never changes (R3). `value_minor` is what the dishes cost on the bill;
--     `amount_minor` is the cash to pay back: the same, but never past the
--     cash the bill kept less its other refunds that weren't rejected. What
--     was paid by card or mobile money is refunded outside Scanpay (V25).
--   * No dish is refunded more often than it was billed, counting every
--     refund that wasn't rejected. The order's row is locked while a refund
--     is added, so two requests for the same dish are counted in turn.
--   * An equal split's parts have no dishes of their own, so its parts are
--     refunded together: the dishes are the order's, the cash is what all
--     the parts kept, and every part must be paid first.
--   * workflow's approval decides it: `authorized` or `rejected`. The opener
--     of an open till session then pays it out, with a `refund_out` cash
--     movement, and it is `executed`.
--   * A refund leaves stock as it is: the dish was made.
--   * `report_counted` takes the kind `bill_refund`, so a paid-out refund is
--     counted once in the daily totals.
-- No table a shop uses changes, except that one kind list. No backfill.
-- Tested by crates/infra/db/tests/restaurant_bill_refund_tables.rs,
-- report_tables.rs and crates/domains/retail/tests/restaurant_bill_refunds.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- What a bill's refunds are counted against.
-- ---------------------------------------------------------------------------

-- The bills refunded together with this one: every part of its equal split,
-- otherwise the bill alone.
CREATE FUNCTION retail.restaurant_bills_refunded_together(organization uuid, bill uuid)
    RETURNS TABLE (bill_id uuid)
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    SELECT p.id
      FROM retail.restaurant_bills b
      JOIN retail.restaurant_bills p
        ON p.organization_id = b.organization_id AND p.order_id = b.order_id
       AND (p.id = b.id OR (b.split_kind = 'equal' AND p.split_id = b.split_id))
     WHERE b.organization_id = organization AND b.id = bill
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bills_refunded_together(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION retail.restaurant_bills_refunded_together(uuid, uuid) TO retail_producer;

-- The dishes a bill is for, at the prices billed: its own lines, or for an
-- equal part, which has none, its order's live lines.
CREATE FUNCTION retail.restaurant_bill_dishes(organization uuid, bill uuid)
    RETURNS TABLE (line_no smallint, product_ref uuid, product_name text,
                   unit_price_minor bigint, quantity integer)
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    SELECT l.line_no, l.product_ref, l.product_name, l.unit_price_minor, l.quantity
      FROM retail.restaurant_bill_lines l
     WHERE l.organization_id = organization AND l.bill_id = bill
    UNION ALL
    SELECT o.line_no, o.product_ref, o.product_name, o.unit_price_minor, o.quantity
      FROM retail.restaurant_bills b
     CROSS JOIN LATERAL retail.restaurant_order_live_lines(b.organization_id, b.order_id) o
     WHERE b.organization_id = organization AND b.id = bill AND b.split_kind = 'equal'
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_dishes(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION retail.restaurant_bill_dishes(uuid, uuid) TO retail_producer;

-- ---------------------------------------------------------------------------
-- Refunds and the dishes each is for.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bill_refunds (
    id                   uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id      uuid NOT NULL,
    bill_id              uuid NOT NULL,
    currency             char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    value_minor          bigint NOT NULL CHECK (value_minor BETWEEN 1 AND 1000000000),
    amount_minor         bigint NOT NULL CHECK (amount_minor > 0),
    reason               text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 200
                                              AND reason = btrim(reason)),
    requested_by_user_id uuid NOT NULL,
    device_ref           uuid NOT NULL,
    cashier_session_ref  uuid NOT NULL,
    state                text NOT NULL
                             CHECK (state IN ('requested', 'authorized', 'rejected', 'executed')),
    requested_at         timestamptz NOT NULL,
    approval_ref         uuid,
    decided_by_user_id   uuid,
    decided_at           timestamptz,
    executed_by_user_id  uuid,
    executed_at          timestamptz,
    till_session_id      uuid,
    version              integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, bill_id)
        REFERENCES retail.restaurant_bills (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    CHECK (amount_minor <= value_minor),
    CHECK ((state = 'requested') = (approval_ref IS NULL)),
    CHECK ((approval_ref IS NULL) = (decided_at IS NULL)),
    CHECK ((approval_ref IS NULL) = (decided_by_user_id IS NULL)),
    CHECK ((state = 'executed') = (executed_at IS NOT NULL)),
    CHECK ((executed_at IS NULL) = (executed_by_user_id IS NULL)),
    CHECK ((executed_at IS NULL) = (till_session_id IS NULL))
);

CREATE INDEX restaurant_bill_refunds_by_bill
    ON retail.restaurant_bill_refunds (organization_id, bill_id);
-- A day's paid-out refunds in time order, for the rebuild and the export.
CREATE INDEX restaurant_bill_refunds_executed
    ON retail.restaurant_bill_refunds (organization_id, executed_at, id)
    WHERE state = 'executed';

CREATE TABLE retail.restaurant_bill_refund_lines (
    organization_id  uuid NOT NULL,
    refund_id        uuid NOT NULL,
    line_no          smallint NOT NULL CHECK (line_no > 0),
    product_ref      uuid NOT NULL,
    product_name     text NOT NULL,
    unit_price_minor bigint NOT NULL CHECK (unit_price_minor > 0),
    quantity         integer NOT NULL CHECK (quantity BETWEEN 1 AND 9999),
    amount_minor     bigint NOT NULL,
    PRIMARY KEY (organization_id, refund_id, line_no),
    FOREIGN KEY (organization_id, refund_id)
        REFERENCES retail.restaurant_bill_refunds (organization_id, id),
    CHECK (amount_minor = unit_price_minor * quantity)
);

ALTER TABLE retail.restaurant_bill_refunds ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_refunds FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_refund_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_refund_lines FORCE ROW LEVEL SECURITY;

-- A refund is requested, decided, then executed: never deleted, and what it
-- is for and its amounts never change.
GRANT SELECT, INSERT ON retail.restaurant_bill_refunds TO retail_producer;
GRANT UPDATE (state, approval_ref, decided_by_user_id, decided_at, executed_by_user_id,
              executed_at, till_session_id, version)
    ON retail.restaurant_bill_refunds TO retail_producer;
GRANT SELECT, INSERT ON retail.restaurant_bill_refund_lines TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bill_refunds TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.restaurant_bill_refund_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A refund is of a paid bill, in its currency and, with the order locked,
-- within the cash the bill kept less its other refunds that weren't rejected.
CREATE FUNCTION retail.restaurant_bill_refunds_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill_order    uuid;
    bill_currency text;
    kept          numeric;
    taken         numeric;
BEGIN
    IF NEW.state <> 'requested' OR NEW.version <> 1 THEN
        RAISE EXCEPTION 'a refund starts requested, at version 1' USING ERRCODE = 'check_violation';
    END IF;
    SELECT b.order_id, b.currency INTO bill_order, bill_currency
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id;
    PERFORM 1 FROM retail.restaurant_orders o
     WHERE o.organization_id = NEW.organization_id AND o.id = bill_order
       FOR UPDATE;
    IF bill_order IS NULL OR EXISTS (
        SELECT 1
          FROM retail.restaurant_bills_refunded_together(NEW.organization_id, NEW.bill_id) g
          JOIN retail.restaurant_bills b
            ON b.organization_id = NEW.organization_id AND b.id = g.bill_id
         WHERE b.status <> 'paid') THEN
        RAISE EXCEPTION 'bill %: a refund is of a paid bill, every part of an equal split paid',
            NEW.bill_id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.currency <> bill_currency THEN
        RAISE EXCEPTION 'a refund is in its bill''s currency' USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0) INTO kept
      FROM retail.restaurant_bills_refunded_together(NEW.organization_id, NEW.bill_id) g
      JOIN retail.restaurant_bill_tenders t
        ON t.organization_id = NEW.organization_id AND t.bill_id = g.bill_id
     WHERE t.origin = 'cash';
    SELECT coalesce(sum(r.amount_minor), 0) INTO taken
      FROM retail.restaurant_bills_refunded_together(NEW.organization_id, NEW.bill_id) g
      JOIN retail.restaurant_bill_refunds r
        ON r.organization_id = NEW.organization_id AND r.bill_id = g.bill_id
     WHERE r.state <> 'rejected';
    IF taken + NEW.amount_minor > kept THEN
        RAISE EXCEPTION 'bill %: refunds stay within the cash it kept', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_refunds_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.restaurant_bill_refunds
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_refunds_fit();

-- A refunded line is a dish of the bill as it was billed, and never more of
-- it than was billed, counting every refund that wasn't rejected. Its refund
-- was added in the same transaction, which still holds the order's lock: a
-- line added later fails the check at commit below.
CREATE FUNCTION retail.restaurant_bill_refund_lines_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    refund_bill  uuid;
    refund_state text;
    dish         record;
    refunded     bigint;
BEGIN
    SELECT r.bill_id, r.state INTO refund_bill, refund_state
      FROM retail.restaurant_bill_refunds r
     WHERE r.organization_id = NEW.organization_id AND r.id = NEW.refund_id;
    IF refund_state IS DISTINCT FROM 'requested' THEN
        RAISE EXCEPTION 'a refund''s dishes are named when it is requested'
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT d.product_ref, d.product_name, d.unit_price_minor, d.quantity INTO dish
      FROM retail.restaurant_bill_dishes(NEW.organization_id, refund_bill) d
     WHERE d.line_no = NEW.line_no;
    IF NOT FOUND
       OR (NEW.product_ref, NEW.product_name, NEW.unit_price_minor)
          IS DISTINCT FROM (dish.product_ref, dish.product_name, dish.unit_price_minor) THEN
        RAISE EXCEPTION 'bill %: a refunded line is a dish of the bill, at its price', refund_bill
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(l.quantity), 0) INTO refunded
      FROM retail.restaurant_bills_refunded_together(NEW.organization_id, refund_bill) g
      JOIN retail.restaurant_bill_refunds r
        ON r.organization_id = NEW.organization_id AND r.bill_id = g.bill_id
      JOIN retail.restaurant_bill_refund_lines l
        ON l.organization_id = r.organization_id AND l.refund_id = r.id
     WHERE r.state <> 'rejected' AND l.line_no = NEW.line_no;
    IF refunded + NEW.quantity > dish.quantity THEN
        RAISE EXCEPTION 'bill %, line %: no dish is refunded more often than it was billed',
            refund_bill, NEW.line_no USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_refund_lines_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.restaurant_bill_refund_lines
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_refund_lines_fit();

-- At commit, a refund's lines add up to its value, so it always has some and
-- none is added afterwards.
CREATE FUNCTION retail.restaurant_bill_refund_lines_match_value() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    refund uuid;
BEGIN
    -- Only the branch taken reads its field, so each table names its own.
    IF TG_TABLE_NAME = 'restaurant_bill_refunds' THEN
        refund := NEW.id;
    ELSE
        refund := NEW.refund_id;
    END IF;
    IF (SELECT r.value_minor FROM retail.restaurant_bill_refunds r
         WHERE r.organization_id = NEW.organization_id AND r.id = refund)
       IS DISTINCT FROM
       (SELECT sum(l.amount_minor) FROM retail.restaurant_bill_refund_lines l
         WHERE l.organization_id = NEW.organization_id AND l.refund_id = refund) THEN
        RAISE EXCEPTION 'refund %: its dishes add up to its value', refund
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_refund_lines_match_value() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER lines_match_value AFTER INSERT ON retail.restaurant_bill_refunds
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_refund_lines_match_value();
CREATE CONSTRAINT TRIGGER lines_match_value AFTER INSERT ON retail.restaurant_bill_refund_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_refund_lines_match_value();

-- A refund moves from requested to authorized or rejected, and from
-- authorized to executed; rejected and executed are final.
CREATE FUNCTION retail.restaurant_bill_refunds_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT ((OLD.state = 'requested' AND NEW.state IN ('authorized', 'rejected'))
            OR (OLD.state = 'authorized' AND NEW.state = 'executed')) THEN
        RAISE EXCEPTION 'a refund cannot move from % to %', OLD.state, NEW.state
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a refund change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    IF OLD.state = 'authorized'
       AND (NEW.approval_ref, NEW.decided_by_user_id, NEW.decided_at)
           IS DISTINCT FROM (OLD.approval_ref, OLD.decided_by_user_id, OLD.decided_at) THEN
        RAISE EXCEPTION 'a refund''s decision never changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_refunds_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.restaurant_bill_refunds
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_refunds_transition();

-- ---------------------------------------------------------------------------
-- The daily report totals count a paid-out refund once.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.report_counted
    DROP CONSTRAINT report_counted_kind_check,
    ADD CONSTRAINT report_counted_kind_check
        CHECK (kind IN ('sale', 'return', 'refund', 'bill', 'ticket_sale', 'ticket_refund',
                        'bill_refund'));
