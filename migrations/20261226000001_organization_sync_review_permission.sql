-- POS-22 (Phase 3): the permission to resolve a sale held in the offline
-- review queue (Mwapsam, 25 Dec 2026: an Owner or Manager accepts or rejects
-- it, audited, never the member who synced it), added to DEC-31's matrix as
-- reference data. `sync.review` is the Owner's and the Manager's.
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
    ('sync.review', 'List, accept and reject sales held for review after an offline sync');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'sync.review'),
    ('manager', 'sync.review');
