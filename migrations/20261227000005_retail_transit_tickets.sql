-- Transit ticket sales, tickets and their tenders (04 §8.4; V2, decided by
-- Mwapsam 27 Dec 2026; this slice chosen the same day: an open sale, then a
-- tender (CR-V20); validation at any till of the organization).
--   * A cashier creates an open ticket sale for one scheduled trip with 1 to
--     20 tickets. Its id is the device's (UUID v7), as a sale's is. Each
--     ticket is a forward stop pair priced from the fare in force, kept on
--     the ticket with the fare's id; the sale keeps the tax in force (V23).
--   * A ticket holds a seat for the whole trip from the moment its sale is
--     created: a trip's live tickets (pending, valid, validated) never pass
--     its seats.
--   * Tenders attach to the sale by a sale's rules (V25). The tender that
--     covers it makes it `paid`, with its receipt number from the till's one
--     series (V28), and its tickets `valid`, in the same transaction, only
--     while the trip is scheduled.
--   * Before any tender a sale can be `voided` with a reason; its tickets are
--     voided with it and their seats are free. Paid and voided are final.
--   * A valid ticket is `validated` once, while its trip is scheduled. Once
--     the trip departs an unvalidated ticket is expired; that is read, never
--     stored.
--   * A ticket sale's cash enters the till session as one `ticket_in`
--     movement a cash tender, the cash kept (received less change).
--   * A trip with a live ticket can't be cancelled.
-- This extends the shared cash movements with a Transit kind; it does not
-- change Retail's or Restaurant's lifecycle (04 §8.4).
-- Tested by crates/infra/db/tests/transit_ticket_tables.rs and
-- crates/domains/retail/tests/transit_tickets.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Ticket sales.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.transit_ticket_sales (
    id                  uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id     uuid NOT NULL,
    trip_id             uuid NOT NULL,
    till_session_id     uuid NOT NULL,
    till_id             uuid NOT NULL,
    status              text NOT NULL CHECK (status IN ('open', 'paid', 'voided')),
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    total_minor         bigint NOT NULL CHECK (total_minor BETWEEN 1 AND 2000000000),
    tax_rate_bp         smallint,
    tax_minor           bigint,
    receipt_number      text CHECK (receipt_number ~ '^[A-Z0-9]{1,8}-[A-Z0-9]{1,8}-[0-9]{6,19}$'),
    completed_at        timestamptz,
    created_by_user_id  uuid NOT NULL,
    device_ref          uuid NOT NULL,
    cashier_session_ref uuid NOT NULL,
    created_at          timestamptz NOT NULL,
    void_reason         text CHECK (void_reason IS NULL
                                    OR (char_length(void_reason) BETWEEN 1 AND 200
                                        AND void_reason = btrim(void_reason))),
    voided_by_user_id   uuid,
    voided_at           timestamptz,
    version             integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, trip_id)
        REFERENCES retail.transit_trips (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id),
    -- The tax part, as a sale keeps it (V23: prices include tax, half up).
    CHECK ((tax_rate_bp IS NULL) = (tax_minor IS NULL)),
    CHECK (tax_rate_bp IS NULL OR (
        tax_rate_bp BETWEEN 0 AND 10000
        AND tax_minor = (total_minor * tax_rate_bp * 2 + (10000 + tax_rate_bp))
                        / (2 * (10000 + tax_rate_bp)))),
    CHECK ((status = 'paid') = (receipt_number IS NOT NULL)),
    CHECK ((status = 'paid') = (completed_at IS NOT NULL)),
    CHECK ((status = 'voided') = (void_reason IS NOT NULL)),
    CHECK ((status = 'voided') = (voided_by_user_id IS NOT NULL)),
    CHECK ((status = 'voided') = (voided_at IS NOT NULL))
);

-- A receipt number is used once in the organization.
CREATE UNIQUE INDEX transit_ticket_sales_receipt_number
    ON retail.transit_ticket_sales (organization_id, receipt_number)
    WHERE receipt_number IS NOT NULL;
-- A till session's open ticket sales (a session cannot close with one).
CREATE INDEX transit_ticket_sales_open_by_session
    ON retail.transit_ticket_sales (organization_id, till_session_id) WHERE status = 'open';

ALTER TABLE retail.transit_ticket_sales ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_ticket_sales FORCE ROW LEVEL SECURITY;

-- A ticket sale is created, then paid or voided: never deleted, and what it
-- charged never changes.
GRANT SELECT, INSERT ON retail.transit_ticket_sales TO retail_producer;
GRANT UPDATE (status, receipt_number, completed_at, void_reason, voided_by_user_id, voided_at,
              version)
    ON retail.transit_ticket_sales TO retail_producer;

