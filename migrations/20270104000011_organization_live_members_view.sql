-- organization.live_members_v1 (slice S; decided by Mwapsam 2 Jan 2027):
-- which users belong to which businesses now (active or suspended), and
-- nothing else. Only shared_auth reads it, inside shared.co_owner_phones,
-- which answers only the ScanPay staff member who approved a number's move.
-- No runtime role reads it directly, and with a business in context it is
-- empty.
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

-- The view's owner reads live memberships under its own policy. Its other
-- views over memberships keep their own filters, so they show no more than
-- before.
CREATE POLICY contract_live_members ON organization.memberships FOR SELECT TO organization_contract
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND status IN ('active', 'suspended'));

CREATE VIEW organization.live_members_v1 WITH (security_barrier) AS
    SELECT m.organization_id, m.user_id
    FROM organization.memberships m
    WHERE m.status IN ('active', 'suspended')
      AND nullif(current_setting('app.organization_id', true), '') IS NULL;

GRANT SELECT ON organization.live_members_v1 TO shared_auth;

ALTER VIEW organization.live_members_v1 OWNER TO organization_contract;
