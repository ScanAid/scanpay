-- organization.own_memberships_v1 (the owner's home, asked for by Mwapsam
-- 29 Dec 2026): the context user's own live memberships (active and
-- suspended) in every organization, with the role and the product each
-- organization runs, for a person who has signed in and not yet chosen an
-- organization. Only shared_contract reads it, inside
-- shared.member_organizations_v1 (20261229000001), which adds the names.
-- No runtime role reads it directly.
--
-- It shows rows only when no organization is in context, so nothing running
-- inside one organization can see across organizations through it.
--
-- The organization_contract role's other views each filter on the context
-- organization themselves, so the two policies below show them nothing new.
--
-- Tested by crates/infra/db/tests/member_organizations_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE POLICY contract_own_user ON organization.memberships FOR SELECT TO organization_contract
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- The memberships read here are themselves limited to the context user's.
CREATE POLICY contract_own_user ON organization.business_settings FOR SELECT TO organization_contract
    USING (nullif(current_setting('app.organization_id', true), '') IS NULL
           AND organization_id IN (SELECT m.organization_id FROM organization.memberships m
                                   WHERE m.user_id = nullif(current_setting('app.user_id', true), '')::uuid
                                     AND m.status IN ('active', 'suspended')));

-- The product is stored in the transaction that makes the founder Owner, so
-- every organization with a member has one (20261226000009).
CREATE VIEW organization.own_memberships_v1 WITH (security_barrier) AS
    SELECT m.organization_id,
           m.role_code,
           m.status AS membership_status,
           m.joined_at,
           s.product
    FROM organization.memberships m
    JOIN organization.business_settings s ON s.organization_id = m.organization_id
    WHERE m.status IN ('active', 'suspended')
      AND m.user_id = nullif(current_setting('app.user_id', true), '')::uuid
      AND nullif(current_setting('app.organization_id', true), '') IS NULL;

GRANT USAGE ON SCHEMA organization TO shared_contract;
GRANT SELECT ON organization.own_memberships_v1 TO shared_contract;

ALTER VIEW organization.own_memberships_v1 OWNER TO organization_contract;
