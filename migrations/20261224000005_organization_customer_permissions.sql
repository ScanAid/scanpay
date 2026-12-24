-- V24 (decided by Mwapsam 24 Dec 2026): the permissions for customer records,
-- added to DEC-31's matrix as reference data. `customer.manage` (Owner and
-- Manager) creates, edits and erases a customer; `customer.read` (Owner,
-- Manager, Cashier, Viewer) looks one up. Finance holds neither: nothing it
-- does needs a customer's name or phone yet.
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
    ('customer.manage', 'Create, edit and erase customer records (V24)'),
    ('customer.read', 'Look up customer records (V24)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'customer.manage'),
    ('manager', 'customer.manage'),
    ('owner', 'customer.read'),
    ('manager', 'customer.read'),
    ('cashier', 'customer.read'),
    ('viewer', 'customer.read');
