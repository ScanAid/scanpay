-- Transit trips (04 §8.4; V2, decided by Mwapsam 27 Dec 2026). A trip is one
-- scheduled departure of a route, with a seat count (1 to 200) that will
-- bound its valid tickets (a later slice). It is `scheduled`, then
-- `departed` (marked by a person: sales stop and unvalidated tickets
-- expire) or `cancelled` with a reason before departure; both are final.
-- Nothing departs by the clock. Trips are the organization's, as routes
-- are. One trip per route per departure time, cancelled trips aside.
-- Tested by crates/infra/db/tests/transit_trip_tables.rs and
-- crates/domains/retail/tests/transit_trips.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.transit_trips (
    id                   uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id      uuid NOT NULL,
    route_id             uuid NOT NULL,
    departs_at           timestamptz NOT NULL,
    seats                smallint NOT NULL CHECK (seats BETWEEN 1 AND 200),
    status               text NOT NULL CHECK (status IN ('scheduled', 'departed', 'cancelled')),
    version              integer NOT NULL CHECK (version > 0),
    created_by_user_id   uuid NOT NULL,
    created_at           timestamptz NOT NULL,
    departed_at          timestamptz,
    departed_by_user_id  uuid,
    cancelled_at         timestamptz,
    cancelled_by_user_id uuid,
    cancel_reason        text CHECK (char_length(cancel_reason) BETWEEN 1 AND 200
                                     AND cancel_reason = btrim(cancel_reason)),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, route_id)
        REFERENCES retail.transit_routes (organization_id, id),
    -- Scheduled ahead, never in the past.
    CHECK (departs_at > created_at),
    CHECK ((status = 'departed') = (departed_at IS NOT NULL AND departed_by_user_id IS NOT NULL)),
    CHECK ((status = 'cancelled') = (cancelled_at IS NOT NULL AND cancelled_by_user_id IS NOT NULL
                                     AND cancel_reason IS NOT NULL)),
    CHECK (departed_at IS NULL OR departed_at >= created_at),
    CHECK (cancelled_at IS NULL OR cancelled_at >= created_at),
    CHECK (status = 'departed' OR departed_by_user_id IS NULL),
    CHECK (status = 'cancelled' OR (cancelled_by_user_id IS NULL AND cancel_reason IS NULL))
);

-- One trip per route per departure time; a cancelled one frees it.
CREATE UNIQUE INDEX transit_trips_one_departure
    ON retail.transit_trips (organization_id, route_id, departs_at)
    WHERE status <> 'cancelled';
-- The list of trips, by departure.
CREATE INDEX transit_trips_by_departure
    ON retail.transit_trips (organization_id, status, departs_at, id);

ALTER TABLE retail.transit_trips ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_trips FORCE ROW LEVEL SECURITY;

-- A trip is scheduled, then departed or cancelled: never deleted, moved to
-- another route or time, or given other seats.
GRANT SELECT, INSERT ON retail.transit_trips TO retail_producer;
GRANT UPDATE (status, version, departed_at, departed_by_user_id, cancelled_at,
              cancelled_by_user_id, cancel_reason)
    ON retail.transit_trips TO retail_producer;

CREATE POLICY own_organization ON retail.transit_trips TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A trip is scheduled only on an active route.
CREATE FUNCTION retail.transit_trips_on_an_active_route() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.status <> 'scheduled' THEN
        RAISE EXCEPTION 'a trip starts scheduled'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM retail.transit_routes r
                    WHERE r.organization_id = NEW.organization_id AND r.id = NEW.route_id
                      AND r.status = 'active' FOR SHARE) THEN
        RAISE EXCEPTION 'a trip is scheduled only on an active route'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_trips_on_an_active_route() FROM PUBLIC;

CREATE TRIGGER on_an_active_route BEFORE INSERT ON retail.transit_trips
    FOR EACH ROW EXECUTE FUNCTION retail.transit_trips_on_an_active_route();

-- Only a scheduled trip changes, to departed or cancelled, once.
CREATE FUNCTION retail.transit_trips_leave_scheduled_once() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'scheduled' OR NEW.status NOT IN ('departed', 'cancelled') THEN
        RAISE EXCEPTION 'a trip goes from scheduled to departed or cancelled, once'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_trips_leave_scheduled_once() FROM PUBLIC;

CREATE TRIGGER leave_scheduled_once BEFORE UPDATE ON retail.transit_trips
    FOR EACH ROW EXECUTE FUNCTION retail.transit_trips_leave_scheduled_once();
