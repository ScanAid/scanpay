-- retail's returns and cash refunds (04 §8.4; POS-14, POS-15; Phase 2,
-- decided by Mwapsam 19 Dec 2026). Three separately audited steps:
--
-- 1. A return names a completed sale and the lines and quantities coming
--    back. It is authorized as it is recorded (`return.authorize`), valued
--    at the prices sold, and never returns more of a line than was sold,
--    counting earlier returns (checked with the sale's row locked). It
--    never creates a refund by itself.
-- 2. A cash refund references one return and never exceeds the return's
--    value less its other refunds that weren't rejected (checked with the
--    sale's row locked). It is requested at a till terminal, then approved
--    or rejected once through workflow's approval requests (`cash.approve`,
--    never the requester, R7; DEC-37's safe default: every refund is
--    approved; N1's: a sole Owner can't approve their own).
-- 3. An authorized refund is executed once, into an open till session,
--    with a `refund_out` cash movement of its amount, so cash-up subtracts
--    it from expected cash.
--
-- No return window: the refund policy stays Open. Tested by
-- crates/infra/db/tests/return_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- returns and return_lines: append-only.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.returns (
    id                    uuid PRIMARY KEY,
    organization_id       uuid NOT NULL,
    sale_id               uuid NOT NULL,
    currency              char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor          bigint NOT NULL CHECK (amount_minor > 0),
    reason                text NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 200
                                               AND reason = btrim(reason)),
    authorized_by_user_id uuid NOT NULL,
    authorized_at         timestamptz NOT NULL,
    UNIQUE (id, organization_id),
    UNIQUE (id, organization_id, sale_id),
    FOREIGN KEY (organization_id, sale_id) REFERENCES retail.pos_sales (organization_id, id)
);
CREATE INDEX returns_by_sale ON retail.returns (organization_id, sale_id);

CREATE TABLE retail.return_lines (
    organization_id uuid NOT NULL,
    return_id       uuid NOT NULL,
    sale_id         uuid NOT NULL,
    line_no         smallint NOT NULL,
    quantity        integer NOT NULL CHECK (quantity BETWEEN 1 AND 9999),
    amount_minor    bigint NOT NULL CHECK (amount_minor > 0),
    PRIMARY KEY (organization_id, return_id, line_no),
    FOREIGN KEY (return_id, organization_id, sale_id)
        REFERENCES retail.returns (id, organization_id, sale_id),
    FOREIGN KEY (organization_id, sale_id, line_no)
        REFERENCES retail.sale_lines (organization_id, sale_id, line_no)
);
CREATE INDEX return_lines_by_sale_line ON retail.return_lines (organization_id, sale_id, line_no);

-- A return is of a completed sale, in its currency.
CREATE FUNCTION retail.returns_of_completed_sale() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale_state    text;
    sale_currency text;
BEGIN
    SELECT s.state, s.currency INTO sale_state, sale_currency FROM retail.pos_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id;
    IF sale_state IS DISTINCT FROM 'completed' THEN
        RAISE EXCEPTION 'sale % is not completed, so nothing can be returned', NEW.sale_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.currency <> sale_currency THEN
        RAISE EXCEPTION 'a return is in its sale''s currency' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.returns_of_completed_sale() FROM PUBLIC;

CREATE TRIGGER of_completed_sale BEFORE INSERT ON retail.returns
    FOR EACH ROW EXECUTE FUNCTION retail.returns_of_completed_sale();

-- A return line is valued at the price sold, and with the sale's row locked,
-- a line's returns never add up to more than was sold.
CREATE FUNCTION retail.return_lines_within_sold() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sold       integer;
    unit_price bigint;
    returned   bigint;
BEGIN
    PERFORM 1 FROM retail.pos_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id FOR UPDATE;
    SELECT l.quantity, l.unit_price_minor INTO sold, unit_price FROM retail.sale_lines l
     WHERE l.organization_id = NEW.organization_id AND l.sale_id = NEW.sale_id
       AND l.line_no = NEW.line_no;
    IF NEW.amount_minor <> NEW.quantity * unit_price THEN
        RAISE EXCEPTION 'a return line is valued at the price sold' USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(r.quantity), 0) INTO returned FROM retail.return_lines r
     WHERE r.organization_id = NEW.organization_id AND r.sale_id = NEW.sale_id
       AND r.line_no = NEW.line_no;
    IF returned + NEW.quantity > sold THEN
        RAISE EXCEPTION 'sale % line %: returns can''t exceed the quantity sold', NEW.sale_id, NEW.line_no
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.return_lines_within_sold() FROM PUBLIC;

CREATE TRIGGER within_sold BEFORE INSERT ON retail.return_lines
    FOR EACH ROW EXECUTE FUNCTION retail.return_lines_within_sold();

-- At commit, a return has lines and is worth exactly what they are.
CREATE FUNCTION retail.return_adds_up() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    ret    uuid;
    amount bigint;
    lines  bigint;
    total  numeric;
BEGIN
    IF TG_TABLE_NAME = 'returns' THEN
        ret := NEW.id;
    ELSE
        ret := NEW.return_id;
    END IF;
    SELECT r.amount_minor INTO amount FROM retail.returns r
     WHERE r.organization_id = NEW.organization_id AND r.id = ret;
    SELECT count(*), coalesce(sum(l.amount_minor), 0) INTO lines, total FROM retail.return_lines l
     WHERE l.organization_id = NEW.organization_id AND l.return_id = ret;
    IF lines = 0 OR total <> amount THEN
        RAISE EXCEPTION 'return %: its lines must add up to its amount', ret
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.return_adds_up() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER adds_up AFTER INSERT ON retail.returns
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.return_adds_up();
CREATE CONSTRAINT TRIGGER adds_up AFTER INSERT ON retail.return_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.return_adds_up();

