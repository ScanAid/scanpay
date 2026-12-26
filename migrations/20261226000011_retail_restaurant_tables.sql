-- retail.restaurant_tables (04 §8.4; V5, decided by Mwapsam 26 Dec 2026): a
-- Restaurant table is a named place in a branch, active or closed. Whether
-- it is free or has an order open is read from its orders (a later slice),
-- never stored. Only an active table is unique by name in its branch,
-- ignoring case, so a closed table's name can be used again; closing is
-- final. No cross-schema key (04 §8.4): the command checks the branch
-- through shared.branch_v1. The product check (`product_not_enabled`) is the
-- command's, through organization_product_v1.
-- Tested by crates/infra/db/tests/retail_tables.rs and
-- crates/domains/retail/tests/restaurant_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.restaurant_tables (
    id                 uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id    uuid NOT NULL,
    branch_ref         uuid NOT NULL,
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 40 AND name = btrim(name)),
    status             text NOT NULL CHECK (status IN ('active', 'closed')),
    version            integer NOT NULL CHECK (version > 0),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    closed_at          timestamptz,
    PRIMARY KEY (organization_id, id),
    CHECK ((status = 'closed') = (closed_at IS NOT NULL))
);

-- An active table's name is unique in its branch, ignoring case.
CREATE UNIQUE INDEX restaurant_tables_active_name
    ON retail.restaurant_tables (organization_id, branch_ref, lower(name))
    WHERE status = 'active';
CREATE INDEX restaurant_tables_by_branch
    ON retail.restaurant_tables (organization_id, branch_ref, lower(name));

ALTER TABLE retail.restaurant_tables ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_tables FORCE ROW LEVEL SECURITY;

-- A table is added, renamed and closed: never deleted, never moved to
-- another branch, and its creator and creation time never change.
GRANT SELECT, INSERT ON retail.restaurant_tables TO retail_producer;
GRANT UPDATE (name, status, version, closed_at) ON retail.restaurant_tables TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_tables TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Closing is final: a closed table never changes again.
CREATE FUNCTION retail.restaurant_tables_closed_is_final() RETURNS trigger
    LANGUAGE plpgsql AS $fn$
BEGIN
    IF OLD.status = 'closed' THEN
        RAISE EXCEPTION 'a closed table never changes'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$fn$;

CREATE TRIGGER closed_is_final BEFORE UPDATE ON retail.restaurant_tables
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_tables_closed_is_final();
