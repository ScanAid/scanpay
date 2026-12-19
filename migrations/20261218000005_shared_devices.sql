-- shared's device enrollment (04 §8.0.2–8.0.4; R-06, decided 17 Dec 2026):
-- devices, single-use enrollment codes, failed enrollment attempts per
-- source address, and shared.enroll_device, the shared_auth function a
-- terminal reaches with only a code. Tested by
-- crates/infra/db/tests/device_tables.rs and
-- crates/domains/shared/tests/devices.rs.
--
-- Decided 18 Dec 2026 (Mwapsam): failures are counted in the database, keyed
-- by an HMAC of the client address (never the raw address); a till may have
-- many devices, but a public key binds once; the terminal proves its key by
-- signing the code; codes are HMACs under the auth key. ADR-018 (cashier
-- sign-in) stays Open: no PIN credential here.
--
-- Proposed: a device is active or revoked, and revoked is final; codes last
-- 10 minutes; 10 failures per address per 10 minutes, then rate_limited.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- device_enrollment_codes: issued by an administrator for one till; used
-- once, within 10 minutes. code_hash is HMAC-SHA-256 under the server key.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.device_enrollment_codes (
    id                uuid PRIMARY KEY,
    organization_id   uuid NOT NULL,
    till_ref          uuid NOT NULL,
    code_hash         bytea NOT NULL UNIQUE CHECK (length(code_hash) = 32),
    issued_by_user_id uuid NOT NULL,
    created_at        timestamptz NOT NULL,
    expires_at        timestamptz NOT NULL CHECK (expires_at > created_at),
    used_at           timestamptz,
    device_id         uuid,
    CHECK ((used_at IS NULL) = (device_id IS NULL))
);

-- ---------------------------------------------------------------------------
-- devices: one organization and till for life. Only status moves, active to
-- revoked, once.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.devices (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    kind                text NOT NULL CHECK (kind = 'pos_terminal'),
    till_ref            uuid NOT NULL,
    public_key          bytea NOT NULL UNIQUE,
    status              text NOT NULL CHECK (status IN ('active', 'revoked')),
    enrolled_by_user_id uuid NOT NULL,
    enrollment_code_id  uuid NOT NULL UNIQUE,
    enrolled_at         timestamptz NOT NULL,
    revoked_at          timestamptz,
    revoked_by_user_id  uuid,
    version             integer NOT NULL CHECK (version > 0),
    CHECK ((status = 'revoked') = (revoked_at IS NOT NULL)),
    CHECK ((revoked_at IS NULL) = (revoked_by_user_id IS NULL))
);
CREATE INDEX devices_by_till ON shared.devices (organization_id, till_ref);

CREATE FUNCTION shared.devices_revoked_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status = 'revoked' THEN
        RAISE EXCEPTION 'device % is revoked', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a device change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.devices_revoked_is_final() FROM PUBLIC;

CREATE TRIGGER revoked_is_final BEFORE UPDATE ON shared.devices
    FOR EACH ROW EXECUTE FUNCTION shared.devices_revoked_is_final();

-- ---------------------------------------------------------------------------
-- device_enrollment_failures: wrong, expired or used codes per source
-- address (an HMAC, never the address). Not tenant data: a wrong code names
-- no organization. Only shared.enroll_device reaches it.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.device_enrollment_failures (
    id           uuid PRIMARY KEY,
    address_hash bytea NOT NULL CHECK (length(address_hash) = 32),
    failed_at    timestamptz NOT NULL
);
CREATE INDEX device_enrollment_failures_recent
    ON shared.device_enrollment_failures (address_hash, failed_at);

ALTER TABLE shared.device_enrollment_codes ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.device_enrollment_codes FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.devices ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.devices FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.device_enrollment_failures ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.device_enrollment_failures FORCE ROW LEVEL SECURITY;

-- The producer: issues codes, lists and revokes devices, in its session's
-- organization only.
GRANT SELECT, INSERT ON shared.device_enrollment_codes TO shared_producer;
GRANT SELECT ON shared.devices TO shared_producer;
GRANT UPDATE (status, revoked_at, revoked_by_user_id, version) ON shared.devices TO shared_producer;

CREATE POLICY own_organization ON shared.device_enrollment_codes TO shared_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON shared.devices TO shared_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- shared_auth, for its definer function only (ADR-017 A2): every
-- organization, because a terminal holds only a code.
GRANT SELECT ON shared.device_enrollment_codes TO shared_auth;
GRANT UPDATE (used_at, device_id) ON shared.device_enrollment_codes TO shared_auth;
GRANT SELECT, INSERT ON shared.devices TO shared_auth;
GRANT SELECT, INSERT, DELETE ON shared.device_enrollment_failures TO shared_auth;
GRANT INSERT ON shared.audit_records TO shared_auth;
CREATE POLICY auth_enroll ON shared.device_enrollment_codes TO shared_auth
    USING (true) WITH CHECK (true);
CREATE POLICY auth_enroll ON shared.devices TO shared_auth
    USING (true) WITH CHECK (true);
