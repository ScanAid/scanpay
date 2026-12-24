-- U6 slice 1 (decided by Mwapsam 23 Dec 2026): shared `branches` (04 §8.0.2)
-- with a default branch every organization always has, and the `branch_v1`
-- contract view organization and retail read. Roles stay organization-wide;
-- a branch only attributes and filters. Stock stays organization-wide.
-- Tested by crates/infra/db/tests/branch_tables.rs.
--
-- Backfill: existing organizations get their default branch here. The table is
-- under FORCE ROW LEVEL SECURITY, which applies to its owner too, so the
-- backfill lifts FORCE for this one statement and restores it in the same
-- migration (one transaction); nothing else runs in between.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE shared.branches (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL REFERENCES shared.organizations (id),
    code               text NOT NULL CHECK (code ~ '^[A-Z0-9]{1,8}$'),
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80 AND name = btrim(name)),
    status             text NOT NULL CHECK (status IN ('active', 'closed')),
    is_default         boolean NOT NULL,
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    version            integer NOT NULL CHECK (version > 0),
    UNIQUE (organization_id, code),
    UNIQUE (id, organization_id),
    CHECK (NOT is_default OR status = 'active')
);

-- One default branch an organization.
CREATE UNIQUE INDEX branches_one_default ON shared.branches (organization_id) WHERE is_default;

ALTER TABLE shared.branches ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.branches FORCE ROW LEVEL SECURITY;

-- CR-10: no change of organization, ever, whoever makes it. Updates by the
-- producer are also limited to name, status and version by column grant.
CREATE FUNCTION shared.branches_immutable_organization() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $fn$
BEGIN
    IF NEW.organization_id IS DISTINCT FROM OLD.organization_id THEN
        RAISE EXCEPTION 'a branch cannot move to another organization' USING ERRCODE = '23514';
    END IF;
    IF NEW.is_default IS DISTINCT FROM OLD.is_default THEN
        RAISE EXCEPTION 'the default branch cannot change' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END
$fn$;

CREATE TRIGGER branches_immutable_organization BEFORE UPDATE ON shared.branches
    FOR EACH ROW EXECUTE FUNCTION shared.branches_immutable_organization();

GRANT SELECT, INSERT ON shared.branches TO shared_producer;
GRANT UPDATE (name, status, version) ON shared.branches TO shared_producer;

CREATE POLICY own_organization ON shared.branches TO shared_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- Every organization has its default branch from the moment it exists. The
-- trigger runs with the inserting role's rights: in create_organization that
-- is shared_producer with the new organization as context, so its own policy
-- and grants decide, as for any branch insert.
CREATE FUNCTION shared.organizations_default_branch() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $fn$
BEGIN
    INSERT INTO shared.branches
        (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, version)
    VALUES
        (pg_catalog.gen_random_uuid(), NEW.id, 'B01', 'Main branch', 'active', true,
         NEW.created_by_user_id, NEW.created_at, 1);
    RETURN NEW;
END
$fn$;

CREATE TRIGGER organizations_default_branch AFTER INSERT ON shared.organizations
    FOR EACH ROW EXECUTE FUNCTION shared.organizations_default_branch();

-- Backfill: the owner passes RLS only without FORCE, on the table written and
-- on the one read (organizations has no policy for the owner either).
ALTER TABLE shared.branches NO FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.organizations NO FORCE ROW LEVEL SECURITY;
INSERT INTO shared.branches
    (id, organization_id, code, name, status, is_default, created_by_user_id, created_at, version)
SELECT gen_random_uuid(), o.id, 'B01', 'Main branch', 'active', true, o.created_by_user_id, o.created_at, 1
FROM shared.organizations o
WHERE NOT EXISTS (SELECT 1 FROM shared.branches b WHERE b.organization_id = o.id);
ALTER TABLE shared.organizations FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.branches FORCE ROW LEVEL SECURITY;

-- branch_v1: the session's organization only, for organization and retail
-- (Organization 0.4 §7.2; ADR-017 option B: owned by shared_contract).
GRANT SELECT ON shared.branches TO shared_contract;
CREATE POLICY contract_read ON shared.branches FOR SELECT TO shared_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW shared.branch_v1 WITH (security_barrier) AS
    SELECT id, organization_id, code, name, status, is_default
    FROM shared.branches
    WHERE organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT SELECT ON shared.branch_v1 TO organization_producer, retail_producer;

ALTER VIEW shared.branch_v1 OWNER TO shared_contract;
