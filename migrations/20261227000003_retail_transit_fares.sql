-- Transit fares (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). A fare is the
-- price of a journey forward along one route, from an origin stop to a later
-- destination stop (the return journey is its own route). Each change is a
-- new row with a start time, now or later, never an edit; the fare in force
-- for a pair is the latest row that has started and isn't cancelled, a
-- later-created row winning a tie. A row that hasn't started may be
-- cancelled, once; one that has started never changes. Rows never close or
-- restore one another (05 time-based policy). A pair with no fare in force
-- can't be sold. Tickets (a later slice) keep the fare they were sold at.
-- Tested by crates/infra/db/tests/transit_fare_tables.rs and
-- crates/domains/retail/tests/transit_fares.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.transit_fares (
    id                   uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id      uuid NOT NULL,
    route_id             uuid NOT NULL,
    origin               smallint NOT NULL CHECK (origin BETWEEN 1 AND 49),
    destination          smallint NOT NULL CHECK (destination BETWEEN 2 AND 50),
    amount_minor         bigint NOT NULL CHECK (amount_minor BETWEEN 1 AND 100000000),
    currency             char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    effective_from       timestamptz NOT NULL,
    created_by_user_id   uuid NOT NULL,
    created_at           timestamptz NOT NULL,
    cancelled_at         timestamptz,
    cancelled_by_user_id uuid,
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, route_id)
        REFERENCES retail.transit_routes (organization_id, id),
    CHECK (origin < destination),
    -- Never backdated: a fare starts when it is set, or later.
    CHECK (effective_from >= created_at),
    CHECK ((cancelled_at IS NULL) = (cancelled_by_user_id IS NULL)),
    CHECK (cancelled_at IS NULL OR cancelled_at < effective_from)
);

-- The fare in force for a pair: the latest start that has passed among the
-- rows not cancelled, a later-created row winning a tie.
CREATE INDEX transit_fares_in_force
    ON retail.transit_fares (organization_id, route_id, origin, destination,
                             effective_from DESC, created_at DESC, id DESC)
    WHERE cancelled_at IS NULL;

ALTER TABLE retail.transit_fares ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_fares FORCE ROW LEVEL SECURITY;

-- Fares are added, and a scheduled one cancelled: never deleted, never
-- repriced or moved.
GRANT SELECT, INSERT ON retail.transit_fares TO retail_producer;
GRANT UPDATE (cancelled_at, cancelled_by_user_id) ON retail.transit_fares TO retail_producer;

CREATE POLICY own_organization ON retail.transit_fares TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A fare is set only on an active route, between two of its stops.
CREATE FUNCTION retail.transit_fares_fit_their_route() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    stops  smallint;
    state  text;
BEGIN
    SELECT r.stop_count, r.status INTO stops, state FROM retail.transit_routes r
     WHERE r.organization_id = NEW.organization_id AND r.id = NEW.route_id
       FOR SHARE;
    IF state IS DISTINCT FROM 'active' THEN
        RAISE EXCEPTION 'a fare is set only on an active route'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.destination > stops THEN
        RAISE EXCEPTION 'route % has % stops', NEW.route_id, stops
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_fares_fit_their_route() FROM PUBLIC;

CREATE TRIGGER fit_their_route BEFORE INSERT ON retail.transit_fares
    FOR EACH ROW EXECUTE FUNCTION retail.transit_fares_fit_their_route();

-- Only a fare that hasn't started may be cancelled, and only once.
CREATE FUNCTION retail.transit_fares_cancel_before_start() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.cancelled_at IS NOT NULL THEN
        RAISE EXCEPTION 'a cancelled fare never changes'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.cancelled_at IS NULL OR OLD.effective_from <= clock_timestamp() THEN
        RAISE EXCEPTION 'only a fare that has not started may be cancelled'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_fares_cancel_before_start() FROM PUBLIC;

CREATE TRIGGER cancel_before_start BEFORE UPDATE ON retail.transit_fares
    FOR EACH ROW EXECUTE FUNCTION retail.transit_fares_cancel_before_start();
