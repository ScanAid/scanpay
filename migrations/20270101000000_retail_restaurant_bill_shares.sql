-- Restaurant bill shares (04 §8.4; V32; the menu and guest-ordering design,
-- M2, approved by Mwapsam 31 Dec 2026): one bill, several payments. The split
-- moves from the bill to its payments, so guests can share a dish, and split
-- again after someone has paid.
--   * `restaurant_bill_shares`: what one person is paying. `items` (named
--     units of dishes, or part of one), `equal`, or `all` that is still owed.
--     It is `held`, then `paid` or `released`; both are final.
--   * `restaurant_bill_share_items`: which unit of which line, and how much
--     of it. "2 x bream" is two units.
--   * `restaurant_bill_tenders.share_id`: a payment pays one share, whole.
-- What the database refuses, whatever the code does:
--   * held plus paid shares past the bill's total, or past the price of one
--     unit of a dish; more than 50 held or paid shares a bill;
--   * an equal share that is not what was owed divided by the people, rounded
--     down, the last one taking what is left;
--   * a payment for anything but a held share's exact amount, or a second one;
--   * part of a bill paid in cash, or by any method but card or mobile money
--     (Mwapsam, 31 Dec 2026). A share that is the whole bill takes any tender;
--   * a paid or voided bill with a share still held.
-- Each share's tax is fixed when it is paid, by running total: the tax on all
-- that is paid up to and including it, less what earlier shares took.
-- Nothing here starts a payment: a tender is still what staff record (V25).
-- A bill split the old way (`split_id`), and a payment that names no share,
-- work as before; a bill never mixes payments with and without a share.
-- Only Restaurant's own objects change. No backfill: both tables start empty.
-- Tested by crates/infra/db/tests/restaurant_bill_share_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Shares.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bill_shares (
    id                 uuid NOT NULL,
    organization_id    uuid NOT NULL,
    bill_id            uuid NOT NULL,
    kind               text NOT NULL CHECK (kind IN ('items', 'equal', 'all')),
    currency           char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor       bigint NOT NULL CHECK (amount_minor BETWEEN 1 AND 1000000000),
    -- An equal share: what was owed when the people agreed to split it, and
    -- how many they were.
    equal_of_minor     bigint,
    equal_count        smallint CHECK (equal_count BETWEEN 2 AND 50),
    state              text NOT NULL CHECK (state IN ('held', 'paid', 'released')),
    held_until         timestamptz NOT NULL,
    tax_minor          bigint CHECK (tax_minor >= 0),
    receipt_number     text CHECK (receipt_number ~ '^[A-Z0-9]{1,8}-[A-Z0-9]{1,8}-[0-9]{6,19}$'),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    paid_at            timestamptz,
    released_at        timestamptz,
    version            integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    -- What items and tenders point at, so each is of the share's own bill.
    UNIQUE (organization_id, bill_id, id),
    FOREIGN KEY (organization_id, bill_id)
        REFERENCES retail.restaurant_bills (organization_id, id),
    CHECK (held_until > created_at),
    CHECK ((kind = 'equal') = (equal_of_minor IS NOT NULL)),
    CHECK ((kind = 'equal') = (equal_count IS NOT NULL)),
    CHECK ((state = 'paid') = (receipt_number IS NOT NULL)),
    CHECK ((state = 'paid') = (paid_at IS NOT NULL)),
    CHECK ((state = 'released') = (released_at IS NOT NULL)),
    CHECK (state = 'paid' OR tax_minor IS NULL)
);
CREATE UNIQUE INDEX restaurant_bill_shares_receipt_number
    ON retail.restaurant_bill_shares (organization_id, receipt_number)
    WHERE receipt_number IS NOT NULL;

ALTER TABLE retail.restaurant_bill_shares ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_shares FORCE ROW LEVEL SECURITY;

-- A share is made, then paid or released: never deleted, and what it is for
-- never changes.
GRANT SELECT, INSERT ON retail.restaurant_bill_shares TO retail_producer;
GRANT UPDATE (state, tax_minor, receipt_number, paid_at, released_at, version)
    ON retail.restaurant_bill_shares TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bill_shares TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- What an `items` share is for. Written only with their share.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_bill_share_items (
    organization_id uuid NOT NULL,
    bill_id         uuid NOT NULL,
    share_id        uuid NOT NULL,
    line_no         smallint NOT NULL,
    unit_no         integer NOT NULL CHECK (unit_no > 0),
    amount_minor    bigint NOT NULL CHECK (amount_minor > 0),
    PRIMARY KEY (organization_id, share_id, line_no, unit_no),
    FOREIGN KEY (organization_id, bill_id, share_id)
        REFERENCES retail.restaurant_bill_shares (organization_id, bill_id, id),
    FOREIGN KEY (organization_id, bill_id, line_no)
        REFERENCES retail.restaurant_bill_lines (organization_id, bill_id, line_no)
);
-- What is already taken of one unit.
CREATE INDEX restaurant_bill_share_items_by_unit
    ON retail.restaurant_bill_share_items (organization_id, bill_id, line_no, unit_no);

