-- shared's cashier sessions can be revoked by an Owner or Manager, or end
-- because the cashier's membership changed (04 §8.0.3; decided by Mwapsam
-- 19 Dec 2026). Two new ended reasons for the `revoked` state:
--   revoked             an Owner or Manager ended it (`revoke_cashier_session`)
--   membership_changed  the member was suspended or removed, or their role no
--                       longer operates tills (shared's consumer of
--                       organization's membership events)
-- The grants already let shared's producer end a session in its
-- organization. shared's consumer is a system command, keyed by the event in
-- the organization with no user, so shared.command_keys takes a NULL user
-- for an organization's key (a key with neither stays refused). Tested by
-- crates/infra/db/tests/pos_session_tables.rs,
-- crates/infra/db/tests/command_keys.rs and
-- crates/domains/shared/tests/cashier_sessions.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The two checks from 20261218000007 that list the reasons, by the names
-- PostgreSQL gave them there.
ALTER TABLE shared.cashier_sessions
    DROP CONSTRAINT cashier_sessions_ended_reason_check,
    DROP CONSTRAINT cashier_sessions_check6;

ALTER TABLE shared.cashier_sessions
    ADD CONSTRAINT cashier_sessions_ended_reason_check CHECK (ended_reason IN (
        'signed_out', 'replaced', 'idle', 'max_age', 'device_revoked', 'revoked',
        'membership_changed')),
    ADD CONSTRAINT cashier_sessions_revoked_reason CHECK (
        state <> 'revoked' OR ended_reason IN ('device_revoked', 'revoked', 'membership_changed'));

-- System commands (no user) keep organization-scoped keys.
ALTER TABLE shared.command_keys
    ALTER COLUMN user_id DROP NOT NULL,
    ADD CONSTRAINT command_keys_user_or_organization CHECK (
        user_id IS NOT NULL OR organization_id IS NOT NULL);
