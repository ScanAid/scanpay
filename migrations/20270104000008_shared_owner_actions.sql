-- ScanPay staff actions on Owners (slice S; decided by Mwapsam 27 Dec 2026,
-- docs/decisions/2026-12-27-android-design-alignment.md). With exactly two
-- active Owners, staff suspend or remove one; a sole Owner who lost their
-- number is moved to a new one. Each needs `manage_owners`, a recorded
-- identity check and a second staff member's approval.
--
-- What is recorded of the identity check is that it was done and how: no
-- copy and no number of any document.
--
-- shared keeps the action and its approval, because staff belong to no
-- organization and workflow's approvals are decided by members. Suspending
-- and removing are organization's to do: it consumes `owner_action.approved`,
-- rechecks, and answers with `owner_action.ended`. Moving a number is
-- shared's own, done with the approval through shared.move_owner_number.
--
-- Tested by crates/infra/db/tests/owner_action_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE shared.owner_actions (
    id                   uuid PRIMARY KEY,
    organization_id      uuid NOT NULL REFERENCES shared.organizations (id),
    kind                 text NOT NULL CHECK (kind IN ('suspend', 'remove', 'move_number')),
    owner_user_id        uuid NOT NULL REFERENCES shared.users (id),
    -- A move's two numbers. Personal data: read by `manage_owners` staff only.
    old_phone_e164       text CHECK (old_phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    new_phone_e164       text CHECK (new_phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    identity_check       text NOT NULL
        CHECK (identity_check IN ('document_and_call_back', 'document_in_person')),
    reason               text NOT NULL CHECK (length(reason) BETWEEN 1 AND 500),
    requested_by_user_id uuid NOT NULL REFERENCES shared.users (id),
    status               text NOT NULL CHECK (status IN (
        'pending', 'approved', 'applied', 'lapsed', 'rejected', 'withdrawn')),
    created_at           timestamptz NOT NULL,
    decided_by_user_id   uuid REFERENCES shared.users (id),
    decided_at           timestamptz,
    ended_at             timestamptz,
    lapse_reason         text CHECK (lapse_reason ~ '^[a-z][a-z_]{0,62}$'),
    version              integer NOT NULL CHECK (version > 0),
    CONSTRAINT owner_actions_numbers CHECK (CASE kind
        WHEN 'move_number' THEN old_phone_e164 IS NOT NULL AND new_phone_e164 IS NOT NULL
                                AND old_phone_e164 <> new_phone_e164
        ELSE old_phone_e164 IS NULL AND new_phone_e164 IS NULL
    END),
    -- The lost number can't be called back.
    CONSTRAINT owner_actions_lost_number_in_person CHECK (
        kind <> 'move_number' OR identity_check = 'document_in_person'),
    CONSTRAINT owner_actions_two_staff CHECK (
        requested_by_user_id <> owner_user_id
        AND decided_by_user_id <> requested_by_user_id
        AND decided_by_user_id <> owner_user_id),
    CHECK ((status IN ('pending', 'withdrawn')) = (decided_by_user_id IS NULL)),
    CHECK ((decided_by_user_id IS NULL) = (decided_at IS NULL)),
    CHECK ((status IN ('pending', 'approved')) = (ended_at IS NULL)),
    CHECK ((status = 'lapsed') = (lapse_reason IS NOT NULL))
);

-- One open action for an organization, so two never end both its Owners.
CREATE UNIQUE INDEX owner_actions_one_open
    ON shared.owner_actions (organization_id) WHERE status IN ('pending', 'approved');
CREATE INDEX owner_actions_newest ON shared.owner_actions (created_at DESC, id DESC);

CREATE FUNCTION shared.owner_actions_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT (CASE OLD.status
        WHEN 'pending' THEN NEW.status IN ('rejected', 'withdrawn')
            OR NEW.status = (CASE OLD.kind WHEN 'move_number' THEN 'applied' ELSE 'approved' END)
        WHEN 'approved' THEN NEW.status IN ('applied', 'lapsed')
        ELSE false
    END) OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'an owner action can''t go from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.organization_id, NEW.kind, NEW.owner_user_id, NEW.old_phone_e164,
        NEW.new_phone_e164, NEW.identity_check, NEW.reason, NEW.requested_by_user_id,
        NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.owner_user_id, OLD.old_phone_e164,
        OLD.new_phone_e164, OLD.identity_check, OLD.reason, OLD.requested_by_user_id,
        OLD.created_at)
       OR (OLD.decided_by_user_id IS NOT NULL
           AND (NEW.decided_by_user_id, NEW.decided_at)
               IS DISTINCT FROM (OLD.decided_by_user_id, OLD.decided_at))
    THEN
        RAISE EXCEPTION 'only an owner action''s decision and ending change'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.owner_actions_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON shared.owner_actions
    FOR EACH ROW EXECUTE FUNCTION shared.owner_actions_transition();

ALTER TABLE shared.owner_actions ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.owner_actions FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON shared.owner_actions TO shared_producer;
GRANT UPDATE (status, decided_by_user_id, decided_at, ended_at, lapse_reason, version)
    ON shared.owner_actions TO shared_producer;

-- Staff with `manage_owners` read every action, and write only in the
-- organization the action is for, in their own name.
CREATE POLICY staff_read ON shared.owner_actions FOR SELECT TO shared_producer
    USING (shared.holds_staff_scope('manage_owners'));
CREATE POLICY staff_request ON shared.owner_actions FOR INSERT TO shared_producer
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid
                AND requested_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid
                AND status = 'pending'
                AND shared.holds_staff_scope('manage_owners'));
