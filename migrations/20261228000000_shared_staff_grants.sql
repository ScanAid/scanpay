-- shared.staff_grants (04 §8.0, CR-11; decided by Mwapsam 27 Dec 2026:
-- ScanPay registers businesses, nobody signs up alone): what a ScanPay staff
-- member may do outside any organization. `register_business` lets them
-- create an organization for its owner's phone (slice R); `manage_owners`
-- is for staff actions on Owners (slice S, not built). A grant is never
-- implied by another, and it ends once, by revocation.
--
-- No login role inserts or revokes here yet: the first grants are written
-- by an administrator through docs/runbooks/staff-grants.md, audited there.
-- shared_producer only reads the context user's own grants, which is how
-- create_organization checks its caller. Tested by
-- crates/infra/db/tests/registration_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE shared.staff_grants (
    id                 uuid PRIMARY KEY,
    user_id            uuid NOT NULL REFERENCES shared.users (id),
    scope              text NOT NULL CHECK (scope IN ('register_business', 'manage_owners')),
    granted_at         timestamptz NOT NULL,
    -- NULL only for a grant the runbook wrote.
    granted_by_user_id uuid REFERENCES shared.users (id),
    revoked_at         timestamptz,
    revoked_by_user_id uuid REFERENCES shared.users (id),
    CHECK (granted_by_user_id IS DISTINCT FROM user_id),
    CHECK (revoked_at IS NOT NULL OR revoked_by_user_id IS NULL),
    CHECK (revoked_at IS NULL OR revoked_at >= granted_at)
);

CREATE UNIQUE INDEX staff_grants_one_active
    ON shared.staff_grants (user_id, scope) WHERE revoked_at IS NULL;

-- A grant ends once; nothing but its ending ever changes.
CREATE FUNCTION shared.staff_grants_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.revoked_at IS NOT NULL THEN
        RAISE EXCEPTION 'staff grant % was revoked', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.user_id, NEW.scope, NEW.granted_at, NEW.granted_by_user_id)
       IS DISTINCT FROM
       (OLD.id, OLD.user_id, OLD.scope, OLD.granted_at, OLD.granted_by_user_id)
    THEN
        RAISE EXCEPTION 'only a staff grant''s revocation changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.staff_grants_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON shared.staff_grants
    FOR EACH ROW EXECUTE FUNCTION shared.staff_grants_transition();

ALTER TABLE shared.staff_grants ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.staff_grants FORCE ROW LEVEL SECURITY;

GRANT SELECT ON shared.staff_grants TO shared_producer;
CREATE POLICY own_grants ON shared.staff_grants FOR SELECT TO shared_producer
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid);