CREATE POLICY own_organization ON retail.transit_ticket_sales TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- Tickets: one trip, one forward stop pair, at the fare in force.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.transit_tickets (
    id                     uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id        uuid NOT NULL,
    sale_id                uuid NOT NULL,
    ticket_no              smallint NOT NULL CHECK (ticket_no BETWEEN 1 AND 20),
    trip_id                uuid NOT NULL,
    origin                 smallint NOT NULL CHECK (origin BETWEEN 1 AND 49),
    destination            smallint NOT NULL CHECK (destination BETWEEN 2 AND 50),
    fare_id                uuid NOT NULL,
    currency               char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor           bigint NOT NULL CHECK (amount_minor BETWEEN 1 AND 100000000),
    status                 text NOT NULL
                               CHECK (status IN ('pending', 'valid', 'validated', 'voided')),
    validated_at           timestamptz,
    validated_by_user_id   uuid,
    validated_device_ref   uuid,
    version                integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    UNIQUE (organization_id, sale_id, ticket_no),
    FOREIGN KEY (organization_id, sale_id)
        REFERENCES retail.transit_ticket_sales (organization_id, id),
    FOREIGN KEY (organization_id, trip_id)
        REFERENCES retail.transit_trips (organization_id, id),
    FOREIGN KEY (organization_id, fare_id)
        REFERENCES retail.transit_fares (organization_id, id),
    CHECK (origin < destination),
    -- A validated ticket says when, by whom and on which device; no other does.
    CHECK ((status = 'validated') = (validated_at IS NOT NULL)),
    CHECK ((status = 'validated') = (validated_by_user_id IS NOT NULL)),
    CHECK ((status = 'validated') = (validated_device_ref IS NOT NULL))
);

-- A trip's live tickets, which hold its seats.
CREATE INDEX transit_tickets_live_by_trip
    ON retail.transit_tickets (organization_id, trip_id)
    WHERE status IN ('pending', 'valid', 'validated');

ALTER TABLE retail.transit_tickets ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_tickets FORCE ROW LEVEL SECURITY;

-- A ticket is written with its sale, then becomes valid, validated or
-- voided: never deleted, and its trip, stops and fare never change.
GRANT SELECT, INSERT ON retail.transit_tickets TO retail_producer;
GRANT UPDATE (status, validated_at, validated_by_user_id, validated_device_ref, version)
    ON retail.transit_tickets TO retail_producer;

CREATE POLICY own_organization ON retail.transit_tickets TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A ticket joins its open sale, pending, on the sale's trip while it is
-- scheduled, at that route's fare in force for its stops, in the sale's
-- currency, and only while the trip has a seat for it.
CREATE FUNCTION retail.transit_tickets_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale_status   text;
    sale_trip     uuid;
    sale_currency text;
    trip_status   text;
    trip_route    uuid;
    trip_seats    smallint;
    stops         smallint;
    in_force      uuid;
    live          bigint;
BEGIN
    IF NEW.status <> 'pending' OR NEW.version <> 1 THEN
        RAISE EXCEPTION 'a ticket starts pending, at version 1' USING ERRCODE = 'check_violation';
    END IF;
    SELECT s.status, s.trip_id, s.currency INTO sale_status, sale_trip, sale_currency
      FROM retail.transit_ticket_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id;
    IF sale_status IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'ticket sale % is not open', NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.trip_id <> sale_trip OR NEW.currency <> sale_currency THEN
        RAISE EXCEPTION 'a ticket is for its sale''s trip, in its sale''s currency'
            USING ERRCODE = 'check_violation';
    END IF;
    -- The trip lock serializes every seat taken on it.
    SELECT t.status, t.route_id, t.seats INTO trip_status, trip_route, trip_seats
      FROM retail.transit_trips t
     WHERE t.organization_id = NEW.organization_id AND t.id = NEW.trip_id
       FOR UPDATE;
    IF trip_status IS DISTINCT FROM 'scheduled' THEN
        RAISE EXCEPTION 'trip % is not scheduled', NEW.trip_id USING ERRCODE = 'check_violation';
    END IF;
    SELECT r.stop_count INTO stops
      FROM retail.transit_routes r
     WHERE r.organization_id = NEW.organization_id AND r.id = trip_route;
    IF NEW.destination > stops THEN
        RAISE EXCEPTION 'a ticket''s stops are on its trip''s route' USING ERRCODE = 'check_violation';
    END IF;
    SELECT f.id INTO in_force
      FROM retail.transit_fares f
     WHERE f.organization_id = NEW.organization_id AND f.route_id = trip_route
       AND f.origin = NEW.origin AND f.destination = NEW.destination
       AND f.cancelled_at IS NULL AND f.effective_from <= clock_timestamp()
     ORDER BY f.effective_from DESC, f.created_at DESC, f.id DESC
     LIMIT 1;
    IF in_force IS DISTINCT FROM NEW.fare_id OR NOT EXISTS (
        SELECT 1 FROM retail.transit_fares f
         WHERE f.organization_id = NEW.organization_id AND f.id = NEW.fare_id
           AND f.amount_minor = NEW.amount_minor AND f.currency = NEW.currency) THEN
        RAISE EXCEPTION 'a ticket is priced at the fare in force for its stops'
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT count(*) INTO live
      FROM retail.transit_tickets k
     WHERE k.organization_id = NEW.organization_id AND k.trip_id = NEW.trip_id
       AND k.status IN ('pending', 'valid', 'validated');
    IF live >= trip_seats THEN
        RAISE EXCEPTION 'trip % is full', NEW.trip_id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_tickets_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.transit_tickets
    FOR EACH ROW EXECUTE FUNCTION retail.transit_tickets_fit();

