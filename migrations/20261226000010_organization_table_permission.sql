-- V5 (decided by Mwapsam 26 Dec 2026): the permission for Restaurant tables,
-- added to DEC-31's matrix as reference data. `table.manage` (Owner and
-- Manager) creates, renames and closes a table. Taking orders reuses
-- `sale.create` (Owner, Manager, Cashier), and every active member reads the
-- tables, as they read tills, so neither needs a permission of its own.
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
    ('table.manage', 'Create, rename and close Restaurant tables (V5)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'table.manage'),
    ('manager', 'table.manage');
