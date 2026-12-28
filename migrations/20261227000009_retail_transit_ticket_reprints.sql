-- Transit ticket sale reprints (04 §8.4; V2; POS-09; decided by Mwapsam 27
-- Dec 2026): a paid ticket sale's receipt is found by its number and
-- reprinted at a till terminal, by the same rule as a sale's and a
-- Restaurant bill's (`receipt.reprint`; `sale.read`, or `sale.read_own` for a
-- till session the cashier opened). A reprint never creates a sale, a ticket
-- or a new receipt number.
--   * One row a reprint, numbered per ticket sale 1, 2, 3 ...: each continues
--     the last (the command takes the sale's row lock first, so two at once
--     get consecutive numbers; the unique key is the backstop).
--   * Only a paid sale is reprinted: an open or voided one has no receipt
--     number.
--   * Append-only: no UPDATE or DELETE grant.
-- Tested by crates/infra/db/tests/transit_ticket_reprint_tables.rs and
-- crates/domains/retail/tests/transit_ticket_receipts.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.transit_ticket_sale_reprints (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    sale_id             uuid NOT NULL,
    reprint_no          integer NOT NULL CHECK (reprint_no >= 1),
    till_id             uuid NOT NULL,
    printed_by_user_id  uuid NOT NULL,
    device_ref          uuid NOT NULL,
    cashier_session_ref uuid NOT NULL,
    printed_at          timestamptz NOT NULL,
    UNIQUE (organization_id, sale_id, reprint_no),
    FOREIGN KEY (organization_id, sale_id)
        REFERENCES retail.transit_ticket_sales (organization_id, id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

-- A reprint is of a paid ticket sale and takes its next number. A sale that isn't
-- visible is left to row-level security and the foreign key.
CREATE FUNCTION retail.transit_ticket_sale_reprints_continue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale_status text;
    last_no     integer;
BEGIN
    SELECT b.status INTO sale_status FROM retail.transit_ticket_sales b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.sale_id;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    IF sale_status <> 'paid' THEN
        RAISE EXCEPTION 'ticket sale %: only a paid sale''s receipt is reprinted', NEW.sale_id
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(max(p.reprint_no), 0) INTO last_no
      FROM retail.transit_ticket_sale_reprints p
     WHERE p.organization_id = NEW.organization_id AND p.sale_id = NEW.sale_id;
    IF NEW.reprint_no <> last_no + 1 THEN
        RAISE EXCEPTION 'ticket sale %: the next reprint is %', NEW.sale_id, last_no + 1
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_sale_reprints_continue() FROM PUBLIC;

CREATE TRIGGER reprints_continue BEFORE INSERT ON retail.transit_ticket_sale_reprints
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_sale_reprints_continue();

ALTER TABLE retail.transit_ticket_sale_reprints ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_ticket_sale_reprints FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.transit_ticket_sale_reprints TO retail_producer;

CREATE POLICY own_organization ON retail.transit_ticket_sale_reprints TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
