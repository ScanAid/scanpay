-- POS-26 and V1 amended 17 Dec 2026; V5 decided 26 Dec 2026 (Phase 4 started
-- by owner override): the product an organization runs (`retail`,
-- `restaurant`, `fuel` or `transit`), a business setting written by
-- organization (04 §8.4) and read by every product module through the narrow
-- contract view `organization_product_v1`. It is set once, when the founder
-- becomes Owner (the same transaction as the founding membership), and never
-- changes: V30 (changing a product) is Open and not supported.
--
-- Tested by crates/domains/organization/tests/product_setting.rs.
--
-- Backfill: every organization that exists now runs Retail, the only product
-- that existed. The table is under FORCE ROW LEVEL SECURITY, which applies to
-- its owner too, so the backfill lifts FORCE on the two tables it touches
-- and restores it in this migration (one transaction); nothing else runs in
-- between. It reads shared.organizations once, as the owner, and no foreign
-- key crosses the schemas (04 §8.4).
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE organization.business_settings (
    organization_id uuid PRIMARY KEY,
    product         text NOT NULL CHECK (product IN ('retail', 'restaurant', 'fuel', 'transit')),
    set_at          timestamptz NOT NULL
);

ALTER TABLE organization.business_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.business_settings FORCE ROW LEVEL SECURITY;

-- The producer writes a setting once and reads it back; it can never update
-- or delete one. The trigger says the same to anyone else, the owner included.
GRANT SELECT, INSERT ON organization.business_settings TO organization_producer;

CREATE POLICY own_organization ON organization.business_settings TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE FUNCTION organization.business_settings_are_final() RETURNS trigger
    LANGUAGE plpgsql AS $fn$
BEGIN
    RAISE EXCEPTION 'an organization''s product never changes (V30 is Open)'
        USING ERRCODE = 'integrity_constraint_violation';
END
$fn$;

CREATE TRIGGER business_settings_are_final
    BEFORE UPDATE OR DELETE ON organization.business_settings
    FOR EACH ROW EXECUTE FUNCTION organization.business_settings_are_final();

-- Backfill: existing organizations run Retail.
ALTER TABLE organization.business_settings NO FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.organizations NO FORCE ROW LEVEL SECURITY;
INSERT INTO organization.business_settings (organization_id, product, set_at)
SELECT o.id, 'retail', o.created_at
FROM shared.organizations o
WHERE NOT EXISTS (
    SELECT 1 FROM organization.business_settings s WHERE s.organization_id = o.id);
ALTER TABLE shared.organizations FORCE ROW LEVEL SECURITY;
ALTER TABLE organization.business_settings FORCE ROW LEVEL SECURITY;

-- organization_product_v1: the session's organization and its product, for
-- every product module (04 §8.4; ADR-017 option B: owned by
-- organization_contract, which reads the base table under its own policy).
GRANT SELECT ON organization.business_settings TO organization_contract;
CREATE POLICY contract_read ON organization.business_settings FOR SELECT TO organization_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW organization.organization_product_v1 WITH (security_barrier) AS
    SELECT organization_id, product
    FROM organization.business_settings
    WHERE organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT SELECT ON organization.organization_product_v1 TO retail_producer;

ALTER VIEW organization.organization_product_v1 OWNER TO organization_contract;