ALTER TABLE retail.restaurant_bill_share_items ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_bill_share_items FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.restaurant_bill_share_items TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_bill_share_items TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- A payment pays one share, once. Empty on every payment made before this,
-- and on one that pays a bill without shares.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.restaurant_bill_tenders
    ADD COLUMN share_id uuid,
    ADD CONSTRAINT restaurant_bill_tenders_share_fkey FOREIGN KEY (organization_id, bill_id, share_id)
        REFERENCES retail.restaurant_bill_shares (organization_id, bill_id, id);
CREATE UNIQUE INDEX restaurant_bill_tenders_once_per_share
    ON retail.restaurant_bill_tenders (organization_id, share_id) WHERE share_id IS NOT NULL;

-- ---------------------------------------------------------------------------
-- Making a share. The bill's row is locked, so two people take turns and the
-- second sees what the first holds.
-- ---------------------------------------------------------------------------

CREATE FUNCTION retail.restaurant_bill_shares_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill      retail.restaurant_bills%ROWTYPE;
    taken     bigint;
    live      bigint;
    owed      bigint;
    each_pays bigint;
BEGIN
    IF NEW.state <> 'held' OR NEW.version <> 1 THEN
        RAISE EXCEPTION 'a share starts held' USING ERRCODE = 'check_violation';
    END IF;
    SELECT * INTO bill FROM retail.restaurant_bills b
     WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id
       FOR UPDATE;
    IF bill.status IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'bill % is not open', NEW.bill_id USING ERRCODE = 'check_violation';
    END IF;
    IF bill.split_id IS NOT NULL THEN
        RAISE EXCEPTION 'bill %: a part of a split takes no shares', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.currency <> bill.currency THEN
        RAISE EXCEPTION 'a share is in its bill''s currency' USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM retail.restaurant_bill_tenders t
                WHERE t.organization_id = NEW.organization_id AND t.bill_id = NEW.bill_id
                  AND t.share_id IS NULL) THEN
        RAISE EXCEPTION 'bill %: it already has a payment without a share', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;

    SELECT coalesce(sum(s.amount_minor), 0), count(*) INTO taken, live
      FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
       AND s.state <> 'released';
    owed := bill.total_minor - taken;
    IF NEW.amount_minor > owed THEN
        RAISE EXCEPTION 'bill %: its shares can''t add up to more than it charges', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF live >= 50 THEN
        RAISE EXCEPTION 'bill %: a bill takes at most 50 shares', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;

    IF NEW.kind = 'all' THEN
        IF NEW.amount_minor <> owed THEN
            RAISE EXCEPTION 'bill %: one who pays all pays what is still owed', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.kind = 'equal' THEN
        IF NEW.equal_of_minor NOT BETWEEN owed AND bill.total_minor THEN
            RAISE EXCEPTION 'bill %: an equal split is of what was owed', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
        -- Rounded down; whoever would leave only the remainder takes it too.
        each_pays := NEW.equal_of_minor / NEW.equal_count;
        IF owed - each_pays <= NEW.equal_of_minor % NEW.equal_count THEN
            each_pays := owed;
        END IF;
        IF NEW.amount_minor <> each_pays THEN
            RAISE EXCEPTION 'bill %: an equal share is rounded down, and the last takes what is left',
                NEW.bill_id USING ERRCODE = 'check_violation';
        END IF;
    ELSIF EXISTS (SELECT 1 FROM retail.restaurant_bill_shares s
                   WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
                     AND s.kind = 'equal' AND s.state = 'paid') THEN
        -- Nobody can say which dishes an equal share paid for.
        RAISE EXCEPTION 'bill %: no share by items once an equal share is paid', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_shares_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.restaurant_bill_shares
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_shares_fit();

-- One unit of a dish is never taken past its price, by however many people.
CREATE FUNCTION retail.restaurant_bill_share_items_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    share_state text;
    unit_price  bigint;
    units       integer;
    taken       numeric;
