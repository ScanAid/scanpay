-- OTP limits per phone (05 §4 Lockout; values Proposed 17 Dec 2026 by
-- Mwapsam): at most one code every 60 seconds and five in any hour for one
-- identifier. Only shared_auth's functions reach otp_challenges, so the limit
-- lives in the function that issues codes: request_otp replaces issue_otp,
-- which had none, and issue_otp is dropped so no unlimited path remains.
--
-- Concurrent requests for one phone are serialized by a transaction-scoped
-- advisory lock on its identifier hash, so two can't both pass the checks.
-- Per-address limits are the edge proxy's (decided 17 Dec 2026).
--
-- Tested by crates/infra/db/tests/auth_tables.rs. Runs as scanpay_migrator,
-- whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE INDEX otp_challenges_identifier_recent
    ON shared.otp_challenges (identifier_hash, created_at);

-- The functions belong to shared_auth (ADR-017 A2), which scanpay_owner
-- holds with SET only (bootstrap.sql).
SET ROLE shared_auth;

DROP FUNCTION shared.issue_otp(uuid, bytea, text, bytea, interval);

-- 'issued', 'cooldown' (a code for this identifier in the last 60 seconds) or
-- 'rate_limited' (five in the last hour). Purpose is sign_in, the only one.
CREATE FUNCTION shared.request_otp(
    p_id uuid, p_identifier_hash bytea, p_code_hash bytea, p_valid_for interval)
    RETURNS text
    LANGUAGE plpgsql
    SECURITY DEFINER
    SET search_path = pg_catalog
AS $function$
DECLARE
    t_eval timestamptz;
    last_hour integer;
    latest timestamptz;
BEGIN
    PERFORM pg_catalog.pg_advisory_xact_lock(
        pg_catalog.hashtextextended(pg_catalog.encode(p_identifier_hash, 'hex'), 0));
    t_eval := pg_catalog.clock_timestamp();
    SELECT count(*), max(created_at) INTO last_hour, latest
        FROM shared.otp_challenges
        WHERE identifier_hash = p_identifier_hash
          AND created_at > t_eval - interval '1 hour';
    IF latest > t_eval - interval '60 seconds' THEN
        RETURN 'cooldown';
    ELSIF last_hour >= 5 THEN
        RETURN 'rate_limited';
    END IF;
    INSERT INTO shared.otp_challenges (id, identifier_hash, purpose, code_hash, created_at, expires_at)
        VALUES (p_id, p_identifier_hash, 'sign_in', p_code_hash, t_eval, t_eval + p_valid_for);
    RETURN 'issued';
END
$function$;

REVOKE ALL ON FUNCTION shared.request_otp(uuid, bytea, bytea, interval) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION shared.request_otp(uuid, bytea, bytea, interval) TO shared_producer;

SET ROLE scanpay_owner;
