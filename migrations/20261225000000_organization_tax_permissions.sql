-- V23 (decided by Mwapsam 25 Dec 2026): the permissions for an organization's
-- sales tax rate, added to DEC-31's matrix as reference data. `tax.manage`
-- (Owner only) sets the rate; `tax.read` (Owner, Manager, Finance) reads it
-- and its history. Cashier and Viewer hold neither: a sale takes the rate on
-- the server, and the tax part shows on the receipt.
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
    ('tax.manage', 'Set the organization''s sales tax rate (V23)'),
    ('tax.read', 'Read the organization''s sales tax rate and its history (V23)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'tax.manage'),
    ('owner', 'tax.read'),
    ('manager', 'tax.read'),
    ('finance', 'tax.read');
