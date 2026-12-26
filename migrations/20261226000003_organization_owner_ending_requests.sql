-- TEAM-05's last rule (decided by Mwapsam 25 Dec 2026): suspending or
-- removing an Owner needs another Owner's approval with step-up, as changing
-- an Owner's role does. A request now has two more kinds, `suspend` and
-- `remove`, of one live membership: the member and the role it holds
-- (`from_role_code`, always the member's current role; `to_role_code` is the
-- same, since the role does not change). Only the kind check, the
-- per-kind shape check and the one-pending-request-per-member index change;
-- the columns, the ending trigger, the grants and the policy stay as
-- `20261219000009` made them, so a request still ends once and is never
-- deleted. The shape of the new kinds is tested by
-- crates/infra/db/tests/organization_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- Drop the kind check and the shape check, the two that name the kinds. Their
-- names were made by PostgreSQL, so they are found by what they say.
DO $drop$
DECLARE
    old record;
BEGIN
    FOR old IN
        SELECT conname FROM pg_constraint
        WHERE conrelid = 'organization.role_change_requests'::regclass
          AND contype = 'c'
          AND pg_get_constraintdef(oid) LIKE '%''invitation''%'
    LOOP
        EXECUTE format('ALTER TABLE organization.role_change_requests DROP CONSTRAINT %I',
                       old.conname);
    END LOOP;
END
$drop$;

ALTER TABLE organization.role_change_requests
    ADD CONSTRAINT role_change_requests_kind_check
        CHECK (kind IN ('role_change', 'invitation', 'suspend', 'remove')),
    ADD CONSTRAINT role_change_requests_shape_check
        CHECK (CASE kind
            WHEN 'role_change' THEN membership_id IS NOT NULL AND from_role_code IS NOT NULL
                                    AND phone_e164 IS NULL
            WHEN 'invitation' THEN phone_e164 IS NOT NULL AND membership_id IS NULL
                                   AND from_role_code IS NULL
            WHEN 'suspend' THEN membership_id IS NOT NULL AND from_role_code IS NOT NULL
                                AND phone_e164 IS NULL AND to_role_code = from_role_code
            WHEN 'remove' THEN membership_id IS NOT NULL AND from_role_code IS NOT NULL
                               AND phone_e164 IS NULL AND to_role_code = from_role_code
        END);

-- One pending request per member, whatever it asks.
DROP INDEX organization.role_change_requests_one_pending_per_member;
CREATE UNIQUE INDEX role_change_requests_one_pending_per_member
    ON organization.role_change_requests (organization_id, membership_id)
    WHERE status = 'pending' AND kind <> 'invitation';
