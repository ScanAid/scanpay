-- retail's first tables (04 §8.4): retail's command keys and tills.
-- Tested by crates/infra/db/tests/retail_tables.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): V4a, the catalogue is retail's (its tables
-- come in a later migration); U6 stays Open, so branch_ref is nullable and
-- no branch table exists; one slice per migration.
--
-- Proposed here (05 §2, recorded there): a till code is 1 to 8 upper-case
-- letters or digits (it appears in receipt numbers, V28); a name is 1 to 80
-- characters; status is active or retired, and only active is written until
-- a retire command exists. No UPDATE or DELETE is granted yet: no command
-- edits a till, and receipts (which move next_receipt_seq) grant theirs with
-- their own migration.
--
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- command_keys (Organization 0.4 §3.8; 05 §4 TX-7): retail's own commands,
-- the same shape as organization's.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.command_keys (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    actor_user_id       uuid,
    command_kind        text NOT NULL CHECK (command_kind ~ '^[a-z][a-z_]{0,62}$'),
    key                 uuid NOT NULL,
    fingerprint_version smallint NOT NULL CHECK (fingerprint_version > 0),
    fingerprint         bytea NOT NULL CHECK (length(fingerprint) = 32),
    outcome             text CHECK (outcome IN ('succeeded', 'refused')),
    refusal_code        text CHECK (refusal_code ~ '^[a-z][a-z_]{0,62}$'),
    result              jsonb,
    created_at          timestamptz NOT NULL,
    completed_at        timestamptz,
    UNIQUE (organization_id, command_kind, key),
    CHECK ((outcome IS NULL) = (completed_at IS NULL)),
    CHECK (outcome IS NULL OR (outcome = 'refused') = (refusal_code IS NOT NULL)),
    CHECK (outcome IS NULL OR (outcome = 'succeeded') = (result IS NOT NULL))
);

CREATE FUNCTION retail.command_key_outcome_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.outcome IS NOT NULL THEN
        RAISE EXCEPTION 'command key % already has its outcome', OLD.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.command_key_outcome_is_final() FROM PUBLIC;

CREATE TRIGGER outcome_is_final BEFORE UPDATE ON retail.command_keys
    FOR EACH ROW EXECUTE FUNCTION retail.command_key_outcome_is_final();

CREATE FUNCTION retail.command_key_has_outcome() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM retail.command_keys WHERE id = NEW.id AND outcome IS NULL) THEN
        RAISE EXCEPTION 'command key % committed without an outcome', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.command_key_has_outcome() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER has_outcome_at_commit AFTER INSERT ON retail.command_keys
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.command_key_has_outcome();

-- ---------------------------------------------------------------------------
-- tills (04 §8.4). next_receipt_seq is the till's receipt counter, taken
-- under the till's row lock by the tender that completes a sale.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.tills (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL,
    branch_ref         uuid,
    code               text NOT NULL CHECK (code ~ '^[A-Z0-9]{1,8}$'),
    name               text NOT NULL CHECK (char_length(name) BETWEEN 1 AND 80 AND name = btrim(name)),
    status             text NOT NULL CHECK (status IN ('active', 'retired')),
    next_receipt_seq   bigint NOT NULL CHECK (next_receipt_seq >= 1),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    version            integer NOT NULL CHECK (version > 0),
    UNIQUE (organization_id, code),
    UNIQUE (id, organization_id)
);

ALTER TABLE retail.command_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.command_keys FORCE ROW LEVEL SECURITY;
ALTER TABLE retail.tills ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.tills FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.command_keys TO retail_producer;
GRANT UPDATE (outcome, refusal_code, result, completed_at) ON retail.command_keys TO retail_producer;
GRANT SELECT, INSERT ON retail.tills TO retail_producer;

CREATE POLICY own_organization ON retail.command_keys TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON retail.tills TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
