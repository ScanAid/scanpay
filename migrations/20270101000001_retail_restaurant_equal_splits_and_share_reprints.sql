-- Two things a bill paid by shares needs (04 §8.4; V32, M2; POS-09), found in
-- review after `20270101000000`:
--   * `restaurant_bill_shares.equal_first_share_id`: which equal split a share
--     belongs to, by the split's first share. Without it, a split could be
--     joined by more people than it was made for once another share of the
--     bill was released. A split now gives out what was owed when it was made
--     and no more; when more is owed than it has left, it is joined no longer.
--   * `restaurant_bill_reprints.share_id`: whose receipt was reprinted. Each
--     payment of a bill has its own receipt, so each is numbered 1, 2, 3 ...
--     by itself, and a paid share's is reprinted also while others still have
--     to pay. A bill paid without shares is reprinted as before.
-- No table a shop uses changes. No backfill: reprints made before this are of
-- bills paid without shares, and no equal share exists before this runs (the
-- API that makes shares is deployed after it).
-- Tested by crates/infra/db/tests/restaurant_bill_share_tables.rs and
-- restaurant_bill_reprint_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Which equal split a share belongs to. The first share names itself.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.restaurant_bill_shares
    ADD COLUMN equal_first_share_id uuid,
    ADD CONSTRAINT restaurant_bill_shares_equal_split
        CHECK ((kind = 'equal') = (equal_first_share_id IS NOT NULL)),
    ADD CONSTRAINT restaurant_bill_shares_equal_first_fkey
        FOREIGN KEY (organization_id, bill_id, equal_first_share_id)
        REFERENCES retail.restaurant_bill_shares (organization_id, bill_id, id);

-- Runs after `fit` (triggers fire in name order), which has locked the bill
-- and checked the amount.
CREATE FUNCTION retail.restaurant_bill_shares_split_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    owed        bigint;
    given       bigint;
    first_share retail.restaurant_bill_shares%ROWTYPE;
BEGIN
    SELECT b.total_minor - coalesce((SELECT sum(s.amount_minor)
                                       FROM retail.restaurant_bill_shares s
                                      WHERE s.organization_id = b.organization_id
                                        AND s.bill_id = b.id AND s.state <> 'released'), 0)
      INTO owed
      FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id;
    IF NEW.equal_first_share_id = NEW.id THEN
        IF NEW.equal_of_minor <> owed THEN
            RAISE EXCEPTION 'bill %: a new equal split is of what is owed', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    SELECT * INTO first_share FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
       AND s.id = NEW.equal_first_share_id AND s.equal_first_share_id = s.id;
    IF first_share.id IS NULL
       OR first_share.equal_of_minor <> NEW.equal_of_minor
       OR first_share.equal_count <> NEW.equal_count THEN
        RAISE EXCEPTION 'bill %: an equal share names its split''s first share', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(s.amount_minor), 0) INTO given
      FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
       AND s.equal_first_share_id = NEW.equal_first_share_id AND s.state <> 'released';
    IF owed > NEW.equal_of_minor - given THEN
        RAISE EXCEPTION 'bill %: more is owed than this equal split has left', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_shares_split_fit() FROM PUBLIC;

CREATE TRIGGER split_fit BEFORE INSERT ON retail.restaurant_bill_shares
    FOR EACH ROW WHEN (NEW.kind = 'equal')
    EXECUTE FUNCTION retail.restaurant_bill_shares_split_fit();

-- ---------------------------------------------------------------------------
-- Whose receipt a reprint is of. Empty for a bill paid without shares.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.restaurant_bill_reprints
    ADD COLUMN share_id uuid,
    ADD CONSTRAINT restaurant_bill_reprints_share_fkey FOREIGN KEY (organization_id, bill_id, share_id)
        REFERENCES retail.restaurant_bill_shares (organization_id, bill_id, id),
    DROP CONSTRAINT restaurant_bill_reprints_organization_id_bill_id_reprint_no_key,
    ADD CONSTRAINT restaurant_bill_reprints_once_per_receipt
        UNIQUE NULLS NOT DISTINCT (organization_id, bill_id, share_id, reprint_no);

-- A reprint is of a receipt that was issued, and takes that receipt's next
-- number. A bill that isn't visible is left to row-level security and the
-- foreign key.
CREATE OR REPLACE FUNCTION retail.restaurant_bill_reprints_continue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill_status text;
    last_no     integer;
BEGIN
    SELECT b.status INTO bill_status FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    IF NEW.share_id IS NULL THEN
        IF bill_status <> 'paid' THEN
            RAISE EXCEPTION 'bill %: only a paid bill''s receipt is reprinted', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
        IF EXISTS (SELECT 1 FROM retail.restaurant_bill_shares s
                    WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
                      AND s.state = 'paid') THEN
            RAISE EXCEPTION 'bill %: it was paid by shares, so a reprint names one', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NOT EXISTS (SELECT 1 FROM retail.restaurant_bill_shares s
                       WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
                         AND s.id = NEW.share_id AND s.state = 'paid') THEN
        RAISE EXCEPTION 'bill %: only a paid share''s receipt is reprinted', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(max(p.reprint_no), 0) INTO last_no
      FROM retail.restaurant_bill_reprints p
     WHERE p.organization_id = NEW.organization_id AND p.bill_id = NEW.bill_id
       AND p.share_id IS NOT DISTINCT FROM NEW.share_id;
    IF NEW.reprint_no <> last_no + 1 THEN
        RAISE EXCEPTION 'bill %: the next reprint is %', NEW.bill_id, last_no + 1
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