BEGIN
    PERFORM 1 FROM retail.restaurant_bills b
      WHERE b.organization_id = NEW.organization_id AND b.id = NEW.bill_id
        FOR UPDATE;
    SELECT s.state INTO share_state FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.share_id;
    IF share_state IS DISTINCT FROM 'held' THEN
        RAISE EXCEPTION 'share %: its dishes are written when it is made', NEW.share_id
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT l.unit_price_minor, l.quantity INTO unit_price, units
      FROM retail.restaurant_bill_lines l
     WHERE l.organization_id = NEW.organization_id AND l.bill_id = NEW.bill_id
       AND l.line_no = NEW.line_no;
    IF units IS NULL OR NEW.unit_no > units THEN
        RAISE EXCEPTION 'bill %: line % has no unit %', NEW.bill_id, NEW.line_no, NEW.unit_no
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(i.amount_minor), 0) INTO taken
      FROM retail.restaurant_bill_share_items i
      JOIN retail.restaurant_bill_shares s ON s.organization_id = i.organization_id
                                          AND s.id = i.share_id
     WHERE i.organization_id = NEW.organization_id AND i.bill_id = NEW.bill_id
       AND i.line_no = NEW.line_no AND i.unit_no = NEW.unit_no AND s.state <> 'released';
    IF taken + NEW.amount_minor > unit_price THEN
        RAISE EXCEPTION 'bill %: line % unit % can''t be shared past its price',
            NEW.bill_id, NEW.line_no, NEW.unit_no USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_share_items_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.restaurant_bill_share_items
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_share_items_fit();

-- At commit, an `items` share is exactly its dishes, and no other kind has any.
CREATE FUNCTION retail.restaurant_bill_share_items_match() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    share  uuid;
    wanted bigint;
    listed numeric;
BEGIN
    -- Only the branch taken reads its field, so each table names its own.
    IF TG_TABLE_NAME = 'restaurant_bill_shares' THEN
        share := NEW.id;
    ELSE
        share := NEW.share_id;
    END IF;
    SELECT CASE WHEN s.kind = 'items' THEN s.amount_minor END INTO wanted
      FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.id = share;
    SELECT sum(i.amount_minor) INTO listed FROM retail.restaurant_bill_share_items i
     WHERE i.organization_id = NEW.organization_id AND i.share_id = share;
    IF listed IS DISTINCT FROM wanted THEN
        RAISE EXCEPTION 'share %: a share by items adds up to its dishes, and no other names any',
            share USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_share_items_match() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER items_match AFTER INSERT ON retail.restaurant_bill_shares
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_share_items_match();
CREATE CONSTRAINT TRIGGER items_match AFTER INSERT ON retail.restaurant_bill_share_items
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_share_items_match();

-- ---------------------------------------------------------------------------
-- Paying and releasing a share.
-- ---------------------------------------------------------------------------

-- The tax part of an amount that includes it, half up: the rule
-- `restaurant_bills` checks its own tax by (V23).
CREATE FUNCTION retail.restaurant_tax_part(amount bigint, rate_bp smallint) RETURNS bigint
    LANGUAGE sql IMMUTABLE
    SET search_path = pg_catalog
AS $function$
    SELECT (amount * rate_bp * 2 + (10000 + rate_bp)) / (2 * (10000 + rate_bp))
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_tax_part(bigint, smallint) FROM PUBLIC;
-- The check below runs as the writer, so retail's producer may call it.
GRANT EXECUTE ON FUNCTION retail.restaurant_tax_part(bigint, smallint) TO retail_producer;

CREATE FUNCTION retail.restaurant_bill_shares_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill        retail.restaurant_bills%ROWTYPE;
    has_tender  boolean;
    paid_before bigint;
