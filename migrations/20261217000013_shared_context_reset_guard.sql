-- Every policy and contract view in shared reads app.organization_id and
-- app.user_id through nullif(…, '') (05 §4 TX-5: a missing context matches
-- nothing and never raises).
--
-- On a pooled connection that once ran SET LOCAL app.*, the setting reads as
-- '' after that transaction, not NULL, and ''::uuid raised 22P02 in the
-- policies of 20261217000010 and 20261217000011. Unreachable through
-- scanpay-tx, which always sets both, but a failed cast is an error someone
-- could catch and route around, and a write must be refused by row-level
-- security instead (42501). Same rules otherwise: no policy changes who may
-- see or write what. 20261217000012 already reads the settings this way.
--
-- Tested by crates/infra/db/tests/context_reset.rs. Runs as scanpay_migrator,
-- whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- organizations (20261217000010)
ALTER POLICY shared_producer_own ON shared.organizations
    USING (id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (id = nullif(current_setting('app.organization_id', true), '')::uuid);
ALTER POLICY contract_read ON shared.organizations
    USING (id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- audit_records and outbox_events: each producer inserts for the session's
-- organization and its own name only (20261217000010).
DO $producers$
DECLARE
    domain text;
    tbl text;
BEGIN
    FOREACH domain IN ARRAY ARRAY[
        'shared', 'organization', 'workflow', 'messaging', 'commerce',
        'payments', 'retail', 'finance', 'notifications', 'support'
    ] LOOP
        FOREACH tbl IN ARRAY ARRAY['audit_records', 'outbox_events'] LOOP
            EXECUTE format(
                'ALTER POLICY %I ON shared.%I '
                'WITH CHECK (organization_id = nullif(current_setting(''app.organization_id'', true), '''')::uuid '
                'AND producer = %L)',
                domain || '_insert', tbl, domain);
        END LOOP;
    END LOOP;
END
$producers$;

-- Own user only (20261217000011).
ALTER POLICY own_user ON shared.users
    USING (id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (id = nullif(current_setting('app.user_id', true), '')::uuid);
ALTER POLICY own_user ON shared.user_identifiers
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid);
ALTER POLICY own_user ON shared.user_credentials
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid);
ALTER POLICY own_user ON shared.user_sessions
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- organization_v1 is owned by shared_contract, so only shared_contract can
-- replace it; scanpay_owner holds that role with SET only (bootstrap.sql).
-- Same columns, same barrier; grants and owner are kept by REPLACE.
SET ROLE shared_contract;
CREATE OR REPLACE VIEW shared.organization_v1 WITH (security_barrier) AS
    SELECT id, legal_name, trading_name, status
    FROM shared.organizations
    WHERE id = nullif(current_setting('app.organization_id', true), '')::uuid;
SET ROLE scanpay_owner;
