-- shared.command_keys (04 §8.0.2; 05 §4 TX-7; Organization 0.4 §3.8 is the
-- reference design). shared's own commands only; every domain keeps its own.
--
-- One table, two scopes (decided 17 Dec 2026, Mwapsam):
--   * organization keys: UNIQUE (organization_id, command_kind, key);
--   * create_organization, which runs before any organization exists: keyed
--     to the signed-in user, UNIQUE (user_id, command_kind, key).
--
-- The key is inserted first in the command's transaction, before a savepoint,
-- and completed with its outcome before commit. A deferred check refuses a
-- commit that leaves a key without an outcome, so a retry never finds a key
-- that will never finish. The outcome never changes once stored.
--
-- Tested by crates/infra/db/tests/command_keys.rs, and through CommandTx in
-- crates/tx/tests/command_tx.rs. Runs as scanpay_migrator, whose sessions act
-- as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE shared.command_keys (
    id                  uuid PRIMARY KEY,
    organization_id     uuid,
    user_id             uuid NOT NULL,
    command_kind        text NOT NULL CHECK (command_kind ~ '^[a-z][a-z_]{0,62}$'),
    key                 uuid NOT NULL,
    fingerprint_version smallint NOT NULL CHECK (fingerprint_version > 0),
    fingerprint         bytea NOT NULL CHECK (length(fingerprint) = 32),
    outcome             text CHECK (outcome IN ('succeeded', 'refused')),
    refusal_code        text CHECK (refusal_code ~ '^[a-z][a-z_]{0,62}$'),
    result              jsonb,
    created_at          timestamptz NOT NULL,
    completed_at        timestamptz,
    CHECK (organization_id IS NOT NULL OR command_kind = 'create_organization'),
    CHECK ((outcome IS NULL) = (completed_at IS NULL)),
    CHECK (outcome IS NULL OR (outcome = 'refused') = (refusal_code IS NOT NULL)),
    CHECK (outcome IS NULL OR (outcome = 'succeeded') = (result IS NOT NULL))
);

CREATE UNIQUE INDEX command_keys_organization_scope
    ON shared.command_keys (organization_id, command_kind, key)
    WHERE organization_id IS NOT NULL;
CREATE UNIQUE INDEX command_keys_user_scope
    ON shared.command_keys (user_id, command_kind, key)
    WHERE organization_id IS NULL;

CREATE TRIGGER outcome_is_final BEFORE UPDATE ON shared.command_keys
    FOR EACH ROW EXECUTE FUNCTION shared.set_once('outcome', 'refusal_code', 'result', 'completed_at');

-- Checked at commit: the row as it stands then must carry an outcome.
CREATE FUNCTION shared.command_key_has_outcome() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM shared.command_keys WHERE id = NEW.id AND outcome IS NULL) THEN
        RAISE EXCEPTION 'command key % committed without an outcome', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION shared.command_key_has_outcome() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER has_outcome_at_commit AFTER INSERT ON shared.command_keys
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION shared.command_key_has_outcome();

ALTER TABLE shared.command_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.command_keys FORCE ROW LEVEL SECURITY;

-- shared_producer only. No DELETE: retention is N12. The identifying columns
-- are never updated; only the outcome, once.
GRANT SELECT, INSERT ON shared.command_keys TO shared_producer;
GRANT UPDATE (outcome, refusal_code, result, completed_at) ON shared.command_keys TO shared_producer;

-- nullif: on a pooled connection that once had a context, a missing setting
-- reads as '' rather than NULL, and ''::uuid would raise instead of matching
-- nothing.
CREATE POLICY own_scope ON shared.command_keys TO shared_producer
    USING (
        (organization_id IS NULL
         AND user_id = nullif(current_setting('app.user_id', true), '')::uuid)
        OR organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (
        (organization_id IS NULL
         AND user_id = nullif(current_setting('app.user_id', true), '')::uuid)
        OR organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
