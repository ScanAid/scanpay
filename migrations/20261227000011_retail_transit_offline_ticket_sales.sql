-- Offline ticket sales (04 §8.4; V2 and V17 for Transit, decided by Mwapsam
-- 27 Dec 2026). A device that has lost its connection sells cash tickets and
-- later syncs each sale. A sale whose checks pass becomes a paid ticket sale
-- on arrival; one that needs a person's decision is held, whole, in
-- `transit_held_ticket_sales`, and an Owner or Manager (`sync.review`) accepts
-- it (it then becomes a paid sale, flagged with why it waited) or rejects it
-- (it stays a record and never becomes a sale).
--
--   * `transit_offline_ticket_sales` marks a ticket sale as made offline: the
--     device, the provisional reference it printed (one a device), when it
--     was made, and the reasons it waited (empty for a sale accepted on
--     arrival). It is recorded while its sale is open, before its tickets,
--     and never changes (SELECT and INSERT only).
--   * An offline sale's tickets keep the structural rules (an open sale, its
--     trip and currency, stops on the route; a fare, when given, is for that
--     route, those stops and that currency), but may join a trip that has
--     departed, been cancelled or is full, at the price the device charged
--     (`fare_id` may be NULL: no fare was in force when it was made), and
--     without a seat number on a numbered trip; a seat number given still
--     fits the trip and is free. They become valid or validated whatever
--     the trip's status (a passenger who boarded when the ticket was sold).
--     Cancelling one still needs a scheduled trip.
--   * Every online ticket keeps every rule: `fare_id` NULL only for an
--     offline sale's ticket.
--   * `transit_held_ticket_sales` moves once, from held to accepted or
--     rejected, which records who decided and when; nothing else changes
--     (the trigger below and column grants), and rows are never deleted.
-- Existing tickets all have a fare; nothing is backfilled.
-- Tested by crates/infra/db/tests/transit_offline_ticket_tables.rs and
-- crates/domains/retail/tests/transit_offline_tickets.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.transit_offline_ticket_sales (
    organization_id  uuid NOT NULL,
    sale_id          uuid NOT NULL,
    device_ref       uuid NOT NULL,
    till_id          uuid NOT NULL,
    provisional_ref  text NOT NULL CHECK (provisional_ref ~ '^P-[A-Z0-9]{1,8}-[0-9]{1,9}$'),
    made_at          timestamptz NOT NULL,
    synced_at        timestamptz NOT NULL,
    flags            text[] NOT NULL DEFAULT '{}'
        CHECK (flags <@ ARRAY['too_old', 'fare_changed', 'trip_full', 'seat_taken',
                              'trip_departed', 'trip_cancelled', 'session_closed']::text[]),
    PRIMARY KEY (organization_id, sale_id),
    UNIQUE (organization_id, device_ref, provisional_ref),
    CHECK (synced_at >= made_at - interval '2 minutes'),
    FOREIGN KEY (organization_id, sale_id)
        REFERENCES retail.transit_ticket_sales (organization_id, id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

-- Marked while its sale is open and before it holds a ticket, so no online
-- sale's tickets are let off their rules afterwards.
CREATE FUNCTION retail.transit_offline_ticket_sales_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.transit_ticket_sales s
                    WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
                      AND s.status = 'open')
       OR EXISTS (SELECT 1 FROM retail.transit_tickets k
                   WHERE k.organization_id = NEW.organization_id AND k.sale_id = NEW.sale_id) THEN
        RAISE EXCEPTION 'ticket sale % is marked offline while open, before its tickets',
            NEW.sale_id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_offline_ticket_sales_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.transit_offline_ticket_sales
    FOR EACH ROW EXECUTE FUNCTION retail.transit_offline_ticket_sales_fit();

ALTER TABLE retail.transit_offline_ticket_sales ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_offline_ticket_sales FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.transit_offline_ticket_sales TO retail_producer;

CREATE POLICY own_organization ON retail.transit_offline_ticket_sales TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE TABLE retail.transit_held_ticket_sales (
    organization_id      uuid NOT NULL,
    sale_id              uuid NOT NULL CHECK (substring(sale_id::text, 15, 1) = '7'),
    trip_id              uuid NOT NULL,
    device_ref           uuid NOT NULL,
    till_id              uuid NOT NULL,
    synced_by_user_id    uuid NOT NULL,
    cashier_session_ref  uuid NOT NULL,
    provisional_ref      text NOT NULL CHECK (provisional_ref ~ '^P-[A-Z0-9]{1,8}-[0-9]{1,9}$'),
    made_at              timestamptz NOT NULL,
    held_at              timestamptz NOT NULL,
    reasons              text[] NOT NULL
        CHECK (cardinality(reasons) >= 1
               AND reasons <@ ARRAY['too_old', 'fare_changed', 'trip_full', 'seat_taken',
                                    'trip_departed', 'trip_cancelled', 'session_closed',
                                    'sale_exists']::text[]),
    currency             char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    tickets              jsonb NOT NULL
        CHECK (jsonb_typeof(tickets) = 'array' AND jsonb_array_length(tickets) BETWEEN 1 AND 20),
    payable_minor        bigint NOT NULL CHECK (payable_minor BETWEEN 1 AND 2000000000),
    cash_received_minor  bigint NOT NULL CHECK (cash_received_minor >= 0),
    change_minor         bigint NOT NULL CHECK (change_minor >= 0),
    status               text NOT NULL DEFAULT 'held'
        CHECK (status IN ('held', 'accepted', 'rejected')),
    resolved_by_user_id  uuid,
    resolved_at          timestamptz,
    reject_reason        text CHECK (reject_reason IS NULL
                                     OR (char_length(reject_reason) BETWEEN 1 AND 200
                                         AND reject_reason = btrim(reject_reason))),
    version              integer NOT NULL DEFAULT 1 CHECK (version > 0),
    PRIMARY KEY (organization_id, sale_id),
    UNIQUE (organization_id, device_ref, provisional_ref),
    CHECK ((status = 'held') = (resolved_by_user_id IS NULL AND resolved_at IS NULL)),
    CHECK ((status = 'rejected') = (reject_reason IS NOT NULL)),
    FOREIGN KEY (organization_id, trip_id)
        REFERENCES retail.transit_trips (organization_id, id),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

CREATE FUNCTION retail.transit_held_ticket_sales_decided_once() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'held' THEN
        RAISE EXCEPTION 'a held ticket sale is decided once' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'held' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a held ticket sale moves to accepted or rejected, its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_held_ticket_sales_decided_once() FROM PUBLIC;

CREATE TRIGGER decided_once BEFORE UPDATE ON retail.transit_held_ticket_sales
    FOR EACH ROW EXECUTE FUNCTION retail.transit_held_ticket_sales_decided_once();

-- The queue, newest first.
CREATE INDEX transit_held_ticket_sales_newest
    ON retail.transit_held_ticket_sales (organization_id, sale_id DESC);

ALTER TABLE retail.transit_held_ticket_sales ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_held_ticket_sales FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.transit_held_ticket_sales TO retail_producer;
GRANT UPDATE (status, resolved_by_user_id, resolved_at, reject_reason, version)
    ON retail.transit_held_ticket_sales TO retail_producer;

CREATE POLICY own_organization ON retail.transit_held_ticket_sales TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- Tickets: an offline sale's are let off the trip, fare-in-force, capacity
-- and seat-required rules; every other ticket keeps them.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.transit_tickets ALTER COLUMN fare_id DROP NOT NULL;

-- As 20261227000005's, with an offline sale's tickets judged on structure
-- only, and a ticket with no fare only for an offline sale.
CREATE OR REPLACE FUNCTION retail.transit_tickets_fit() RETURNS trigger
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
    offline       boolean;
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
    offline := EXISTS (SELECT 1 FROM retail.transit_offline_ticket_sales o
                        WHERE o.organization_id = NEW.organization_id AND o.sale_id = NEW.sale_id);
    -- The trip lock serializes every seat taken on it.
    SELECT t.status, t.route_id, t.seats INTO trip_status, trip_route, trip_seats
      FROM retail.transit_trips t
     WHERE t.organization_id = NEW.organization_id AND t.id = NEW.trip_id
       FOR UPDATE;
    IF NOT offline AND trip_status IS DISTINCT FROM 'scheduled' THEN
        RAISE EXCEPTION 'trip % is not scheduled', NEW.trip_id USING ERRCODE = 'check_violation';
    END IF;
    SELECT r.stop_count INTO stops
      FROM retail.transit_routes r
     WHERE r.organization_id = NEW.organization_id AND r.id = trip_route;
    IF NEW.destination > stops THEN
        RAISE EXCEPTION 'a ticket''s stops are on its trip''s route' USING ERRCODE = 'check_violation';
    END IF;
    IF offline THEN
        IF NEW.fare_id IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM retail.transit_fares f
             WHERE f.organization_id = NEW.organization_id AND f.id = NEW.fare_id
               AND f.route_id = trip_route AND f.origin = NEW.origin
               AND f.destination = NEW.destination AND f.currency = NEW.currency) THEN
            RAISE EXCEPTION 'a ticket''s fare is for its route, stops and currency'
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    SELECT f.id INTO in_force
      FROM retail.transit_fares f
     WHERE f.organization_id = NEW.organization_id AND f.route_id = trip_route
       AND f.origin = NEW.origin AND f.destination = NEW.destination
       AND f.cancelled_at IS NULL AND f.effective_from <= clock_timestamp()
     ORDER BY f.effective_from DESC, f.created_at DESC, f.id DESC
     LIMIT 1;
    IF NEW.fare_id IS NULL OR in_force IS DISTINCT FROM NEW.fare_id OR NOT EXISTS (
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

-- As 20261227000010's, with an offline sale's ticket allowed no seat on a
-- numbered trip (a seat it gives still fits and is free).
CREATE OR REPLACE FUNCTION retail.transit_tickets_seat_fits() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    numbered   boolean;
    trip_seats smallint;
BEGIN
    SELECT t.numbered_seats, t.seats INTO numbered, trip_seats
      FROM retail.transit_trips t
     WHERE t.organization_id = NEW.organization_id AND t.id = NEW.trip_id;
    IF NOT FOUND THEN
        RETURN NEW;
    END IF;
    IF NOT numbered THEN
        IF NEW.seat_no IS NOT NULL THEN
            RAISE EXCEPTION 'trip %: its seats aren''t numbered', NEW.trip_id
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.seat_no IS NULL AND EXISTS (
        SELECT 1 FROM retail.transit_offline_ticket_sales o
         WHERE o.organization_id = NEW.organization_id AND o.sale_id = NEW.sale_id) THEN
        RETURN NEW;
    END IF;
    IF NEW.seat_no IS NULL OR NEW.seat_no > trip_seats THEN
        RAISE EXCEPTION 'trip %: a ticket takes one of its % seats', NEW.trip_id, trip_seats
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM retail.transit_tickets k
                WHERE k.organization_id = NEW.organization_id AND k.trip_id = NEW.trip_id
                  AND k.seat_no = NEW.seat_no
                  AND k.status IN ('pending', 'valid', 'validated')) THEN
        RAISE EXCEPTION 'trip %: seat % is taken', NEW.trip_id, NEW.seat_no
            USING ERRCODE = 'unique_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- As 20261227000006's, with an offline sale's tickets becoming valid or
-- validated whatever their trip's status; cancelling still needs a
-- scheduled trip.
CREATE OR REPLACE FUNCTION retail.transit_tickets_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    trip_status text;
BEGIN
    IF NOT ((OLD.status = 'pending' AND NEW.status IN ('valid', 'voided'))
            OR (OLD.status = 'valid' AND NEW.status IN ('validated', 'cancelled'))) THEN
        RAISE EXCEPTION 'a ticket cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'cancelled'
       OR (NEW.status IN ('valid', 'validated') AND NOT EXISTS (
            SELECT 1 FROM retail.transit_offline_ticket_sales o
             WHERE o.organization_id = OLD.organization_id AND o.sale_id = OLD.sale_id)) THEN
        SELECT t.status INTO trip_status
          FROM retail.transit_trips t
         WHERE t.organization_id = OLD.organization_id AND t.id = OLD.trip_id;
        IF trip_status IS DISTINCT FROM 'scheduled' THEN
            RAISE EXCEPTION 'ticket %: its trip is %', OLD.id, trip_status
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    IF NEW.status = 'validated' AND EXISTS (
        SELECT 1 FROM retail.transit_ticket_refunds r
         WHERE r.organization_id = OLD.organization_id AND r.ticket_id = OLD.id
           AND r.state IN ('requested', 'authorized')) THEN
        RAISE EXCEPTION 'ticket %: a refund of it is open', OLD.id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a ticket change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
