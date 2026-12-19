-- Phase 2 returns and cash refunds (POS-14, POS-15): two permission codes
-- added to DEC-31's matrix as reference data (decided by Mwapsam 19 Dec
-- 2026). `return.authorize`: Owner and Manager record a return, authorized
-- as it is recorded. `refund.request`: Owner, Manager and Cashier ask for a
-- cash refund at a till terminal. Approving the refund stays `cash.approve`
-- (never one's own, R7); paying it out is `till.operate`. Tested by
-- crates/infra/db/tests/organization_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

INSERT INTO organization.permissions (code, description) VALUES
    ('return.authorize', 'Record a return of a completed sale''s lines (POS-14)'),
    ('refund.request',   'Ask for a cash refund against a return (POS-15)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner',   'return.authorize'),
    ('manager', 'return.authorize'),
    ('owner',   'refund.request'),
    ('manager', 'refund.request'),
    ('cashier', 'refund.request');