CREATE POLICY auth_enroll ON shared.device_enrollment_failures TO shared_auth
    USING (true) WITH CHECK (true);
CREATE POLICY auth_enroll ON shared.audit_records FOR INSERT TO shared_auth
    WITH CHECK (producer = 'shared' AND action = 'enroll_device');

-- ---------------------------------------------------------------------------
-- shared.enroll_device: one call, one transaction. Returns the outcome and,
-- when it names one, the device and its organization and till:
--   enrolled             the device is active
--   replayed             this key already enrolled with this code (a retry)
--   rate_limited         10 failures from this address in 10 minutes
--   code_invalid         no such code               (a failure)
--   code_used            used by another key         (a failure; audited)
--   code_expired         past its 10 minutes         (a failure; audited)
--   device_already_bound the key is another device's (audited)
-- Failures are written even though the request fails: the caller commits.
-- ---------------------------------------------------------------------------

SET ROLE shared_auth;

CREATE FUNCTION shared.enroll_device(
    p_address_hash bytea, p_code_hash bytea, p_device_id uuid, p_public_key bytea,
    p_correlation_id text)
    RETURNS TABLE (outcome text, device_id uuid, organization_id uuid, till_ref uuid)
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_eval timestamptz;
    recent integer;
    c shared.device_enrollment_codes%ROWTYPE;
    bound_key bytea;
    refusal text;
BEGIN
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended('enroll:' || pg_catalog.encode(p_address_hash, 'hex'), 0));
    t_eval := pg_catalog.clock_timestamp();
    DELETE FROM shared.device_enrollment_failures f
        WHERE f.address_hash = p_address_hash AND f.failed_at <= t_eval - interval '10 minutes';
    SELECT count(*) INTO recent FROM shared.device_enrollment_failures f
        WHERE f.address_hash = p_address_hash;
    IF recent >= 10 THEN
        RETURN QUERY SELECT 'rate_limited'::text, NULL::uuid, NULL::uuid, NULL::uuid;
        RETURN;
    END IF;

    SELECT * INTO c FROM shared.device_enrollment_codes e
        WHERE e.code_hash = p_code_hash FOR UPDATE;
    IF NOT FOUND THEN
        INSERT INTO shared.device_enrollment_failures (id, address_hash, failed_at)
            VALUES (gen_random_uuid(), p_address_hash, t_eval);
        RETURN QUERY SELECT 'code_invalid'::text, NULL::uuid, NULL::uuid, NULL::uuid;
        RETURN;
    END IF;

    IF c.used_at IS NOT NULL THEN
        SELECT d.public_key INTO bound_key FROM shared.devices d WHERE d.id = c.device_id;
        IF bound_key = p_public_key THEN
            RETURN QUERY SELECT 'replayed'::text, c.device_id, c.organization_id, c.till_ref;
            RETURN;
        END IF;
        refusal := 'code_used';
    ELSIF c.expires_at <= t_eval THEN
        refusal := 'code_expired';
    END IF;

    IF refusal IS NULL THEN
        INSERT INTO shared.devices
            (id, organization_id, kind, till_ref, public_key, status, enrolled_by_user_id,
             enrollment_code_id, enrolled_at, version)
            VALUES (p_device_id, c.organization_id, 'pos_terminal', c.till_ref, p_public_key,
                    'active', c.issued_by_user_id, c.id, t_eval, 1)
            ON CONFLICT (public_key) DO NOTHING;
        IF NOT FOUND THEN
            refusal := 'device_already_bound';
        END IF;
    ELSE
        INSERT INTO shared.device_enrollment_failures (id, address_hash, failed_at)
            VALUES (gen_random_uuid(), p_address_hash, t_eval);
    END IF;

    INSERT INTO shared.audit_records
        (id, organization_id, producer, actor_kind, actor_ref, device_ref, action, target_type,
         target_id, outcome, refusal_code, correlation_id, occurred_at)
        VALUES (gen_random_uuid(), c.organization_id, 'shared', 'device', NULL,
                CASE WHEN refusal IS NULL THEN p_device_id END, 'enroll_device',
                'device_enrollment_code', c.id,
                CASE WHEN refusal IS NULL THEN 'succeeded' ELSE 'refused' END, refusal,
                p_correlation_id, t_eval);

    IF refusal IS NOT NULL THEN
        RETURN QUERY SELECT refusal, NULL::uuid, c.organization_id, NULL::uuid;
        RETURN;
    END IF;
    UPDATE shared.device_enrollment_codes e SET used_at = t_eval, device_id = p_device_id
        WHERE e.id = c.id;
    RETURN QUERY SELECT 'enrolled'::text, p_device_id, c.organization_id, c.till_ref;
END
$function$;

REVOKE ALL ON FUNCTION shared.enroll_device(bytea, bytea, uuid, bytea, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.enroll_device(bytea, bytea, uuid, bytea, text) TO shared_producer;

SET ROLE scanpay_owner;
