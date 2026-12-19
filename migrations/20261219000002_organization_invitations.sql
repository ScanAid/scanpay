-- organization's invitations (Organization Draft 0.4 §3; decided by Mwapsam
-- 19 Dec 2026): an Owner, or a Manager for Cashier and Viewer, invites a
-- phone number with a role; the person signs in with that number and
-- accepts, and only then is the membership active. An invitation ends once:
-- accepted (with the membership it made), revoked, or expired. Tested by
-- crates/infra/db/tests/invitation_tables.rs and
-- crates/domains/organization/tests/team.rs.
--
-- The invitee is not a member yet, so they see an invitation through its own
-- policy: pending, and addressed to their verified phone as shared's
-- user_identifiers_v1 shows it (CR-4), or accepted by them. The organization's name is copied at
-- invitation so the invitee can see who invited them.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE organization.invitations (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL,
    organization_name  text NOT NULL CHECK (char_length(organization_name) BETWEEN 1 AND 200),
    phone_e164         text NOT NULL CHECK (phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    role_code          text NOT NULL REFERENCES organization.roles (code),
    status             text NOT NULL CHECK (status IN ('pending', 'accepted', 'revoked', 'expired')),
    invited_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    expires_at         timestamptz NOT NULL,
    ended_at           timestamptz,
    ended_by_user_id   uuid,
    membership_id      uuid,
    version            integer NOT NULL CHECK (version > 0),
    UNIQUE (id, organization_id),
    FOREIGN KEY (membership_id, organization_id)
        REFERENCES organization.memberships (id, organization_id),
    CHECK (expires_at > created_at),
    CHECK ((status = 'pending') = (ended_at IS NULL)),
    CHECK ((status IN ('pending', 'expired')) = (ended_by_user_id IS NULL)),
    CHECK ((status = 'accepted') = (membership_id IS NOT NULL))
);

CREATE UNIQUE INDEX invitations_one_pending_per_phone
    ON organization.invitations (organization_id, phone_e164) WHERE status = 'pending';
CREATE INDEX invitations_by_phone ON organization.invitations (phone_e164) WHERE status = 'pending';

-- A pending invitation ends once; nothing but its ending ever changes.
CREATE FUNCTION organization.invitations_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'invitation % has ended', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'pending' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'an invitation ends once, moving its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.organization_id, NEW.organization_name, NEW.phone_e164, NEW.role_code,
        NEW.invited_by_user_id, NEW.created_at, NEW.expires_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.organization_name, OLD.phone_e164, OLD.role_code,
        OLD.invited_by_user_id, OLD.created_at, OLD.expires_at)
    THEN
        RAISE EXCEPTION 'only an invitation''s ending changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION organization.invitations_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON organization.invitations
    FOR EACH ROW EXECUTE FUNCTION organization.invitations_transition();

ALTER TABLE organization.invitations ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.invitations FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON organization.invitations TO organization_producer;
GRANT UPDATE (status, ended_at, ended_by_user_id, membership_id, version)
    ON organization.invitations TO organization_producer;

CREATE POLICY own_organization ON organization.invitations TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- The invitee: pending invitations to their own verified phone, in any
-- organization, and the ones they accepted (so a retry finds its
-- organization and replays), read only.
CREATE POLICY invitee_read ON organization.invitations FOR SELECT TO organization_producer
    USING ((status = 'pending'
            AND phone_e164 IN (SELECT v.value_e164 FROM shared.user_identifiers_v1 v))
           OR (status = 'accepted'
               AND ended_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid));
