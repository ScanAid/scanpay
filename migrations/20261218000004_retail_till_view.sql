-- retail.till_v1 (04 §8.0.3, §8.4): the session organization's tills, for
-- shared, which checks the till before it issues a device enrollment code.
-- Tested by crates/infra/db/tests/retail_tables.rs and roles.rs.
--
-- Owned by retail_contract, which reads the table under its own policy
-- (ADR-017 option B; Organization 0.4 §7.2). shared_producer is the only
-- reader, so it alone gets USAGE on schema retail beside retail's own roles.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

GRANT CREATE ON SCHEMA retail TO retail_contract;
GRANT SELECT ON retail.tills TO retail_contract;
CREATE POLICY contract_read ON retail.tills FOR SELECT TO retail_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW retail.till_v1 WITH (security_barrier) AS
    SELECT id, organization_id, code, name, status
    FROM retail.tills
    WHERE organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT USAGE ON SCHEMA retail TO shared_producer;
GRANT SELECT ON retail.till_v1 TO shared_producer;

ALTER VIEW retail.till_v1 OWNER TO retail_contract;
