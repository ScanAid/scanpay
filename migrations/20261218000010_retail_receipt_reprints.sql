-- retail's receipt reprints (04 §8.4; POS-09), and the indexes the sales
-- list reads by. Tested by crates/infra/db/tests/reprint_tables.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): a reprint is recorded at a till terminal,
-- with the device's till, by whoever may read that receipt and holds
-- receipt.reprint; each reprint of a receipt takes the next number (1, 2,
-- 3...) under the receipt's row lock, so two at once never share one, and
-- the printout can say "REPRINT 2". A reprint never creates a sale or a new
-- receipt number (04 §8.4).
--
-- The counter is a column of receipts, the one column of a receipt that
-- ever changes: by exactly one, and only together with the reprint row
-- carrying that number (checked at commit). Reprint rows are append-only.
-- 04 lists printed_by_membership_ref; like every retail table so far, the
-- user id is recorded instead (the membership is the user's in this
-- organization), with the device and cashier session.
--
-- The sales list (GET /v1/sales) reads newest first, by created time then
-- id, for the organization or one till session: two indexes.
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
-- receipts.reprint_count: how many times the receipt has been reprinted.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.receipts
    ADD COLUMN reprint_count integer NOT NULL DEFAULT 0 CHECK (reprint_count >= 0);

-- ---------------------------------------------------------------------------
-- receipt_reprints: who reprinted which receipt, when, at which till and
-- device. Numbered per receipt.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.receipt_reprints (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    receipt_id          uuid NOT NULL,
    reprint_no          integer NOT NULL CHECK (reprint_no >= 1),
    till_id             uuid NOT NULL,
    printed_by_user_id  uuid NOT NULL,
    device_ref          uuid NOT NULL,
    cashier_session_ref uuid NOT NULL,
    printed_at          timestamptz NOT NULL,
    UNIQUE (organization_id, receipt_id, reprint_no),
    FOREIGN KEY (receipt_id, organization_id) REFERENCES retail.receipts (id, organization_id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

-- ---------------------------------------------------------------------------
-- Rules.
-- ---------------------------------------------------------------------------

-- A receipt changes only by its reprint counter moving forward by one.
CREATE FUNCTION retail.receipts_only_reprint_count_moves() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF (NEW.id, NEW.organization_id, NEW.sale_id, NEW.till_id, NEW.number, NEW.issued_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.sale_id, OLD.till_id, OLD.number, OLD.issued_at) THEN
        RAISE EXCEPTION 'a receipt is never changed' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.reprint_count <> OLD.reprint_count + 1 THEN
        RAISE EXCEPTION 'a receipt''s reprint count moves forward by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.receipts_only_reprint_count_moves() FROM PUBLIC;

CREATE TRIGGER only_reprint_count_moves BEFORE UPDATE ON retail.receipts
    FOR EACH ROW EXECUTE FUNCTION retail.receipts_only_reprint_count_moves();

-- By commit, the reprint carrying the receipt's new count exists.
CREATE FUNCTION retail.receipts_count_has_its_reprint() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.receipt_reprints p
                    WHERE p.organization_id = NEW.organization_id
                      AND p.receipt_id = NEW.id AND p.reprint_no = NEW.reprint_count) THEN
        RAISE EXCEPTION 'receipt %: reprint % is not recorded', NEW.id, NEW.reprint_count
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.receipts_count_has_its_reprint() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER count_has_its_reprint AFTER UPDATE ON retail.receipts
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.receipts_count_has_its_reprint();

-- A reprint carries its receipt's count, already moved for it. A receipt
-- that isn't visible is left to row-level security and the foreign key.
CREATE FUNCTION retail.receipt_reprints_number_is_count() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    current_count integer;
BEGIN
    SELECT r.reprint_count INTO current_count FROM retail.receipts r
     WHERE r.organization_id = NEW.organization_id AND r.id = NEW.receipt_id;
    IF FOUND AND NEW.reprint_no <> current_count THEN
        RAISE EXCEPTION 'a reprint carries its receipt''s next number'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.receipt_reprints_number_is_count() FROM PUBLIC;

CREATE TRIGGER number_is_count BEFORE INSERT ON retail.receipt_reprints
    FOR EACH ROW EXECUTE FUNCTION retail.receipt_reprints_number_is_count();

-- ---------------------------------------------------------------------------
-- The sales list: newest first, for the organization or one till session.
-- ---------------------------------------------------------------------------

CREATE INDEX pos_sales_newest
    ON retail.pos_sales (organization_id, created_at DESC, id DESC);
CREATE INDEX pos_sales_newest_by_session
    ON retail.pos_sales (organization_id, till_session_id, created_at DESC, id DESC);

-- ---------------------------------------------------------------------------
-- Isolation and grants.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.receipt_reprints ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.receipt_reprints FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.receipt_reprints TO retail_producer;
GRANT UPDATE (reprint_count) ON retail.receipts TO retail_producer;

CREATE POLICY own_organization ON retail.receipt_reprints TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
