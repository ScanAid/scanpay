-- V2 (decided by Mwapsam 27 Dec 2026): the permission for Transit setup,
-- added to DEC-31's matrix as reference data. `transit.manage` (Owner and
-- Manager) creates, renames and retires routes, and later sets fares and
-- trips. Every active member reads routes, as they read tills, so reading
-- needs no permission of its own.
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
    ('transit.manage', 'Create, rename and retire Transit routes, and set their fares and trips (V2)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'transit.manage'),
    ('manager', 'transit.manage');
