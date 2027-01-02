-- Finding a business for a staff action on its Owners (slice S; decided by
-- Mwapsam 2 Jan 2027): ScanPay staff holding `manage_owners` look one up by
-- its exact TPIN or an active Owner's exact number. A TPIN is already
-- readable by them (owner_staff_read, 20270104000008); these two functions
-- add the number, and the Owners' names. Each answers nobody else, and gives
-- no phone number back.
--
-- Tested by crates/infra/db/tests/business_lookup_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- shared_auth already reads users and user_identifiers, and now
-- organization.active_owners_v1 (20270104000009).
SET ROLE shared_auth;

-- The businesses whose active Owner has this verified number on record.
CREATE FUNCTION shared.businesses_owned_by_phone(p_phone text)
    RETURNS SETOF uuid
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT o.organization_id
    FROM shared.user_identifiers i
    JOIN organization.active_owners_v1 o ON o.user_id = i.user_id
    WHERE i.kind = 'phone' AND i.value_e164 = p_phone AND i.verified_at IS NOT NULL
      AND shared.holds_staff_scope('manage_owners')
$function$;

-- The active Owners of these businesses, by name.
CREATE FUNCTION shared.owners_of_businesses(p_organizations uuid[])
    RETURNS TABLE (organization_id uuid, user_id uuid, display_name text)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT o.organization_id, u.id, u.display_name
    FROM organization.active_owners_v1 o
    JOIN shared.users u ON u.id = o.user_id
    WHERE o.organization_id = ANY (p_organizations)
      AND shared.holds_staff_scope('manage_owners')
$function$;

REVOKE ALL ON FUNCTION shared.businesses_owned_by_phone(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.owners_of_businesses(uuid[]) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.businesses_owned_by_phone(text) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.owners_of_businesses(uuid[]) TO shared_producer;

SET ROLE scanpay_owner;

-- A lookup runs in no organization, so its kind joins the platform commands
-- (20261228000007 listed them last).
ALTER TABLE shared.command_keys DROP CONSTRAINT command_keys_platform_kinds,
    ADD CONSTRAINT command_keys_platform_kinds CHECK (
        organization_id IS NOT NULL
        OR command_kind IN ('create_organization', 'invite_staff', 'revoke_staff_invitation',
                            'accept_staff_invitation', 'revoke_staff_grant', 'set_pin',
                            'look_up_business'));
