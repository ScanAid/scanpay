-- U6 slice 1 (decided by Mwapsam 23 Dec 2026): the permission to create and
-- rename branches, added to DEC-31's matrix as reference data. `branch.manage`:
-- Owner only. Seeing branches needs no permission beyond an active membership,
-- as for tills. Moving a till uses the existing `till.manage`.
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
    ('branch.manage', 'Create and rename branches (U6)');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'branch.manage');