-- At commit, a ticket sale holds 1 to 20 tickets that add up to its total.
CREATE FUNCTION retail.transit_ticket_sales_tickets_match_total() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale    uuid;
    total   bigint;
    summed  numeric;
    held    bigint;
BEGIN
    -- Each table's row names the sale its own way; only the branch for the
    -- table that fired is evaluated.
    IF TG_TABLE_NAME = 'transit_ticket_sales' THEN
        sale := NEW.id;
    ELSE
        sale := NEW.sale_id;
    END IF;
    SELECT s.total_minor INTO total
      FROM retail.transit_ticket_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = sale;
    SELECT coalesce(sum(k.amount_minor), 0), count(*) INTO summed, held
      FROM retail.transit_tickets k
     WHERE k.organization_id = NEW.organization_id AND k.sale_id = sale;
    IF held NOT BETWEEN 1 AND 20 OR summed <> total THEN
        RAISE EXCEPTION 'ticket sale %: 1 to 20 tickets adding up to its total', sale
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_sales_tickets_match_total() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER tickets_match_total AFTER INSERT ON retail.transit_ticket_sales
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_sales_tickets_match_total();
CREATE CONSTRAINT TRIGGER tickets_match_total AFTER INSERT ON retail.transit_tickets
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_sales_tickets_match_total();

-- A ticket moves from pending to valid (its trip still scheduled) or to
-- voided, and from valid to validated (its trip still scheduled); validated
-- and voided are final.
CREATE FUNCTION retail.transit_tickets_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    trip_status text;
BEGIN
    IF NOT ((OLD.status = 'pending' AND NEW.status IN ('valid', 'voided'))
            OR (OLD.status = 'valid' AND NEW.status = 'validated')) THEN
        RAISE EXCEPTION 'a ticket cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status IN ('valid', 'validated') THEN
        SELECT t.status INTO trip_status
          FROM retail.transit_trips t
         WHERE t.organization_id = OLD.organization_id AND t.id = OLD.trip_id;
        IF trip_status IS DISTINCT FROM 'scheduled' THEN
            RAISE EXCEPTION 'ticket %: its trip is %', OLD.id, trip_status
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a ticket change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_tickets_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.transit_tickets
    FOR EACH ROW EXECUTE FUNCTION retail.transit_tickets_transition();

-- ---------------------------------------------------------------------------
-- Tenders, by a sale's rules.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.transit_ticket_tenders (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    sale_id             uuid NOT NULL,
    origin              text NOT NULL CHECK (origin IN ('cash', 'recorded_external')),
    currency            char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor        bigint NOT NULL CHECK (amount_minor > 0),
    cash_received_minor bigint NOT NULL,
    change_minor        bigint NOT NULL CHECK (change_minor >= 0),
    method              text,
    reference           text,
    recorded_by_user_id uuid NOT NULL,
    recorded_at         timestamptz NOT NULL,
    FOREIGN KEY (organization_id, sale_id)
        REFERENCES retail.transit_ticket_sales (organization_id, id),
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
CREATE INDEX transit_ticket_tenders_by_sale
    ON retail.transit_ticket_tenders (organization_id, sale_id);

ALTER TABLE retail.transit_ticket_tenders ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_ticket_tenders FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.transit_ticket_tenders TO retail_producer;

CREATE POLICY own_organization ON retail.transit_ticket_tenders TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A tender joins an open ticket sale, in its currency, never past its total,
-- and a sale takes at most 10.
CREATE FUNCTION retail.transit_ticket_tenders_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sale_status   text;
    sale_currency text;
    sale_total    bigint;
    applied       numeric;
    held          bigint;
