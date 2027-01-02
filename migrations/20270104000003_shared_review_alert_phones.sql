-- shared.review_alert_phones (slice 2f): the verified phones to text when a
-- cashier can't close their till because an offline sale waits for review:
-- each active Owner and Manager of the context organization with
-- `sync.review`. A phone number is personal data: only shared_producer may
-- call it, it returns numbers and nothing else, and with no organization in
-- context there are none.
--
-- Tested by crates/infra/db/tests/review_alert_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- shared_auth already reads member_permissions_v1 (20261228000009) and
-- user_identifiers (20261217000011).
SET ROLE shared_auth;

CREATE FUNCTION shared.review_alert_phones()
    RETURNS SETOF text
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT DISTINCT i.value_e164
    FROM shared.user_identifiers i
    JOIN organization.member_permissions_v1 p ON p.user_id = i.user_id
    WHERE i.kind = 'phone' AND i.verified_at IS NOT NULL
      AND p.membership_status = 'active'
      AND p.permission_code = 'sync.review'
      AND p.role_code IN ('owner', 'manager')
$function$;

REVOKE ALL ON FUNCTION shared.review_alert_phones() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.review_alert_phones() TO shared_producer;

SET ROLE scanpay_owner;
