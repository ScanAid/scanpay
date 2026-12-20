-- TEAM-05's role-change requests (decided by Mwapsam 19 Dec 2026): while an
-- organization has two or more active Owners, changing another Owner's role
-- and any change to or from Finance, inviting included, needs an
-- independent Owner's approval, with step-up by the requesting and the
-- approving Owner. A sole Owner acts alone, with step-up, and writes no
-- request.
--
-- A request is a role change of one live membership (`role_change`: the
-- member and the role it changes from) or an invitation of one phone
-- (`invitation`). organization publishes `role_change.requested`; workflow
-- opens a `member_role_change` approval; when organization consumes
-- `approval.decided` it rechecks the request and ends it `applied` (the
-- change is made in the same transaction), `rejected`, or `lapsed` (the
-- recheck failed, with the reason). The requester may withdraw it while
-- pending (`withdrawn`). One pending request per member and per phone. A
-- request ends once; nothing else about it changes, and it is never
-- deleted.
--
-- `team.approve` (Owner only) is the permission to decide one. Tested by
-- crates/infra/db/tests/organization_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

INSERT INTO organization.permissions (code, description) VALUES
    ('team.approve', 'Approve or reject another Owner''s request to change an Owner''s or Finance role (TEAM-05)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'team.approve');

CREATE TABLE organization.role_change_requests (
    id                   uuid PRIMARY KEY,
    organization_id      uuid NOT NULL,
    kind                 text NOT NULL CHECK (kind IN ('role_change', 'invitation')),
    membership_id        uuid,
    from_role_code       text REFERENCES organization.roles (code),
    phone_e164           text CHECK (phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    to_role_code         text NOT NULL REFERENCES organization.roles (code),
    requested_by_user_id uuid NOT NULL,
    status               text NOT NULL
        CHECK (status IN ('pending', 'applied', 'rejected', 'withdrawn', 'lapsed')),
    created_at           timestamptz NOT NULL,
    ended_at             timestamptz,
    approval_ref         uuid,
    lapse_reason         text CHECK (lapse_reason ~ '^[a-z][a-z_]{0,62}$'),
    version              integer NOT NULL CHECK (version > 0),
    UNIQUE (id, organization_id),
    FOREIGN KEY (membership_id, organization_id)
        REFERENCES organization.memberships (id, organization_id),
    CHECK (CASE kind
        WHEN 'role_change' THEN membership_id IS NOT NULL AND from_role_code IS NOT NULL
                                AND phone_e164 IS NULL
        WHEN 'invitation' THEN phone_e164 IS NOT NULL AND membership_id IS NULL
                               AND from_role_code IS NULL
    END),
    CHECK ((status = 'pending') = (ended_at IS NULL)),
    CHECK ((status IN ('applied', 'rejected', 'lapsed')) = (approval_ref IS NOT NULL)),
    CHECK ((status = 'lapsed') = (lapse_reason IS NOT NULL))
);

CREATE UNIQUE INDEX role_change_requests_one_pending_per_member
    ON organization.role_change_requests (organization_id, membership_id)
    WHERE status = 'pending' AND kind = 'role_change';
CREATE UNIQUE INDEX role_change_requests_one_pending_per_phone
    ON organization.role_change_requests (organization_id, phone_e164)
    WHERE status = 'pending' AND kind = 'invitation';
CREATE INDEX role_change_requests_pending
    ON organization.role_change_requests (organization_id, created_at DESC)
    WHERE status = 'pending';

-- A pending request ends once; nothing but its ending changes.
CREATE FUNCTION organization.role_change_requests_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'role change request % has ended', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'pending' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a role change request ends once, moving its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.organization_id, NEW.kind, NEW.membership_id, NEW.from_role_code,
        NEW.phone_e164, NEW.to_role_code, NEW.requested_by_user_id, NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.membership_id, OLD.from_role_code,
        OLD.phone_e164, OLD.to_role_code, OLD.requested_by_user_id, OLD.created_at)
    THEN
        RAISE EXCEPTION 'only a role change request''s ending changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION organization.role_change_requests_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON organization.role_change_requests
    FOR EACH ROW EXECUTE FUNCTION organization.role_change_requests_transition();

ALTER TABLE organization.role_change_requests ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.role_change_requests FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON organization.role_change_requests TO organization_producer;
GRANT UPDATE (status, ended_at, approval_ref, lapse_reason, version)
    ON organization.role_change_requests TO organization_producer;

CREATE POLICY own_organization ON organization.role_change_requests TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
