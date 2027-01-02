-- shared.co_owner_phones (slice S; decided by Mwapsam 2 Jan 2027): once
-- ScanPay staff have moved a person's number, the verified phones of the
-- other active Owners of every business that person belongs to, so each is
-- texted. A phone number is personal data: the function answers only the
-- staff member who approved that move, while they hold `manage_owners`, and
-- returns numbers and nothing else.
--
-- Tested by crates/infra/db/tests/co_owner_phones_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- shared_auth already reads owner_actions (20270104000008), user_identifiers
-- and organization.active_owners_v1 (20270104000009), and now
-- organization.live_members_v1 (20270104000011).
SET ROLE shared_auth;

CREATE FUNCTION shared.co_owner_phones(p_action uuid)
    RETURNS SETOF text
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT DISTINCT i.value_e164
    FROM shared.owner_actions a
    JOIN organization.live_members_v1 m ON m.user_id = a.owner_user_id
    JOIN organization.active_owners_v1 o ON o.organization_id = m.organization_id
                                        AND o.user_id <> a.owner_user_id
    JOIN shared.user_identifiers i ON i.user_id = o.user_id
    WHERE a.id = p_action AND a.kind = 'move_number' AND a.status = 'applied'
      AND a.decided_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid
      AND i.kind = 'phone' AND i.verified_at IS NOT NULL
      AND shared.holds_staff_scope('manage_owners')
$function$;

REVOKE ALL ON FUNCTION shared.co_owner_phones(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.co_owner_phones(uuid) TO shared_producer;

SET ROLE scanpay_owner;
