-- shared.pin_unlock (slice 2 part 3; ADR-018; rules decided by Mwapsam
-- 27 Dec 2026). A Manager or Owner unlocks another member's locked PIN at a
-- connected till with their own PIN: Managers unlock Cashiers and other
-- Managers, only an Owner unlocks an Owner, and nobody unlocks their own PIN
-- (an Owner with no other Owner signs in on their own phone and sets a new
-- PIN instead). Shared's command checks the till, the unlocking member's PIN
-- and those role rules; this function only clears the lock, and only:
--   - for a live member of the context organization who can operate tills
--     (`till.operate`), so a command in one organization can never unlock a
--     PIN through another;
--   - never the context user's own PIN.
-- It returns 'unlocked', 'not_locked', 'own_pin' or 'not_member', and never
-- touches the hash. The lock clears with its count, so the person has five
-- tries again.
--
-- Tested by crates/infra/db/tests/pin_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The function reads the organization's members as shared_auth. The view
-- belongs to organization_contract, so only that role can grant on it
-- (scanpay_owner holds it with SET only), as in 20261218000002.
SET ROLE organization_contract;
GRANT SELECT ON organization.member_permissions_v1 TO shared_auth;
SET ROLE scanpay_owner;

SET ROLE shared_auth;

CREATE FUNCTION shared.pin_unlock(p_user uuid)
    RETURNS text
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_actor uuid;
    t_cleared integer;
BEGIN
    t_actor := nullif(pg_catalog.current_setting('app.user_id', true), '')::uuid;
    IF p_user = t_actor THEN
        RETURN 'own_pin';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM organization.member_permissions_v1 p
        WHERE p.user_id = p_user AND p.permission_code = 'till.operate'
          AND p.membership_status = 'active'
    ) THEN
        RETURN 'not_member';
    END IF;
    UPDATE shared.member_pins
        SET failed_attempts = 0, locked_at = NULL, version = version + 1
        WHERE user_id = p_user AND locked_at IS NOT NULL;
    GET DIAGNOSTICS t_cleared = ROW_COUNT;
    RETURN CASE WHEN t_cleared = 1 THEN 'unlocked' ELSE 'not_locked' END;
END
$function$;

REVOKE ALL ON FUNCTION shared.pin_unlock(uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.pin_unlock(uuid) TO shared_producer;

SET ROLE scanpay_owner;