-- ---------------------------------------------------------------------------
-- cash_refunds: requested -> authorized or rejected (workflow's decision),
-- authorized -> executed (paid out at a till); nothing else, and only the
-- state and its stamps move.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.cash_refunds (
    id                   uuid PRIMARY KEY,
    organization_id      uuid NOT NULL,
    return_id            uuid NOT NULL,
    currency             char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor         bigint NOT NULL CHECK (amount_minor > 0),
    requested_by_user_id uuid NOT NULL,
    device_ref           uuid NOT NULL,
    cashier_session_ref  uuid NOT NULL,
    state                text NOT NULL CHECK (state IN ('requested', 'authorized', 'rejected', 'executed')),
    requested_at         timestamptz NOT NULL,
    approval_ref         uuid,
    decided_at           timestamptz,
    executed_by_user_id  uuid,
    executed_at          timestamptz,
    till_session_id      uuid,
    version              integer NOT NULL CHECK (version > 0),
    FOREIGN KEY (return_id, organization_id) REFERENCES retail.returns (id, organization_id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    CHECK ((state = 'requested') = (approval_ref IS NULL)),
    CHECK ((approval_ref IS NULL) = (decided_at IS NULL)),
    CHECK ((state = 'executed') = (executed_at IS NOT NULL)),
    CHECK ((executed_at IS NULL) = (executed_by_user_id IS NULL)),
    CHECK ((executed_at IS NULL) = (till_session_id IS NULL))
);
CREATE INDEX cash_refunds_by_return ON retail.cash_refunds (organization_id, return_id);

-- A refund is requested in its return's currency and, with the sale's row
-- locked, never takes the return's refunds that weren't rejected above its
-- value.
CREATE FUNCTION retail.cash_refunds_within_return() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    ret_sale     uuid;
    ret_amount   bigint;
    ret_currency text;
    refunded     numeric;
BEGIN
    IF NEW.state <> 'requested' THEN
        RAISE EXCEPTION 'a refund starts requested' USING ERRCODE = 'check_violation';
    END IF;
    SELECT r.sale_id, r.amount_minor, r.currency INTO ret_sale, ret_amount, ret_currency
      FROM retail.returns r WHERE r.organization_id = NEW.organization_id AND r.id = NEW.return_id;
    IF ret_sale IS NULL THEN
        RETURN NEW; -- the foreign key refuses it
    END IF;
    PERFORM 1 FROM retail.pos_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = ret_sale FOR UPDATE;
    IF NEW.currency <> ret_currency THEN
        RAISE EXCEPTION 'a refund is in its return''s currency' USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(c.amount_minor), 0) INTO refunded FROM retail.cash_refunds c
     WHERE c.organization_id = NEW.organization_id AND c.return_id = NEW.return_id
       AND c.state <> 'rejected';
    IF refunded + NEW.amount_minor > ret_amount THEN
        RAISE EXCEPTION 'return %: refunds can''t exceed what it is worth', NEW.return_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.cash_refunds_within_return() FROM PUBLIC;

CREATE TRIGGER within_return BEFORE INSERT ON retail.cash_refunds
    FOR EACH ROW EXECUTE FUNCTION retail.cash_refunds_within_return();

CREATE FUNCTION retail.cash_refunds_transition() RETURNS trigger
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
    IF OLD.approval_ref IS NOT NULL
       AND (NEW.approval_ref, NEW.decided_at) IS DISTINCT FROM (OLD.approval_ref, OLD.decided_at) THEN
        RAISE EXCEPTION 'a refund is decided once' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.state = 'executed' AND NOT EXISTS (
        SELECT 1 FROM retail.till_sessions ts
         WHERE ts.organization_id = NEW.organization_id AND ts.id = NEW.till_session_id
           AND ts.state = 'open') THEN
        RAISE EXCEPTION 'a refund is paid out into an open till session'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.cash_refunds_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.cash_refunds
    FOR EACH ROW EXECUTE FUNCTION retail.cash_refunds_transition();

-- At commit, an executed refund has exactly one refund_out movement, of its
-- amount, in the till session it was paid out from.
CREATE FUNCTION retail.cash_refund_paid_out() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.state = 'executed' AND (
        SELECT count(*) FROM retail.cash_movements m
         WHERE m.organization_id = NEW.organization_id AND m.kind = 'refund_out'
           AND m.source_ref = NEW.id AND m.till_session_id = NEW.till_session_id
           AND m.amount_minor = NEW.amount_minor) <> 1 THEN
        RAISE EXCEPTION 'refund %: paid out with one cash movement of its amount', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.cash_refund_paid_out() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER paid_out AFTER UPDATE ON retail.cash_refunds
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.cash_refund_paid_out();

-- A refund paid out takes cash out of its till session (04 §8.4).
ALTER TABLE retail.cash_movements DROP CONSTRAINT cash_movements_kind_check;
ALTER TABLE retail.cash_movements
    ADD CONSTRAINT cash_movements_kind_check
        CHECK (kind IN ('float_in', 'sale_in', 'change_out', 'refund_out'));

-- ---------------------------------------------------------------------------
-- Isolation and grants.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.returns ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.returns FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.return_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.return_lines FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.cash_refunds ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.cash_refunds FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.returns TO retail_producer;
GRANT SELECT, INSERT ON retail.return_lines TO retail_producer;
GRANT SELECT, INSERT ON retail.cash_refunds TO retail_producer;
GRANT UPDATE (state, approval_ref, decided_at, executed_by_user_id, executed_at, till_session_id,
              version) ON retail.cash_refunds TO retail_producer;

CREATE POLICY own_organization ON retail.returns TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.return_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.cash_refunds TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
