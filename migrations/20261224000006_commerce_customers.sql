-- commerce's first tables (04 §8.2): commerce's command keys and `customers`.
-- Tested by crates/infra/db/tests/commerce_tables.rs.
--
-- V24 decided by Mwapsam 24 Dec 2026: commerce owns customer records (as
-- 04 §8.2 designs); a record holds a name, an optional phone and an optional
-- note, and nothing else; each records the member who took it, when, and that
-- the customer was told it is kept (`customer_informed`, always true: the
-- API refuses to create one otherwise); erasing blanks the name, phone and
-- note and keeps the row, so past records that name it still add up. Whether
-- that satisfies Zambia's Data Protection Act is a legal question this
-- migration doesn't settle: it stays a pilot-entry item (06 §2A).
--
-- Proposed here (05 §2, recorded there): a name is 1 to 80 characters, a note
-- 1 to 200; an erased customer's name is the fixed text 'Erased customer'.
-- A phone is unique within an organization while the customer holds it, so
-- erasing frees it. No DELETE is granted, and nothing but the name, phone,
-- note, status, erasure and version ever changes.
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
-- command_keys (Organization 0.4 §3.8; 05 §4 TX-7): commerce's own commands,
-- the same shape as retail's.
-- ---------------------------------------------------------------------------

CREATE TABLE commerce.command_keys (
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

CREATE FUNCTION commerce.command_key_outcome_is_final() RETURNS trigger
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
REVOKE ALL ON FUNCTION commerce.command_key_outcome_is_final() FROM PUBLIC;

CREATE TRIGGER outcome_is_final BEFORE UPDATE ON commerce.command_keys
    FOR EACH ROW EXECUTE FUNCTION commerce.command_key_outcome_is_final();

CREATE FUNCTION commerce.command_key_has_outcome() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM commerce.command_keys WHERE id = NEW.id AND outcome IS NULL) THEN
        RAISE EXCEPTION 'command key % committed without an outcome', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION commerce.command_key_has_outcome() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER has_outcome_at_commit AFTER INSERT ON commerce.command_keys
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION commerce.command_key_has_outcome();

-- ---------------------------------------------------------------------------
-- customers (04 §8.2). The phone is personal data.
-- ---------------------------------------------------------------------------

CREATE TABLE commerce.customers (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL,
    display_name       text NOT NULL
        CHECK (char_length(display_name) BETWEEN 1 AND 80 AND display_name = btrim(display_name)),
    phone_e164         text CHECK (phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    note               text
        CHECK (char_length(note) BETWEEN 1 AND 200 AND note = btrim(note)),
    status             text NOT NULL CHECK (status IN ('active', 'erased')),
    customer_informed  boolean NOT NULL CHECK (customer_informed),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    erased_at          timestamptz,
    erased_by_user_id  uuid,
    version            integer NOT NULL CHECK (version > 0),
    UNIQUE (id, organization_id),
    CHECK ((status = 'erased') = (erased_at IS NOT NULL)),
    CHECK ((status = 'erased') = (erased_by_user_id IS NOT NULL)),
    CHECK (status <> 'erased'
           OR (display_name = 'Erased customer' AND phone_e164 IS NULL AND note IS NULL))
);

CREATE UNIQUE INDEX customers_phone_per_organization
    ON commerce.customers (organization_id, phone_e164)
    WHERE phone_e164 IS NOT NULL;
CREATE INDEX customers_by_organization ON commerce.customers (organization_id, id);

-- An erased customer never changes again, and every change moves the version
-- by one, so a stale edit can be told from a current one.
CREATE FUNCTION commerce.customers_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status = 'erased' THEN
        RAISE EXCEPTION 'customer % was erased and cannot change', OLD.id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a customer changes by one version at a time'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION commerce.customers_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON commerce.customers
    FOR EACH ROW EXECUTE FUNCTION commerce.customers_transition();

ALTER TABLE commerce.command_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE commerce.command_keys FORCE ROW LEVEL SECURITY;
ALTER TABLE commerce.customers ENABLE ROW LEVEL SECURITY;
ALTER TABLE commerce.customers FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON commerce.command_keys TO commerce_producer;
GRANT UPDATE (outcome, refusal_code, result, completed_at) ON commerce.command_keys TO commerce_producer;
GRANT SELECT, INSERT ON commerce.customers TO commerce_producer;
GRANT UPDATE (display_name, phone_e164, note, status, erased_at, erased_by_user_id, version)
    ON commerce.customers TO commerce_producer;

CREATE POLICY own_organization ON commerce.command_keys TO commerce_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON commerce.customers TO commerce_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