BEGIN
    SELECT s.status, s.currency, s.total_minor INTO sale_status, sale_currency, sale_total
      FROM retail.transit_ticket_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
       FOR UPDATE;
    IF sale_status IS DISTINCT FROM 'open' THEN
        RAISE EXCEPTION 'ticket sale % is not open', NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.currency <> sale_currency THEN
        RAISE EXCEPTION 'a tender is in its sale''s currency' USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0), count(*) INTO applied, held
      FROM retail.transit_ticket_tenders t
     WHERE t.organization_id = NEW.organization_id AND t.sale_id = NEW.sale_id;
    IF applied + NEW.amount_minor > sale_total THEN
        RAISE EXCEPTION 'ticket sale %: its tenders can''t add up to more than it charges',
            NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    IF held >= 10 THEN
        RAISE EXCEPTION 'ticket sale %: a sale takes at most 10 tenders', NEW.sale_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_tenders_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.transit_ticket_tenders
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_tenders_fit();

-- At commit, a ticket sale its tenders cover is paid.
CREATE FUNCTION retail.transit_ticket_sale_covered_is_paid() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM retail.transit_ticket_sales s
                WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
                  AND s.status = 'open'
                  AND s.total_minor = (SELECT coalesce(sum(t.amount_minor), 0)
                                         FROM retail.transit_ticket_tenders t
                                        WHERE t.organization_id = s.organization_id
                                          AND t.sale_id = s.id)) THEN
        RAISE EXCEPTION 'ticket sale % is covered by its tenders and must be paid',
            NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_sale_covered_is_paid() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER covered_is_paid AFTER INSERT ON retail.transit_ticket_tenders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_sale_covered_is_paid();

-- A ticket sale moves from open to paid (its tenders cover it exactly) or to
-- voided (it holds no tender); paid and voided are final.
CREATE FUNCTION retail.transit_ticket_sales_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    applied numeric;
    held    bigint;
BEGIN
    IF OLD.status <> 'open' THEN
        RAISE EXCEPTION 'ticket sale % is %', OLD.id, OLD.status USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(t.amount_minor), 0), count(*) INTO applied, held
      FROM retail.transit_ticket_tenders t
     WHERE t.organization_id = OLD.organization_id AND t.sale_id = OLD.id;
    IF NEW.status = 'paid' THEN
        IF applied <> OLD.total_minor THEN
            RAISE EXCEPTION 'ticket sale %: its tenders must cover it exactly', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSIF NEW.status = 'voided' THEN
        IF held <> 0 THEN
            RAISE EXCEPTION 'ticket sale %: a sale with a tender can''t be voided', OLD.id
                USING ERRCODE = 'check_violation';
        END IF;
    ELSE
        RAISE EXCEPTION 'a ticket sale cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a ticket sale change moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_sales_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.transit_ticket_sales
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_sales_transition();

-- At commit, a paid sale's tickets are all valid or validated, and a voided
-- sale's all voided.
CREATE FUNCTION retail.transit_ticket_sales_tickets_follow() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM retail.transit_tickets k
                WHERE k.organization_id = NEW.organization_id AND k.sale_id = NEW.id
                  AND NOT CASE NEW.status
                              WHEN 'paid' THEN k.status IN ('valid', 'validated')
                              WHEN 'voided' THEN k.status = 'voided'
                              ELSE k.status = 'pending'
                          END) THEN
        RAISE EXCEPTION 'ticket sale %: its tickets follow it (paid: valid; voided: voided)',
            NEW.id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_sales_tickets_follow() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER tickets_follow AFTER UPDATE ON retail.transit_ticket_sales
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_sales_tickets_follow();

-- ---------------------------------------------------------------------------
-- Trips: one holding a live ticket (pending, valid or validated) can't be
-- cancelled.
-- ---------------------------------------------------------------------------

CREATE FUNCTION retail.transit_trips_cancel_without_tickets() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.status = 'cancelled' AND EXISTS (
        SELECT 1 FROM retail.transit_tickets k
         WHERE k.organization_id = OLD.organization_id AND k.trip_id = OLD.id
           AND k.status IN ('pending', 'valid', 'validated')) THEN
        RAISE EXCEPTION 'trip % has tickets', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_trips_cancel_without_tickets() FROM PUBLIC;

CREATE TRIGGER cancel_without_tickets BEFORE UPDATE ON retail.transit_trips
    FOR EACH ROW EXECUTE FUNCTION retail.transit_trips_cancel_without_tickets();

-- ---------------------------------------------------------------------------
-- Cash: a ticket sale's cash kept, one movement a cash tender.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.cash_movements DROP CONSTRAINT cash_movements_kind_check;
ALTER TABLE retail.cash_movements
    ADD CONSTRAINT cash_movements_kind_check
        CHECK (kind IN ('float_in', 'sale_in', 'change_out', 'refund_out', 'abandon_out',
                        'bill_in', 'ticket_in'));
