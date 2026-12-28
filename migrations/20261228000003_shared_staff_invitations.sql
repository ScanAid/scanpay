-- ScanPay staff invite staff (slice R2b; decided by Mwapsam 27 Dec 2026:
-- invitations only). A staff member holding a scope invites a phone to it;
-- the person signs in and accepts, which writes their grant. Staff list and
-- revoke grants and invitations in the scopes they hold. The first grant of
-- each scope still comes from docs/runbooks/staff-grants.md.
--
-- 1. shared.holds_staff_scope(scope): whether the context user holds that
--    scope now. A definer function owned by shared_auth, which reads only
--    the context user's grants under its own policy, so staff_grants'
--    policies can ask it without reading staff_grants themselves.
-- 2. shared.staff_invitations: one pending per phone and scope, valid 7
--    days, ended once (accepted, revoked or expired); an accepted one names
--    the grant it wrote.
-- 3. shared_producer may insert a grant only for the context user, naming
--    an invitation they accepted (its scope, inviter and grant id), and
--    revoke grants in a scope it holds, with no organization context.
-- 4. Platform audit records: audit_records.organization_id may be NULL for
--    shared's records of a staff action, written with no organization
--    context and naming the context user as the actor.
-- 5. Command keys: the platform commands join create_organization as the
--    only kinds keyed with no organization.
--
-- Tested by crates/infra/db/tests/staff_tables.rs and
-- crates/domains/shared/tests/staff_invitations.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- 1. holds_staff_scope
-- ---------------------------------------------------------------------------

GRANT SELECT ON shared.staff_grants TO shared_auth;
CREATE POLICY auth_scope_check ON shared.staff_grants FOR SELECT TO shared_auth
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid);

CREATE FUNCTION shared.holds_staff_scope(p_scope text) RETURNS boolean
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT EXISTS (
        SELECT 1 FROM shared.staff_grants g
        WHERE g.user_id = nullif(pg_catalog.current_setting('app.user_id', true), '')::uuid
          AND g.scope = p_scope
          AND g.revoked_at IS NULL)
$function$;

REVOKE ALL ON FUNCTION shared.holds_staff_scope(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.holds_staff_scope(text) TO shared_producer;
ALTER FUNCTION shared.holds_staff_scope(text) OWNER TO shared_auth;

-- ---------------------------------------------------------------------------
-- 2. staff_invitations
-- ---------------------------------------------------------------------------

CREATE TABLE shared.staff_invitations (
    id                 uuid PRIMARY KEY,
    phone_e164         text NOT NULL CHECK (phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    scope              text NOT NULL CHECK (scope IN ('register_business', 'manage_owners')),
    status             text NOT NULL CHECK (status IN ('pending', 'accepted', 'revoked', 'expired')),
    invited_by_user_id uuid NOT NULL REFERENCES shared.users (id),
    created_at         timestamptz NOT NULL,
    expires_at         timestamptz NOT NULL,
    ended_at           timestamptz,
    ended_by_user_id   uuid REFERENCES shared.users (id),
    -- The grant an accepted invitation wrote (no foreign key: the invitation
    -- is ended first, then the grant inserted in the same transaction).
    grant_id           uuid UNIQUE,
    version            integer NOT NULL CHECK (version > 0),
    CHECK (expires_at > created_at),
    CHECK ((status = 'pending') = (ended_at IS NULL)),
    CHECK ((status IN ('pending', 'expired')) = (ended_by_user_id IS NULL)),
    CHECK ((status = 'accepted') = (grant_id IS NOT NULL))
);

CREATE UNIQUE INDEX staff_invitations_one_pending
    ON shared.staff_invitations (phone_e164, scope) WHERE status = 'pending';

-- A pending invitation ends once; nothing but its ending ever changes.
CREATE FUNCTION shared.staff_invitations_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'staff invitation % has ended', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'pending' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a staff invitation ends once, moving its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.phone_e164, NEW.scope, NEW.invited_by_user_id, NEW.created_at,
        NEW.expires_at)
       IS DISTINCT FROM
       (OLD.id, OLD.phone_e164, OLD.scope, OLD.invited_by_user_id, OLD.created_at,
        OLD.expires_at)
    THEN
        RAISE EXCEPTION 'only a staff invitation''s ending changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.staff_invitations_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON shared.staff_invitations
    FOR EACH ROW EXECUTE FUNCTION shared.staff_invitations_transition();

ALTER TABLE shared.staff_invitations ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.staff_invitations FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON shared.staff_invitations TO shared_producer;
GRANT UPDATE (status, ended_at, ended_by_user_id, grant_id, version)
    ON shared.staff_invitations TO shared_producer;

-- Staff: invitations in a scope they hold, with no organization context.
CREATE POLICY staff_manage ON shared.staff_invitations TO shared_producer
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND shared.holds_staff_scope(scope))
    WITH CHECK (nullif(current_setting('app.organization_id', true), '') IS NULL
                AND shared.holds_staff_scope(scope)
                AND (status <> 'pending'
                     OR invited_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid)
                AND status <> 'accepted');

