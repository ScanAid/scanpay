-- POS-17 (Phase 2): the permission to rebuild an organization's report totals
-- (Mwapsam, 25 Dec 2026), added to DEC-31's matrix as reference data.
-- `report.rebuild` is the Owner's alone: it rewrites every total the reports
-- read, from the sales, returns and refunds themselves.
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
    ('report.rebuild', 'Rebuild the organization''s report totals from its sales, returns and refunds');

INSERT INTO organization.role_permissions (role_code, permission_code) VALUES
    ('owner', 'report.rebuild');
