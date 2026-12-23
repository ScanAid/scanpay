-- retail's split and recorded tenders (04 §8.4; POS-19, POS-20; V25, decided
-- by Mwapsam 23 Dec 2026; Phase 2).
--
-- Until now a sale had exactly one cash tender, which completed it. A sale
-- may now take several tenders, each its own insert in its own command:
--
-- * `cash`: cash the till takes (received, applied, change), as before.
-- * `recorded_external`: the cashier's claim that the customer paid outside
--   Scanpay (a method and an optional reference). Scanpay never verifies it
--   and it is never till cash: it has no cash figures and no cash movement.
--
-- The sale stays open until its tenders cover the payable amount exactly,
-- and the tender that covers it completes it in the same transaction. The
-- tables enforce what the commands promise: no tender over what is left, at
-- most ten tenders a sale, a covered sale is never left open at commit, and
-- a sale holding a recorded tender can never be voided (abandoned): Scanpay
-- can't hand that payment back. A sale holding only cash can be abandoned,
-- and its cash goes back out of the till with `abandon_out` movements that
-- add up to the cash it took.
--
-- Whether the API accepts anything but one cash tender for the whole amount
-- is a deployment setting, off by default; these tables allow it either way.
--
-- Tested by crates/infra/db/tests/sales_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- tenders: many a sale, two origins.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.tenders DROP CONSTRAINT tenders_organization_id_sale_id_key;
ALTER TABLE retail.tenders DROP CONSTRAINT tenders_origin_check;
ALTER TABLE retail.tenders DROP CONSTRAINT tenders_check;

ALTER TABLE retail.tenders
    ADD COLUMN method    text,
    ADD COLUMN reference text;

ALTER TABLE retail.tenders
    ADD CONSTRAINT tenders_origin_check CHECK (origin IN ('cash', 'recorded_external')),
    ADD CONSTRAINT tenders_shape_check CHECK (
        (origin = 'cash'
            AND method IS NULL AND reference IS NULL
            AND cash_received_minor = amount_minor + change_minor + cash_returned_minor)
        OR
        (origin = 'recorded_external'
            AND method IS NOT NULL
            AND method IN ('mobile_money', 'card', 'bank_transfer', 'other')
            AND cash_received_minor = 0 AND change_minor = 0 AND cash_returned_minor = 0
            AND (reference IS NULL
                 OR (char_length(reference) BETWEEN 1 AND 64 AND reference !~ '[[:cntrl:]]')))
    );

CREATE INDEX tenders_by_sale ON retail.tenders (organization_id, sale_id);

-- ---------------------------------------------------------------------------
-- Rules across the tables.
-- ---------------------------------------------------------------------------

-- A tender is added only to an open sale, in its currency, and never takes
-- the tenders past the payable amount or past ten a sale. The command holds
-- the sale's row lock, so two tenders racing each other are checked in turn.
CREATE OR REPLACE FUNCTION retail.sale_is_open_for() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale_state    text;
    sale_currency text;
    sale_payable  bigint;
    applied       numeric;
    held          bigint;
BEGIN
    SELECT s.state, s.currency, s.payable_minor INTO sale_state, sale_currency, sale_payable
      FROM retail.pos_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id;
    IF sale_state IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'sale % is not open', NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    IF TG_TABLE_NAME = 'tenders' THEN
        IF NEW.currency <> sale_currency THEN
            RAISE EXCEPTION 'a tender is in its sale''s currency' USING ERRCODE = 'check_violation';
        END IF;
        SELECT coalesce(sum(t.amount_minor), 0), count(*) INTO applied, held
          FROM retail.tenders t
         WHERE t.organization_id = NEW.organization_id AND t.sale_id = NEW.sale_id;
        IF applied + NEW.amount_minor > sale_payable THEN
            RAISE EXCEPTION 'sale %: its tenders can''t add up to more than it charged', NEW.sale_id
                USING ERRCODE = 'check_violation';
        END IF;
        IF held >= 10 THEN
            RAISE EXCEPTION 'sale %: a sale takes at most 10 tenders', NEW.sale_id
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NEW;
END
$function$;

-- A partly paid sale may be open at commit; a fully covered one never is: the
-- tender that covers it completes it in the same transaction.
DROP TRIGGER sale_completed ON retail.tenders;

CREATE FUNCTION retail.sale_covered_is_completed() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM retail.pos_sales s
                WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
                  AND s.state = 'open'
                  AND s.payable_minor = (SELECT coalesce(sum(t.amount_minor), 0)
                                           FROM retail.tenders t
                                          WHERE t.organization_id = s.organization_id
                                            AND t.sale_id = s.id)) THEN
        RAISE EXCEPTION 'sale % is covered by its tenders and must be completed with its receipt',
            NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.sale_covered_is_completed() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER sale_covered AFTER INSERT ON retail.tenders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.sale_covered_is_completed();

-- A tender that abandons a sale's cash goes back out of the till.
ALTER TABLE retail.cash_movements DROP CONSTRAINT cash_movements_kind_check;
ALTER TABLE retail.cash_movements
    ADD CONSTRAINT cash_movements_kind_check
        CHECK (kind IN ('float_in', 'sale_in', 'change_out', 'refund_out', 'abandon_out'));

-- open -> completed (its tenders cover the payable amount exactly, and it has
-- a receipt) or open -> voided: with no recorded tender, and with its cash
-- tenders handed back by `abandon_out` movements of exactly that cash.
CREATE OR REPLACE FUNCTION retail.pos_sales_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    applied  numeric;
    recorded numeric;
    handed   numeric;
BEGIN
    IF OLD.state <> 'open' THEN
        RAISE EXCEPTION 'sale % is %', OLD.id, OLD.state USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0),
           coalesce(sum(t.amount_minor) FILTER (WHERE t.origin = 'recorded_external'), 0)
      INTO applied, recorded
      FROM retail.tenders t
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
        IF recorded <> 0 THEN
            RAISE EXCEPTION 'sale %: a sale with a recorded tender can''t be voided', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
        SELECT coalesce(sum(m.amount_minor), 0) INTO handed FROM retail.cash_movements m
         WHERE m.organization_id = OLD.organization_id AND m.source_ref = OLD.id
           AND m.kind = 'abandon_out';
        IF handed <> applied THEN
            RAISE EXCEPTION 'sale %: a voided sale hands back exactly the cash it took', OLD.id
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

-- ---------------------------------------------------------------------------
-- Reports: how much of a day's sales the cashier recorded as paid outside
-- Scanpay, apart from the rest (04 §8.4). Sales stay counted in full.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.daily_member_totals
    ADD COLUMN recorded_external_minor bigint NOT NULL DEFAULT 0
        CHECK (recorded_external_minor >= 0);

GRANT UPDATE (recorded_external_minor) ON retail.daily_member_totals TO retail_producer;