-- The invitee: pending invitations to their own verified phone, which they
-- may only accept, and the ones they accepted, read only.
CREATE POLICY invitee_read ON shared.staff_invitations FOR SELECT TO shared_producer
    USING ((status = 'pending'
            AND phone_e164 IN (SELECT i.value_e164 FROM shared.user_identifiers i
                               WHERE i.user_id = nullif(current_setting('app.user_id', true), '')::uuid
                                 AND i.verified_at IS NOT NULL))
           OR (status = 'accepted'
               AND ended_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid));

CREATE POLICY invitee_accept ON shared.staff_invitations FOR UPDATE TO shared_producer
    USING (status = 'pending'
           AND phone_e164 IN (SELECT i.value_e164 FROM shared.user_identifiers i
                              WHERE i.user_id = nullif(current_setting('app.user_id', true), '')::uuid
                                AND i.verified_at IS NOT NULL))
    WITH CHECK (status = 'accepted'
                AND ended_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- 3. staff_grants: written by accepting, revoked by a holder of the scope
-- ---------------------------------------------------------------------------

GRANT INSERT ON shared.staff_grants TO shared_producer;
GRANT UPDATE (revoked_at, revoked_by_user_id) ON shared.staff_grants TO shared_producer;

CREATE POLICY staff_manage ON shared.staff_grants FOR SELECT TO shared_producer
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND shared.holds_staff_scope(scope));

CREATE POLICY invitee_accept ON shared.staff_grants FOR INSERT TO shared_producer
    WITH CHECK (nullif(current_setting('app.organization_id', true), '') IS NULL
                AND user_id = nullif(current_setting('app.user_id', true), '')::uuid
                AND revoked_at IS NULL
                AND EXISTS (SELECT 1 FROM shared.staff_invitations i
                            WHERE i.grant_id = staff_grants.id
                              AND i.status = 'accepted'
                              AND i.ended_by_user_id = staff_grants.user_id
                              AND i.scope = staff_grants.scope
                              AND i.invited_by_user_id = staff_grants.granted_by_user_id));

CREATE POLICY staff_revoke ON shared.staff_grants FOR UPDATE TO shared_producer
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND shared.holds_staff_scope(scope))
    WITH CHECK (revoked_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- 4. Platform audit records
-- ---------------------------------------------------------------------------

ALTER TABLE shared.audit_records ALTER COLUMN organization_id DROP NOT NULL;

CREATE POLICY shared_platform_insert ON shared.audit_records FOR INSERT TO shared_producer
    WITH CHECK (organization_id IS NULL
                AND nullif(current_setting('app.organization_id', true), '') IS NULL
                AND producer = 'shared'
                AND actor_ref = nullif(current_setting('app.user_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- 5. Platform command keys (20261217000012 allowed only create_organization)
-- ---------------------------------------------------------------------------

ALTER TABLE shared.command_keys
    DROP CONSTRAINT command_keys_check,
    ADD CONSTRAINT command_keys_platform_kinds CHECK (
        organization_id IS NOT NULL
        OR command_kind IN ('create_organization', 'invite_staff', 'revoke_staff_invitation',
                            'accept_staff_invitation', 'revoke_staff_grant'));
