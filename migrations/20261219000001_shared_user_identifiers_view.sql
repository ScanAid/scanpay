-- shared.user_identifiers_v1 (04 §8.0.5, CR-4; decided by Mwapsam 19 Dec
-- 2026 with invitations): the context user's own verified phone numbers,
-- read-only, for organization, which matches an invitation to the phone of
-- the person accepting it. It shows nothing without `app.user_id`, nothing
-- unverified, and no one else's numbers: it is not a lookup of other users.
-- Tested by crates/infra/db/tests/invitation_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

GRANT SELECT ON shared.user_identifiers TO shared_contract;
CREATE POLICY contract_read ON shared.user_identifiers FOR SELECT TO shared_contract
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid
           AND verified_at IS NOT NULL);

CREATE VIEW shared.user_identifiers_v1 WITH (security_barrier) AS
    SELECT i.user_id, i.kind, i.value_e164
    FROM shared.user_identifiers i
    WHERE i.user_id = nullif(current_setting('app.user_id', true), '')::uuid
      AND i.verified_at IS NOT NULL;

GRANT SELECT ON shared.user_identifiers_v1 TO organization_producer;

ALTER VIEW shared.user_identifiers_v1 OWNER TO shared_contract;
