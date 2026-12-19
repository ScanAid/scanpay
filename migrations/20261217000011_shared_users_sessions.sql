-- Users, identifiers, credentials, sessions and OTP challenges (04 §8.0.2;
-- 05 §4 authentication protocol), with the shared_auth lookup functions of
-- ADR-017 A2. Tested by crates/infra/db/tests/auth_tables.rs.
--
-- Decided with it (owner, 17 Dec 2026):
-- - Access tokens are opaque. Only hashes are stored, and every request is
--   checked here, so a revoked session stops on its next request.
-- - Sign-in looks up through the shared_auth functions below, then writes as
--   shared_producer with app.user_id set; every table's policy is "own user".
-- - OTP challenges come before any user exists and are reached only through
--   issue_otp and verify_otp.
-- - Not here: user_identifiers_v1 (CR-4) comes with invitations, as an exact
--   lookup; PIN credentials wait for ADR-018; user_holds for Phase 2.
--
-- Token and code hashes are computed by the server (a keyed hash for OTP
-- codes and phone identifiers); the database stores and compares bytes only.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- A timestamp column that, once set, never changes (revocation, rotation,
-- consumption): R3, nothing is edited. Column names are trigger arguments.
CREATE FUNCTION shared.set_once() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    i integer;
    old_value text;
BEGIN
    FOR i IN 0 .. TG_NARGS - 1 LOOP
        old_value := to_jsonb(OLD) ->> TG_ARGV[i];
        IF old_value IS NOT NULL AND (to_jsonb(NEW) ->> TG_ARGV[i]) IS DISTINCT FROM old_value THEN
            RAISE EXCEPTION '% is final once set', TG_ARGV[i] USING ERRCODE = 'check_violation';
        END IF;
    END LOOP;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.set_once() FROM PUBLIC;

-- ---------------------------------------------------------------------------
-- users: global, not per organization; no role column (04 §8.0.2).
-- ---------------------------------------------------------------------------

CREATE TABLE shared.users (
    id           uuid PRIMARY KEY,
    display_name text CHECK (length(display_name) BETWEEN 1 AND 100),
    status       text NOT NULL CHECK (status IN ('active', 'held', 'closed')),
    created_at   timestamptz NOT NULL,
    version      bigint NOT NULL CHECK (version > 0)
);

CREATE FUNCTION shared.users_closed_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status = 'closed' AND NEW.status <> 'closed' THEN
        RAISE EXCEPTION 'a closed user stays closed' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.users_closed_is_final() FROM PUBLIC;

CREATE TRIGGER closed_is_final BEFORE UPDATE OF status ON shared.users
    FOR EACH ROW EXECUTE FUNCTION shared.users_closed_is_final();

-- ---------------------------------------------------------------------------
-- user_identifiers: phone numbers (PII). A verified number belongs to one user.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.user_identifiers (
    user_id     uuid NOT NULL REFERENCES shared.users (id),
    kind        text NOT NULL CHECK (kind = 'phone'),
    value_e164  text NOT NULL CHECK (value_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    verified_at timestamptz,
    created_at  timestamptz NOT NULL,
    PRIMARY KEY (user_id, kind, value_e164)
);

CREATE UNIQUE INDEX user_identifiers_verified_once
    ON shared.user_identifiers (kind, value_e164) WHERE verified_at IS NOT NULL;

CREATE TRIGGER verified_at_is_final BEFORE UPDATE ON shared.user_identifiers
    FOR EACH ROW EXECUTE FUNCTION shared.set_once('verified_at');

-- ---------------------------------------------------------------------------
-- user_credentials: public keys only. No PIN until ADR-018 (04 §8.0.3).
-- ---------------------------------------------------------------------------

CREATE TABLE shared.user_credentials (
    id         uuid PRIMARY KEY,
    user_id    uuid NOT NULL REFERENCES shared.users (id),
    kind       text NOT NULL CHECK (kind IN ('device_key', 'passkey')),
    public_key bytea NOT NULL,
    created_at timestamptz NOT NULL,
    revoked_at timestamptz
);

CREATE INDEX user_credentials_user ON shared.user_credentials (user_id);

CREATE TRIGGER revoked_at_is_final BEFORE UPDATE ON shared.user_credentials
    FOR EACH ROW EXECUTE FUNCTION shared.set_once('revoked_at');

-- ---------------------------------------------------------------------------
-- user_sessions (05 §4): an opaque access token and a rotating refresh token,
-- both stored as hashes. A refresh makes a new row in the same family and
-- sets rotated_at on the old one; presenting a rotated refresh token is reuse,
-- and the server revokes the family. organization_id is set when a session is
-- issued (null until select_organization) and never updated (R-01).
-- ---------------------------------------------------------------------------

CREATE TABLE shared.user_sessions (
    id                   uuid PRIMARY KEY,
    user_id              uuid NOT NULL REFERENCES shared.users (id),
    device_credential_id uuid NOT NULL REFERENCES shared.user_credentials (id),
    organization_id      uuid,
    access_token_hash    bytea NOT NULL UNIQUE,
    access_expires_at    timestamptz NOT NULL,
    refresh_token_hash   bytea NOT NULL UNIQUE,
    family_id            uuid NOT NULL,
    expires_at           timestamptz NOT NULL,
    created_at           timestamptz NOT NULL,
    rotated_at           timestamptz,
    revoked_at           timestamptz,
    CHECK (access_expires_at <= expires_at)
);

CREATE INDEX user_sessions_family ON shared.user_sessions (family_id);
CREATE INDEX user_sessions_user ON shared.user_sessions (user_id);

CREATE TRIGGER rotation_and_revocation_are_final BEFORE UPDATE ON shared.user_sessions
    FOR EACH ROW EXECUTE FUNCTION shared.set_once('rotated_at', 'revoked_at');

-- ---------------------------------------------------------------------------
-- otp_challenges (05 §4): single use, at most ten minutes, five attempts.
-- No runtime role has any grant on it; issue_otp and verify_otp are the only
-- way in.
-- ---------------------------------------------------------------------------

CREATE TABLE shared.otp_challenges (
    id              uuid PRIMARY KEY,
    identifier_hash bytea NOT NULL,
    purpose         text NOT NULL CHECK (purpose = 'sign_in'),
    code_hash       bytea NOT NULL,
    attempts        integer NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 5),
    created_at      timestamptz NOT NULL,
    expires_at      timestamptz NOT NULL,
    consumed_at     timestamptz,
    CHECK (expires_at > created_at AND expires_at <= created_at + interval '10 minutes')
);

