-- Closed sign-up (slice 1a; ScanPay registers businesses, decided by
-- Mwapsam 27 Dec 2026). shared.phone_may_sign_in(phone) is true only for a
-- number that:
--   - belongs to a user (a verified phone identifier, whatever the user's
--     status: a held user still gets account_unavailable at verify), or
--   - holds a pending, unexpired organization invitation
--     (organization.pending_invitation_phones_v1), or
--   - holds a pending, unexpired ScanPay staff invitation, or
--   - holds a pending, unexpired founding claim.
-- POST /v1/auth/otp sends a code only when it is true, answering every
-- number alike; POST /v1/auth/otp/verify creates a user only when it is
-- true. It answers true or false and shows nothing else.
--
-- Tested by crates/infra/db/tests/sign_in_eligibility_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The function's owner reads pending staff invitations and founding claims
-- under its own policies (it already reads user identifiers).
GRANT SELECT ON shared.staff_invitations TO shared_auth;
CREATE POLICY auth_pending ON shared.staff_invitations FOR SELECT TO shared_auth
    USING (status = 'pending');
GRANT SELECT ON shared.founding_claims TO shared_auth;
CREATE POLICY auth_pending ON shared.founding_claims FOR SELECT TO shared_auth
    USING (status = 'pending');

-- The function belongs to shared_auth (ADR-017 A2), which scanpay_owner
-- holds with SET only (bootstrap.sql).
SET ROLE shared_auth;

CREATE FUNCTION shared.phone_may_sign_in(p_value_e164 text)
    RETURNS boolean
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT EXISTS (SELECT 1 FROM shared.user_identifiers i
                   WHERE i.kind = 'phone' AND i.value_e164 = p_value_e164
                     AND i.verified_at IS NOT NULL)
        OR EXISTS (SELECT 1 FROM organization.pending_invitation_phones_v1 v
                   WHERE v.phone_e164 = p_value_e164)
        OR EXISTS (SELECT 1 FROM shared.staff_invitations s
                   WHERE s.phone_e164 = p_value_e164 AND s.status = 'pending'
                     AND s.expires_at > pg_catalog.clock_timestamp())
        OR EXISTS (SELECT 1 FROM shared.founding_claims c
                   WHERE c.phone_e164 = p_value_e164 AND c.status = 'pending'
                     AND c.expires_at > pg_catalog.clock_timestamp());
$function$;

REVOKE ALL ON FUNCTION shared.phone_may_sign_in(text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.phone_may_sign_in(text) TO shared_producer;

SET ROLE scanpay_owner;
