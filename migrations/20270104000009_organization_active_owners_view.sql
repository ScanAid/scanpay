-- organization.active_owners_v1 (slice S's business lookup; decided by
-- Mwapsam 2 Jan 2027): which users are active Owners of which businesses,
-- and nothing else. Only shared_auth reads it, inside
-- shared.businesses_owned_by_phone and shared.owners_of_businesses, which
-- answer only ScanPay staff holding `manage_owners`. No runtime role reads
-- it directly, and with a business in context it is empty.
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

-- The view's owner reads active Owners under its own policy. Its other views
-- over memberships keep their own filters, so they show no more than before.
CREATE POLICY contract_active_owners ON organization.memberships FOR SELECT TO organization_contract
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND role_code = 'owner' AND status = 'active');

CREATE VIEW organization.active_owners_v1 WITH (security_barrier) AS
    SELECT m.organization_id, m.user_id
    FROM organization.memberships m
    WHERE m.role_code = 'owner' AND m.status = 'active'
      AND nullif(current_setting('app.organization_id', true), '') IS NULL;

GRANT SELECT ON organization.active_owners_v1 TO shared_auth;

ALTER VIEW organization.active_owners_v1 OWNER TO organization_contract;