CREATE TRIGGER consumed_at_is_final BEFORE UPDATE ON shared.otp_challenges
    FOR EACH ROW EXECUTE FUNCTION shared.set_once('consumed_at');

-- ---------------------------------------------------------------------------
-- Row-level security: own user only for shared_producer; read-only lookups
-- for shared_auth, which only its definer functions use.
-- ---------------------------------------------------------------------------

ALTER TABLE shared.users ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.users FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.user_identifiers ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.user_identifiers FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.user_credentials ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.user_credentials FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.user_sessions ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.user_sessions FORCE ROW LEVEL SECURITY;
ALTER TABLE shared.otp_challenges ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.otp_challenges FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON shared.users TO shared_producer;
GRANT UPDATE (display_name, status, version) ON shared.users TO shared_producer;
CREATE POLICY own_user ON shared.users TO shared_producer
    USING (id = current_setting('app.user_id', true)::uuid)
    WITH CHECK (id = current_setting('app.user_id', true)::uuid);

GRANT SELECT, INSERT ON shared.user_identifiers TO shared_producer;
GRANT UPDATE (verified_at) ON shared.user_identifiers TO shared_producer;
CREATE POLICY own_user ON shared.user_identifiers TO shared_producer
    USING (user_id = current_setting('app.user_id', true)::uuid)
    WITH CHECK (user_id = current_setting('app.user_id', true)::uuid);

GRANT SELECT, INSERT ON shared.user_credentials TO shared_producer;
GRANT UPDATE (revoked_at) ON shared.user_credentials TO shared_producer;
CREATE POLICY own_user ON shared.user_credentials TO shared_producer
    USING (user_id = current_setting('app.user_id', true)::uuid)
    WITH CHECK (user_id = current_setting('app.user_id', true)::uuid);

GRANT SELECT, INSERT ON shared.user_sessions TO shared_producer;
GRANT UPDATE (rotated_at, revoked_at) ON shared.user_sessions TO shared_producer;
CREATE POLICY own_user ON shared.user_sessions TO shared_producer
    USING (user_id = current_setting('app.user_id', true)::uuid)
    WITH CHECK (user_id = current_setting('app.user_id', true)::uuid);

GRANT CREATE ON SCHEMA shared TO shared_auth;
GRANT SELECT ON shared.users, shared.user_identifiers, shared.user_sessions TO shared_auth;
GRANT SELECT, INSERT ON shared.otp_challenges TO shared_auth;
GRANT UPDATE (attempts, consumed_at) ON shared.otp_challenges TO shared_auth;
CREATE POLICY auth_lookup ON shared.users FOR SELECT TO shared_auth USING (true);
CREATE POLICY auth_lookup ON shared.user_identifiers FOR SELECT TO shared_auth USING (true);
CREATE POLICY auth_lookup ON shared.user_sessions FOR SELECT TO shared_auth USING (true);
CREATE POLICY auth_challenges ON shared.otp_challenges TO shared_auth USING (true) WITH CHECK (true);

-- ---------------------------------------------------------------------------
-- shared_auth functions (ADR-017 A2). SECURITY DEFINER, owned by shared_auth,
-- search_path fixed, every name schema-qualified. EXECUTE for shared_producer
-- only: the API calls them after SET ROLE shared_producer, so the login role
-- alone still reaches no schema.
-- ---------------------------------------------------------------------------

