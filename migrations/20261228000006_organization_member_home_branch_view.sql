-- organization.member_home_branch_v1 (slice 1, PIN sign-in; decided by
-- Mwapsam 27 Dec 2026: a till's "Who is selling?" list shows every member
-- who can operate tills, those whose home branch is the till's branch
-- first). The context organization's live members (active or suspended)
-- that have a home branch, and that branch: nothing else. Read by shared's
-- producer, which builds the list. The home branch stays informational and
-- is never a limit (U6, 24 Dec 2026).
--
-- Tested by crates/infra/db/tests/pin_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The view's owner reads home branches under its own policy (it already
-- reads memberships for member_permissions_v1).
GRANT SELECT ON organization.member_home_branches TO organization_contract;
CREATE POLICY contract_read ON organization.member_home_branches FOR SELECT TO organization_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW organization.member_home_branch_v1 WITH (security_barrier) AS
    SELECT m.user_id, h.branch_ref AS home_branch_id
    FROM organization.memberships m
    JOIN organization.member_home_branches h
      ON h.membership_id = m.id AND h.organization_id = m.organization_id
    WHERE m.status IN ('active', 'suspended')
      AND m.organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT SELECT ON organization.member_home_branch_v1 TO shared_producer;

ALTER VIEW organization.member_home_branch_v1 OWNER TO organization_contract;
