-- ScanPay staff correct a registration before its owner accepts it (slice
-- R2; decided by Mwapsam 27 Dec 2026): they cancel a founding claim with a
-- reason, issue a new one (also after one expired), and correct the
-- business's names, product and TPIN. Two changes:
--
-- 1. shared_producer may update an organization's legal and trading names
--    and its TPIN, in that organization's context only (the existing policy).
--    Only a staff command does it, and only before the registration is
--    accepted; the Owner never does (the name and TPIN are ScanPay's).
-- 2. A staff member holding `register_business` reads every organization
--    and founding claim, but only with no organization context (a read for
--    the user alone), so a staff command finds the organization it names.
--    In an organization's context the existing policies apply unchanged.
--
-- Tested by crates/infra/db/tests/registration_tables.rs and
-- crates/domains/shared/tests/registration_corrections.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

GRANT UPDATE (legal_name, trading_name, tpin) ON shared.organizations TO shared_producer;

CREATE POLICY staff_read ON shared.organizations FOR SELECT TO shared_producer
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND EXISTS (SELECT 1 FROM shared.staff_grants g
                       WHERE g.user_id = nullif(current_setting('app.user_id', true), '')::uuid
                         AND g.scope = 'register_business' AND g.revoked_at IS NULL));

CREATE POLICY staff_read ON shared.founding_claims FOR SELECT TO shared_producer
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND EXISTS (SELECT 1 FROM shared.staff_grants g
                       WHERE g.user_id = nullif(current_setting('app.user_id', true), '')::uuid
                         AND g.scope = 'register_business' AND g.revoked_at IS NULL));
