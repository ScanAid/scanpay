-- commerce.customer_v1 (04 §8.0.3, §8.4): the session organization's
-- customers, for retail, which checks the customer a sale names and shows
-- their current name. It carries the id, the organization, the display name
-- and the status only: never the phone or the note.
-- V24 (decided by Mwapsam 24 Dec 2026, naming a customer on a sale).
-- Tested by crates/infra/db/tests/commerce_tables.rs and roles.rs.
--
-- Owned by commerce_contract, which reads the table under its own policy
-- (ADR-017 option B; as retail.till_v1 in 20261218000004). retail_producer is
-- the only reader, so it alone gets USAGE on schema commerce beside commerce's
-- own roles; it still cannot read the table.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

GRANT CREATE ON SCHEMA commerce TO commerce_contract;
GRANT SELECT ON commerce.customers TO commerce_contract;
CREATE POLICY contract_read ON commerce.customers FOR SELECT TO commerce_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW commerce.customer_v1 WITH (security_barrier) AS
    SELECT id, organization_id, display_name, status
    FROM commerce.customers
    WHERE organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT USAGE ON SCHEMA commerce TO retail_producer;
GRANT SELECT ON commerce.customer_v1 TO retail_producer;

ALTER VIEW commerce.customer_v1 OWNER TO commerce_contract;