BEGIN
    SELECT * INTO bill FROM retail.restaurant_bills b
     WHERE b.organization_id = OLD.organization_id AND b.id = OLD.bill_id
       FOR UPDATE;
    IF OLD.state <> 'held' THEN
        RAISE EXCEPTION 'share % is %', OLD.id, OLD.state USING ERRCODE = 'check_violation';
    END IF;
    IF bill.status <> 'open' THEN
        RAISE EXCEPTION 'bill % is not open', OLD.bill_id USING ERRCODE = 'check_violation';
    END IF;
    SELECT EXISTS (SELECT 1 FROM retail.restaurant_bill_tenders t
                    WHERE t.organization_id = OLD.organization_id AND t.share_id = OLD.id)
      INTO has_tender;
    IF NEW.state = 'paid' THEN
        IF NOT has_tender THEN
            RAISE EXCEPTION 'share %: it is paid only by its payment', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
        SELECT coalesce(sum(s.amount_minor), 0) INTO paid_before
          FROM retail.restaurant_bill_shares s
         WHERE s.organization_id = OLD.organization_id AND s.bill_id = OLD.bill_id
           AND s.state = 'paid';
        IF NEW.tax_minor IS DISTINCT FROM
               retail.restaurant_tax_part(paid_before + OLD.amount_minor, bill.tax_rate_bp)
               - retail.restaurant_tax_part(paid_before, bill.tax_rate_bp) THEN
            RAISE EXCEPTION 'share %: its tax is the tax on all paid so far, less what earlier shares took',
                OLD.id USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.state = 'released' THEN
        IF has_tender THEN
            RAISE EXCEPTION 'share %: a share with a payment is not released', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        RAISE EXCEPTION 'a share cannot move from % to %', OLD.state, NEW.state
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a share change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_shares_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.restaurant_bill_shares
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_bill_shares_transition();

-- As before for a payment that names no share (at most 10 a bill), except
-- that a bill with shares takes none. One that names a share pays that held
-- share exactly, and part of a bill is paid by card or mobile money only.
CREATE OR REPLACE FUNCTION retail.restaurant_bill_tenders_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    bill_status   text;
    bill_currency text;
    bill_total    bigint;
    applied       numeric;
    held          bigint;
    share_state   text;
    share_amount  bigint;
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
    IF NEW.share_id IS NULL THEN
        IF held >= 10 THEN
            RAISE EXCEPTION 'bill %: a bill takes at most 10 tenders', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
        IF EXISTS (SELECT 1 FROM retail.restaurant_bill_shares s
                    WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
                      AND s.state <> 'released') THEN
            RAISE EXCEPTION 'bill %: it is paid by its shares', NEW.bill_id
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;

    SELECT s.state, s.amount_minor INTO share_state, share_amount
      FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.bill_id
       AND s.id = NEW.share_id;
    IF share_state IS DISTINCT FROM 'held' THEN
        RAISE EXCEPTION 'share %: only a held share of this bill is paid', NEW.share_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.amount_minor <> share_amount THEN
        RAISE EXCEPTION 'share %: its payment is exactly its amount', NEW.share_id
            USING ERRCODE = 'check_violation';
    END IF;
    IF share_amount <> bill_total
       AND (NEW.origin <> 'recorded_external'
            OR NEW.method IS NULL OR NEW.method NOT IN ('card', 'mobile_money')) THEN
        RAISE EXCEPTION 'bill %: part of a bill is paid by card or mobile money only', NEW.bill_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- At commit, a share that has its payment is paid.
CREATE FUNCTION retail.restaurant_bill_share_tendered_is_paid() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_bill_shares s
                    WHERE s.organization_id = NEW.organization_id AND s.id = NEW.share_id
                      AND s.state = 'paid') THEN
        RAISE EXCEPTION 'share % has its payment and must be paid with its receipt', NEW.share_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_share_tendered_is_paid() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER share_is_paid AFTER INSERT ON retail.restaurant_bill_tenders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (NEW.share_id IS NOT NULL)
    EXECUTE FUNCTION retail.restaurant_bill_share_tendered_is_paid();

-- At commit, a bill that is paid or voided holds no share, and a paid bill's
-- paid shares, if it has any, are its total.
CREATE FUNCTION retail.restaurant_bill_shares_settled() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    still_held bigint;
    paid       numeric;
BEGIN
    SELECT count(*) FILTER (WHERE s.state = 'held'),
           sum(s.amount_minor) FILTER (WHERE s.state = 'paid')
      INTO still_held, paid
      FROM retail.restaurant_bill_shares s
     WHERE s.organization_id = NEW.organization_id AND s.bill_id = NEW.id;
    IF still_held > 0 THEN
        RAISE EXCEPTION 'bill %: a share is still held', NEW.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'paid' AND paid <> NEW.total_minor THEN
        RAISE EXCEPTION 'bill %: its paid shares are its total', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_bill_shares_settled() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER shares_settled AFTER UPDATE ON retail.restaurant_bills
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW WHEN (NEW.status <> 'open')
    EXECUTE FUNCTION retail.restaurant_bill_shares_settled();
