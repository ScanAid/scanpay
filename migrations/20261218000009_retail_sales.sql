-- retail's Phase 1 cash sales (04 §8.4; POS-02 to POS-06; CR-V20, decided
-- 17 Dec 2026): a sale created open with its lines, completed by one cash
-- tender that also issues its receipt number, or voided while open with a
-- reason. Also the cash movements a tender adds to its till session. Tested
-- by crates/infra/db/tests/sales_tables.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): the completing tender issues the receipt
-- number in the same transaction, taken from the till's next_receipt_seq
-- under its row lock (format <branch>-<till code>-<6+ digit sequence>; the
-- branch is the fixed code B01 until U6 is decided; unique within the
-- organization, V28's safe default). Each line is a product and a quantity;
-- the name and unit price are snapshotted from the catalogue when the sale
-- is created. The sale id is a device-generated UUID v7.
--
-- Proposed here (05 §2, recorded there): 1 to 200 lines a sale, a quantity
-- of 1 to 9,999, a payable amount of at most 1,000,000,000 ngwee
-- (K10,000,000); a void reason is 1 to 200 characters. Phase 1 tenders are
-- cash only (V25), one a sale, and cash is conserved: received = applied +
-- change + returned, with nothing returned until split tenders (Phase 2).
-- No receipt_number column on pos_sales: the receipts row is the one place
-- the number lives (04 lists both; recorded in 04).
--
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- pos_sales. Keyed by (organization, device sale id), so another
-- organization's id never collides. Only the state and its stamps move,
-- once: open -> completed or open -> voided (trigger).
-- ---------------------------------------------------------------------------

CREATE TABLE retail.pos_sales (
    id                  uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id     uuid NOT NULL,
    till_session_id     uuid NOT NULL,
    created_by_user_id  uuid NOT NULL,
    device_ref          uuid NOT NULL,
    cashier_session_ref uuid NOT NULL,
    state               text NOT NULL CHECK (state IN ('open', 'completed', 'voided')),
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    payable_minor       bigint NOT NULL CHECK (payable_minor BETWEEN 1 AND 1000000000),
    created_at          timestamptz NOT NULL,
    completed_at        timestamptz,
    void_reason         text CHECK (char_length(void_reason) BETWEEN 1 AND 200
                                    AND void_reason = btrim(void_reason)),
    voided_by_user_id   uuid,
    voided_at           timestamptz,
    version             integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    CHECK ((state = 'completed') = (completed_at IS NOT NULL)),
    CHECK ((state = 'voided') = (voided_at IS NOT NULL)),
    CHECK ((voided_at IS NULL) = (void_reason IS NULL)),
    CHECK ((voided_at IS NULL) = (voided_by_user_id IS NULL))
);
-- A till session can't close while it has open sales (04 §8.4).
CREATE INDEX pos_sales_open_by_session
    ON retail.pos_sales (organization_id, till_session_id) WHERE state = 'open';

-- ---------------------------------------------------------------------------
-- sale_lines: snapshotted name and price; fixed for life. The lines always
-- add up to the sale's payable amount (checked at commit).
-- ---------------------------------------------------------------------------

CREATE TABLE retail.sale_lines (
    organization_id  uuid NOT NULL,
    sale_id          uuid NOT NULL,
    line_no          smallint NOT NULL CHECK (line_no BETWEEN 1 AND 200),
    product_ref      uuid NOT NULL,
    product_name     text NOT NULL CHECK (char_length(product_name) BETWEEN 1 AND 120),
    quantity         integer NOT NULL CHECK (quantity BETWEEN 1 AND 9999),
    unit_price_minor bigint NOT NULL CHECK (unit_price_minor BETWEEN 1 AND 100000000),
    line_total_minor bigint NOT NULL,
    PRIMARY KEY (organization_id, sale_id, line_no),
    FOREIGN KEY (organization_id, sale_id) REFERENCES retail.pos_sales (organization_id, id),
    FOREIGN KEY (product_ref, organization_id) REFERENCES retail.products (id, organization_id),
    CHECK (line_total_minor = quantity * unit_price_minor)
);

-- ---------------------------------------------------------------------------
-- tenders (PaymentAllocation): Phase 1 is one cash tender a sale.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.tenders (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    sale_id             uuid NOT NULL,
    origin              text NOT NULL CHECK (origin IN ('cash')),
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor        bigint NOT NULL CHECK (amount_minor > 0),
    cash_received_minor bigint NOT NULL,
    change_minor        bigint NOT NULL CHECK (change_minor >= 0),
    cash_returned_minor bigint NOT NULL CHECK (cash_returned_minor = 0),
    recorded_by_user_id uuid NOT NULL,
    recorded_at         timestamptz NOT NULL,
    UNIQUE (organization_id, sale_id),
    FOREIGN KEY (organization_id, sale_id) REFERENCES retail.pos_sales (organization_id, id),
    CHECK (cash_received_minor = amount_minor + change_minor + cash_returned_minor)
);

-- ---------------------------------------------------------------------------
-- receipts: one a completed sale; the number is unique within the
-- organization.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.receipts (
    id              uuid PRIMARY KEY,
    organization_id uuid NOT NULL,
    sale_id         uuid NOT NULL,
    till_id         uuid NOT NULL,
    number          text NOT NULL CHECK (number ~ '^[A-Z0-9]{1,8}-[A-Z0-9]{1,8}-[0-9]{6,19}$'),
    issued_at       timestamptz NOT NULL,
    UNIQUE (organization_id, number),
    UNIQUE (organization_id, sale_id),
    UNIQUE (id, organization_id),
    FOREIGN KEY (organization_id, sale_id) REFERENCES retail.pos_sales (organization_id, id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

-- ---------------------------------------------------------------------------
-- Rules across the tables.
-- ---------------------------------------------------------------------------

-- At commit, a sale has at least one line and its lines add up to its
-- payable amount: after the sale is created, and again whenever a line is
-- added, so no later line can change what was charged.
CREATE FUNCTION retail.sale_lines_match_payable() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale    uuid;
    payable bigint;
    lines   bigint;
    total   numeric;
BEGIN
    IF TG_TABLE_NAME = 'pos_sales' THEN
        sale := NEW.id;
    ELSE
        sale := NEW.sale_id;
    END IF;
    SELECT s.payable_minor INTO payable FROM retail.pos_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = sale;
    SELECT count(*), coalesce(sum(l.line_total_minor), 0) INTO lines, total
      FROM retail.sale_lines l
     WHERE l.organization_id = NEW.organization_id AND l.sale_id = sale;
    IF lines = 0 OR total <> payable THEN
        RAISE EXCEPTION 'sale %: its lines must add up to its payable amount', sale
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.sale_lines_match_payable() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER lines_match_payable AFTER INSERT ON retail.pos_sales
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.sale_lines_match_payable();
CREATE CONSTRAINT TRIGGER lines_match_payable AFTER INSERT ON retail.sale_lines
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.sale_lines_match_payable();

-- A tender or receipt is added only to an open sale, in its currency; by
-- commit that sale is completed (Phase 1: the one tender completes it).
CREATE FUNCTION retail.sale_is_open_for() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale_state    text;
    sale_currency text;
BEGIN
    SELECT s.state, s.currency INTO sale_state, sale_currency FROM retail.pos_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id;
    IF sale_state IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'sale % is not open', NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    IF TG_TABLE_NAME = 'tenders' THEN
        IF NEW.currency <> sale_currency THEN
            RAISE EXCEPTION 'a tender is in its sale''s currency' USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.sale_is_open_for() FROM PUBLIC;

CREATE TRIGGER sale_is_open BEFORE INSERT ON retail.tenders
    FOR EACH ROW EXECUTE FUNCTION retail.sale_is_open_for();
CREATE TRIGGER sale_is_open BEFORE INSERT ON retail.receipts
    FOR EACH ROW EXECUTE FUNCTION retail.sale_is_open_for();

CREATE FUNCTION retail.sale_is_completed_at_commit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.pos_sales s
                    WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
                      AND s.state = 'completed') THEN
        RAISE EXCEPTION 'sale % must be completed with its tender and receipt', NEW.sale_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.sale_is_completed_at_commit() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER sale_completed AFTER INSERT ON retail.tenders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.sale_is_completed_at_commit();
CREATE CONSTRAINT TRIGGER sale_completed AFTER INSERT ON retail.receipts
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.sale_is_completed_at_commit();

-- open -> completed (its tenders cover the payable amount exactly, and it has
-- a receipt) or open -> voided (no tender); nothing else, and never again.
CREATE FUNCTION retail.pos_sales_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    applied numeric;
BEGIN
    IF OLD.state <> 'open' THEN
        RAISE EXCEPTION 'sale % is %', OLD.id, OLD.state USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0) INTO applied FROM retail.tenders t
     WHERE t.organization_id = OLD.organization_id AND t.sale_id = OLD.id;
    IF NEW.state = 'completed' THEN
        IF applied <> OLD.payable_minor THEN
            RAISE EXCEPTION 'sale %: its tenders must cover its payable amount exactly', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
        IF NOT EXISTS (SELECT 1 FROM retail.receipts r
                        WHERE r.organization_id = OLD.organization_id AND r.sale_id = OLD.id) THEN
            RAISE EXCEPTION 'sale %: a completed sale has a receipt', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.state = 'voided' THEN
        IF applied <> 0 THEN
            RAISE EXCEPTION 'sale %: a sale with a tender can''t be voided', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        RAISE EXCEPTION 'a sale cannot move from % to %', OLD.state, NEW.state
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a sale change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.pos_sales_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.pos_sales
    FOR EACH ROW EXECUTE FUNCTION retail.pos_sales_transition();

-- A till's receipt counter only moves forward, so a number is never reused.
CREATE FUNCTION retail.tills_receipt_seq_forward() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.next_receipt_seq < OLD.next_receipt_seq THEN
        RAISE EXCEPTION 'a till''s receipt counter never moves back'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.tills_receipt_seq_forward() FROM PUBLIC;

CREATE TRIGGER receipt_seq_forward BEFORE UPDATE ON retail.tills
    FOR EACH ROW EXECUTE FUNCTION retail.tills_receipt_seq_forward();

-- A tender adds the cash received and takes out the change (04 §8.4).
ALTER TABLE retail.cash_movements DROP CONSTRAINT cash_movements_kind_check;
ALTER TABLE retail.cash_movements
    ADD CONSTRAINT cash_movements_kind_check CHECK (kind IN ('float_in', 'sale_in', 'change_out'));

-- ---------------------------------------------------------------------------
-- Isolation and grants.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.pos_sales ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.pos_sales FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.sale_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.sale_lines FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.tenders ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.tenders FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.receipts ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.receipts FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.pos_sales TO retail_producer;
GRANT UPDATE (state, completed_at, void_reason, voided_by_user_id, voided_at, version)
    ON retail.pos_sales TO retail_producer;
GRANT SELECT, INSERT ON retail.sale_lines TO retail_producer;
GRANT SELECT, INSERT ON retail.tenders TO retail_producer;
GRANT SELECT, INSERT ON retail.receipts TO retail_producer;
GRANT UPDATE (next_receipt_seq) ON retail.tills TO retail_producer;

CREATE POLICY own_organization ON retail.pos_sales TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.sale_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.tenders TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.receipts TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
