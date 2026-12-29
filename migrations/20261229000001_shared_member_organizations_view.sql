-- shared.member_organizations_v1 (the owner's home, asked for by Mwapsam
-- 29 Dec 2026): the organizations the context user belongs to, with their
-- names and status, for GET /v1/me/organizations. A person signs in with no
-- organization and must be able to see which ones they can choose.
--
-- A view of its own rather than a policy for shared_producer on
-- shared.organizations: the staff commands read that table with no
-- organization in context, and what a member may see must not reach them.
-- shared_producer's own reads of the table are unchanged.
--
-- Like organization.own_memberships_v1, it shows rows only when no
-- organization is in context. The TPIN is not shown.
--
-- Tested by crates/infra/db/tests/member_organizations_tables.rs and
-- crates/domains/shared/tests/my_organizations.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE POLICY contract_member ON shared.organizations FOR SELECT TO shared_contract
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND id IN (SELECT m.organization_id FROM organization.own_memberships_v1 m));

CREATE VIEW shared.member_organizations_v1 WITH (security_barrier) AS
    SELECT o.id AS organization_id,
           o.legal_name,
           o.trading_name,
           o.status,
           m.product,
           m.role_code,
           m.membership_status,
           m.joined_at
    FROM organization.own_memberships_v1 m
    JOIN shared.organizations o ON o.id = m.organization_id;

GRANT SELECT ON shared.member_organizations_v1 TO shared_producer;

ALTER VIEW shared.member_organizations_v1 OWNER TO shared_contract;
