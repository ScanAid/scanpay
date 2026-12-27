-- Transit routes (04 §8.4; V2, decided by Mwapsam 27 Dec 2026: a module
-- inside `retail`). A route is the organization's (sold at any branch's
-- till), active or retired; retiring is final. Only an active route is
-- unique by name, ignoring case, so a retired route's name can be used
-- again. A route has 2 to 50 ordered stops, each a name on that route,
-- written with the route and never changed: fares and tickets (later slices)
-- point at them. `stop_count` is fixed at creation, and at commit the route
-- has exactly that many stops, numbered 1 to n, so a stop added later is
-- refused. The product check (`product_not_enabled`) is the command's,
-- through organization_product_v1.
-- Tested by crates/infra/db/tests/transit_route_tables.rs and
-- crates/domains/retail/tests/transit_routes.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.transit_routes (
    id                 uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id    uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80 AND name = btrim(name)),
    stop_count         smallint NOT NULL CHECK (stop_count BETWEEN 2 AND 50),
    status             text NOT NULL CHECK (status IN ('active', 'retired')),
    version            integer NOT NULL CHECK (version > 0),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    retired_at         timestamptz,
    PRIMARY KEY (organization_id, id),
    CHECK ((status = 'retired') = (retired_at IS NOT NULL))
);

-- An active route's name is unique in its organization, ignoring case.
CREATE UNIQUE INDEX transit_routes_active_name
    ON retail.transit_routes (organization_id, lower(name))
    WHERE status = 'active';

ALTER TABLE retail.transit_routes ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_routes FORCE ROW LEVEL SECURITY;

-- A route is added, renamed and retired: never deleted, its stop count,
-- creator and creation time never change.
GRANT SELECT, INSERT ON retail.transit_routes TO retail_producer;
GRANT UPDATE (name, status, version, retired_at) ON retail.transit_routes TO retail_producer;

CREATE POLICY own_organization ON retail.transit_routes TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE TABLE retail.transit_route_stops (
    organization_id uuid NOT NULL,
    route_id        uuid NOT NULL,
    position        smallint NOT NULL CHECK (position BETWEEN 1 AND 50),
    name            text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80 AND name = btrim(name)),
    PRIMARY KEY (organization_id, route_id, position),
    FOREIGN KEY (organization_id, route_id)
        REFERENCES retail.transit_routes (organization_id, id)
);

-- A stop is named once on its route, ignoring case.
CREATE UNIQUE INDEX transit_route_stops_name
    ON retail.transit_route_stops (organization_id, route_id, lower(name));

ALTER TABLE retail.transit_route_stops ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_route_stops FORCE ROW LEVEL SECURITY;

-- Stops are only ever written with their route.
GRANT SELECT, INSERT ON retail.transit_route_stops TO retail_producer;

CREATE POLICY own_organization ON retail.transit_route_stops TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Retiring is final: a retired route never changes again.
CREATE FUNCTION retail.transit_routes_retired_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status = 'retired' THEN
        RAISE EXCEPTION 'a retired route never changes'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_routes_retired_is_final() FROM PUBLIC;

CREATE TRIGGER retired_is_final BEFORE UPDATE ON retail.transit_routes
    FOR EACH ROW EXECUTE FUNCTION retail.transit_routes_retired_is_final();

-- At commit a route has exactly its stops, numbered 1 to n. Checked when the
-- route is written and whenever a stop is, so a stop added later fails too.
CREATE FUNCTION retail.transit_route_has_its_stops() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    route_ref uuid;
    expected  smallint;
    found     bigint;
    highest   smallint;
BEGIN
    IF TG_TABLE_NAME = 'transit_routes' THEN
        route_ref := NEW.id;
    ELSE
        route_ref := NEW.route_id;
    END IF;
    SELECT r.stop_count INTO expected FROM retail.transit_routes r
     WHERE r.organization_id = NEW.organization_id AND r.id = route_ref;
    SELECT count(*), max(s.position) INTO found, highest FROM retail.transit_route_stops s
     WHERE s.organization_id = NEW.organization_id AND s.route_id = route_ref;
    IF found <> expected OR highest IS DISTINCT FROM expected THEN
        RAISE EXCEPTION 'route %: a route has exactly its % stops, numbered from 1', route_ref, expected
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_route_has_its_stops() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER route_has_its_stops
    AFTER INSERT ON retail.transit_routes
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_route_has_its_stops();

CREATE CONSTRAINT TRIGGER stop_keeps_its_route_whole
    AFTER INSERT ON retail.transit_route_stops
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_route_has_its_stops();
