-- shared.member_names_v1 (staff names, asked for by Mwapsam 30 Dec 2026):
-- the name each live member of the context organization gave when they signed
-- up, for organization, whose team list (GET /v1/members) showed people by
-- phone number only. Names are personal data: the view shows the user's id and
-- name and nothing else, never a phone number, status or anyone outside the
-- organization in context.
--
-- Who counts as a member comes from organization's own contract view,
-- member_permissions_v1 (active and suspended; every role holds a
-- permission), as the till sign-in list already does (20261228000007).
-- With no organization in context there are no rows.
--
-- Tested by crates/infra/db/tests/member_names_tables.rs and
-- crates/domains/organization/tests/team.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- shared_contract already has USAGE on the organization schema (20261229000000).
-- member_permissions_v1 belongs to organization_contract, so only that role
-- can grant on it, as in 20261218000002.
SET ROLE organization_contract;
GRANT SELECT ON organization.member_permissions_v1 TO shared_contract;
SET ROLE scanpay_owner;

GRANT SELECT (id, display_name) ON shared.users TO shared_contract;
CREATE POLICY contract_member_names ON shared.users FOR SELECT TO shared_contract
    USING (id IN (SELECT p.user_id FROM organization.member_permissions_v1 p));

CREATE VIEW shared.member_names_v1 WITH (security_barrier) AS
    SELECT u.id AS user_id, u.display_name
    FROM shared.users u
    WHERE u.id IN (SELECT p.user_id FROM organization.member_permissions_v1 p);

GRANT SELECT ON shared.member_names_v1 TO organization_producer;

ALTER VIEW shared.member_names_v1 OWNER TO shared_contract;
