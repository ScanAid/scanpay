-- organization.pending_invitation_phones_v1 (slice 1a, closed sign-up;
-- ScanPay registers businesses, decided by Mwapsam 27 Dec 2026): the phone
-- numbers that hold a pending, unexpired invitation to any organization, and
-- nothing else (no organization, role or inviter). Only shared_auth reads
-- it, inside shared.phone_may_sign_in, so that a number someone has invited
-- can get a sign-in code and become a user while a number nobody knows
-- cannot. No runtime role reads it directly.
--
-- An invitation past its expiry is not shown even while its status is still
-- pending (nothing ends it on time; accept refuses it).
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

-- The view's owner reads pending invitations under its own policy.
GRANT SELECT ON organization.invitations TO organization_contract;
CREATE POLICY contract_pending ON organization.invitations FOR SELECT TO organization_contract
    USING (status = 'pending');

CREATE VIEW organization.pending_invitation_phones_v1 WITH (security_barrier) AS
    SELECT DISTINCT i.phone_e164
    FROM organization.invitations i
    WHERE i.status = 'pending'
      AND i.expires_at > pg_catalog.clock_timestamp();

GRANT USAGE ON SCHEMA organization TO shared_auth;
GRANT SELECT ON organization.pending_invitation_phones_v1 TO shared_auth;

ALTER VIEW organization.pending_invitation_phones_v1 OWNER TO organization_contract;
