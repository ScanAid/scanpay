-- POS-18: the permission to export the organization's records in bulk
-- (decided by Mwapsam 21 Dec 2026), added to DEC-31's matrix as reference
-- data. `data.export`: Owner, Manager and Finance. A Viewer reads the same
-- records through `sale.read` but takes no bulk copy; a Cashier neither.
-- Tested by crates/infra/db/tests/organization_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

INSERT INTO organization.permissions (code, description) VALUES
    ('data.export', 'Export the organization''s sales, products and operational records (POS-18)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner',   'data.export'),
    ('manager', 'data.export'),
    ('finance', 'data.export');