CREATE POLICY staff_decide ON shared.owner_actions FOR UPDATE TO shared_producer
    USING (status = 'pending'
           AND organization_id = nullif(current_setting('app.organization_id', true), '')::uuid
           AND shared.holds_staff_scope('manage_owners'))
    WITH CHECK ((status = 'withdrawn'
                 AND requested_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid)
                OR decided_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid);
-- The worker, with an organization and no user, ends one organization answered.
CREATE POLICY system_read ON shared.owner_actions FOR SELECT TO shared_producer
    USING (nullif(current_setting('app.user_id', true), '') IS NULL
           AND organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY system_end ON shared.owner_actions FOR UPDATE TO shared_producer
    USING (status = 'approved'
           AND nullif(current_setting('app.user_id', true), '') IS NULL
           AND organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (status IN ('applied', 'lapsed'));

-- `manage_owners` staff find the organization they act on by its id.
CREATE POLICY owner_staff_read ON shared.organizations FOR SELECT TO shared_producer
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND shared.holds_staff_scope('manage_owners'));

-- ---------------------------------------------------------------------------
-- shared_auth's part: reading the Owners' numbers for the identity check,
-- and moving one. Its new rights are used by these functions only.
-- ---------------------------------------------------------------------------

GRANT SELECT ON shared.owner_actions TO shared_auth;
CREATE POLICY auth_move ON shared.owner_actions FOR SELECT TO shared_auth USING (true);
GRANT UPDATE (version) ON shared.users TO shared_auth;
CREATE POLICY auth_lock ON shared.users FOR UPDATE TO shared_auth USING (true) WITH CHECK (true);
GRANT INSERT, DELETE ON shared.user_identifiers TO shared_auth;
CREATE POLICY auth_move_in ON shared.user_identifiers FOR INSERT TO shared_auth WITH CHECK (true);
CREATE POLICY auth_move_out ON shared.user_identifiers FOR DELETE TO shared_auth USING (true);
GRANT SELECT, UPDATE (revoked_at) ON shared.user_credentials TO shared_auth;
CREATE POLICY auth_revoke ON shared.user_credentials TO shared_auth
    USING (true) WITH CHECK (true);
GRANT UPDATE (revoked_at) ON shared.user_sessions TO shared_auth;
CREATE POLICY auth_revoke ON shared.user_sessions FOR UPDATE TO shared_auth
    USING (true) WITH CHECK (true);
GRANT DELETE ON shared.member_pins TO shared_auth;

SET ROLE shared_auth;

-- The context organization's active Owners and the number on record for each,
-- for a caller holding `manage_owners`; nobody for anyone else.
CREATE FUNCTION shared.organization_owners()
    RETURNS TABLE (user_id uuid, display_name text, phone_e164 text)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT DISTINCT u.id, u.display_name, i.value_e164
    FROM organization.member_permissions_v1 p
    JOIN shared.users u ON u.id = p.user_id
    LEFT JOIN shared.user_identifiers i
           ON i.user_id = u.id AND i.kind = 'phone' AND i.verified_at IS NOT NULL
    WHERE p.role_code = 'owner' AND p.membership_status = 'active'
      AND shared.holds_staff_scope('manage_owners')
$function$;

-- Moves the Owner a pending move names to its new number, for the staff
-- member approving it: 'moved', or why not. The old number is taken off the
-- account, so it signs nobody in; every device key, session and till session
-- of the account ends, in every organization, and its PIN goes, since
-- whoever held the phone could have set one. It rechecks everything, so the
-- function alone can't move a number without a second person. The caller
-- holds the action's lock.
CREATE FUNCTION shared.move_owner_number(p_action uuid)
    RETURNS text
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_actor uuid := nullif(pg_catalog.current_setting('app.user_id', true), '')::uuid;
    t_org uuid := nullif(pg_catalog.current_setting('app.organization_id', true), '')::uuid;
    t_now timestamptz;
    action shared.owner_actions%ROWTYPE;
BEGIN
    IF NOT shared.holds_staff_scope('manage_owners') THEN
        RETURN 'not_permitted';
    END IF;
    SELECT * INTO action FROM shared.owner_actions a
        WHERE a.id = p_action AND a.organization_id = t_org
          AND a.kind = 'move_number' AND a.status = 'pending';
    IF NOT FOUND THEN
        RETURN 'owner_action_not_pending';
    END IF;
    IF t_actor IN (action.requested_by_user_id, action.owner_user_id) THEN
        RETURN 'self_approval';
    END IF;
    -- A session or device being added now ends first, or waits for this.
    PERFORM 1 FROM shared.users u WHERE u.id = action.owner_user_id FOR UPDATE;
    IF ARRAY[action.owner_user_id] IS DISTINCT FROM
       (SELECT array_agg(DISTINCT p.user_id) FROM organization.member_permissions_v1 p
        WHERE p.role_code = 'owner' AND p.membership_status = 'active') THEN
        RETURN 'not_sole_owner';
    END IF;
    IF EXISTS (SELECT 1 FROM shared.user_identifiers i
               WHERE i.kind = 'phone' AND i.value_e164 = action.new_phone_e164
                 AND i.verified_at IS NOT NULL) THEN
        RETURN 'phone_in_use';
    END IF;
    DELETE FROM shared.user_identifiers i
        WHERE i.user_id = action.owner_user_id AND i.kind = 'phone'
          AND i.value_e164 = action.old_phone_e164 AND i.verified_at IS NOT NULL;
    IF NOT FOUND THEN
        RETURN 'number_already_changed';
    END IF;
    DELETE FROM shared.user_identifiers i
        WHERE i.user_id = action.owner_user_id AND i.kind = 'phone';
    t_now := pg_catalog.clock_timestamp();
    INSERT INTO shared.user_identifiers (user_id, kind, value_e164, verified_at, created_at)
        VALUES (action.owner_user_id, 'phone', action.new_phone_e164, t_now, t_now);
    DELETE FROM shared.member_pins m WHERE m.user_id = action.owner_user_id;
    UPDATE shared.user_credentials SET revoked_at = t_now
        WHERE user_id = action.owner_user_id AND revoked_at IS NULL;
    UPDATE shared.user_sessions SET revoked_at = t_now
        WHERE user_id = action.owner_user_id AND revoked_at IS NULL;
    UPDATE shared.cashier_sessions
        SET state = 'revoked', ended_at = t_now, ended_reason = 'revoked', version = version + 1
        WHERE user_id = action.owner_user_id AND state = 'active';
    RETURN 'moved';
END
$function$;

REVOKE ALL ON FUNCTION shared.organization_owners() FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.move_owner_number(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.organization_owners() TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.move_owner_number(uuid) TO shared_producer;

SET ROLE scanpay_owner;