CREATE FUNCTION shared.issue_otp(
    p_id uuid, p_identifier_hash bytea, p_purpose text, p_code_hash bytea, p_valid_for interval)
    RETURNS uuid
    LANGUAGE sql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    INSERT INTO shared.otp_challenges (id, identifier_hash, purpose, code_hash, created_at, expires_at)
    VALUES (p_id, p_identifier_hash, p_purpose, p_code_hash,
            pg_catalog.clock_timestamp(), pg_catalog.clock_timestamp() + p_valid_for)
    RETURNING id;
$function$;

-- 'verified', 'invalid', 'locked', 'expired' or 'used'. A failed attempt is
-- counted even though the request fails: the caller commits it.
CREATE FUNCTION shared.verify_otp(p_id uuid, p_identifier_hash bytea, p_code_hash bytea)
    RETURNS text
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    challenge shared.otp_challenges%ROWTYPE;
    t_eval timestamptz;
BEGIN
    SELECT * INTO challenge FROM shared.otp_challenges
        WHERE id = p_id AND identifier_hash = p_identifier_hash
        FOR UPDATE;
    t_eval := pg_catalog.clock_timestamp();
    IF NOT FOUND THEN
        RETURN 'invalid';
    ELSIF challenge.consumed_at IS NOT NULL THEN
        RETURN 'used';
    ELSIF challenge.expires_at <= t_eval THEN
        RETURN 'expired';
    ELSIF challenge.attempts >= 5 THEN
        RETURN 'locked';
    ELSIF challenge.code_hash = p_code_hash THEN
        UPDATE shared.otp_challenges SET consumed_at = t_eval WHERE id = p_id;
        RETURN 'verified';
    END IF;
    UPDATE shared.otp_challenges SET attempts = attempts + 1 WHERE id = p_id;
    RETURN CASE WHEN challenge.attempts + 1 >= 5 THEN 'locked' ELSE 'invalid' END;
END
$function$;

CREATE FUNCTION shared.user_by_phone(p_value_e164 text)
    RETURNS TABLE (user_id uuid, status text)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT u.id, u.status
    FROM shared.user_identifiers i JOIN shared.users u ON u.id = i.user_id
    WHERE i.kind = 'phone' AND i.value_e164 = p_value_e164 AND i.verified_at IS NOT NULL;
$function$;

-- A live session only: not rotated, not revoked, access token unexpired.
CREATE FUNCTION shared.session_by_access_token(p_hash bytea)
    RETURNS TABLE (session_id uuid, user_id uuid, organization_id uuid, user_status text)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT s.id, s.user_id, s.organization_id, u.status
    FROM shared.user_sessions s JOIN shared.users u ON u.id = s.user_id
    WHERE s.access_token_hash = p_hash
      AND s.rotated_at IS NULL AND s.revoked_at IS NULL
      AND s.access_expires_at > pg_catalog.clock_timestamp();
$function$;

-- Rotated and revoked sessions too, so the server can detect reuse.
CREATE FUNCTION shared.session_by_refresh_token(p_hash bytea)
    RETURNS TABLE (session_id uuid, user_id uuid, family_id uuid, organization_id uuid,
                   expires_at timestamptz, rotated_at timestamptz, revoked_at timestamptz)
    LANGUAGE sql
    STABLE
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
    SELECT s.id, s.user_id, s.family_id, s.organization_id, s.expires_at, s.rotated_at, s.revoked_at
    FROM shared.user_sessions s
    WHERE s.refresh_token_hash = p_hash;
$function$;

REVOKE ALL ON FUNCTION shared.issue_otp(uuid, bytea, text, bytea, interval) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.verify_otp(uuid, bytea, bytea) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.user_by_phone(text) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.session_by_access_token(bytea) FROM PUBLIC;
REVOKE ALL ON FUNCTION shared.session_by_refresh_token(bytea) FROM PUBLIC;

GRANT EXECUTE ON FUNCTION shared.issue_otp(uuid, bytea, text, bytea, interval) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.verify_otp(uuid, bytea, bytea) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.user_by_phone(text) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.session_by_access_token(bytea) TO shared_producer;
GRANT EXECUTE ON FUNCTION shared.session_by_refresh_token(bytea) TO shared_producer;

ALTER FUNCTION shared.issue_otp(uuid, bytea, text, bytea, interval) OWNER TO shared_auth;
ALTER FUNCTION shared.verify_otp(uuid, bytea, bytea) OWNER TO shared_auth;
ALTER FUNCTION shared.user_by_phone(text) OWNER TO shared_auth;
ALTER FUNCTION shared.session_by_access_token(bytea) OWNER TO shared_auth;
ALTER FUNCTION shared.session_by_refresh_token(bytea) OWNER TO shared_auth;
