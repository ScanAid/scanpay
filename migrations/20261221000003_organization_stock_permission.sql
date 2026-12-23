-- POS-13: the permission to change stock (decided by Mwapsam 21 Dec 2026),
-- added to DEC-31's matrix as reference data. `stock.manage`: Owner and
-- Manager. Seeing stock needs only `catalogue.read`, which every role has.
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
    ('stock.manage', 'Track a product''s stock, receive stock and adjust it (POS-13)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner',   'stock.manage'),
    ('manager', 'stock.manage');
