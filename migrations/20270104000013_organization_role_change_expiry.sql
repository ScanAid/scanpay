-- A role-change request stays open for seven days (TEAM-05; task 32 of the
-- project manager's list, 2 Jan 2027). One that nobody decided in that time
-- can no longer be approved, and ends `expired` when a new request for the
-- same member or phone replaces it, as a pending invitation does. An expired
-- request names no approval and no lapse reason.
--
-- Only the status check and the ending trigger change. The trigger refuses
-- `expired` before the seven days are over, whatever the application asks.
-- Rows already pending count from when they were made.
--
-- Tested by crates/infra/db/tests/organization_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE organization.role_change_requests
    DROP CONSTRAINT role_change_requests_status_check,
    ADD CONSTRAINT role_change_requests_status_check
        CHECK (status IN ('pending', 'applied', 'rejected', 'withdrawn', 'lapsed', 'expired'));

-- As 20261219000009 made it, with the seven days added.
CREATE OR REPLACE FUNCTION organization.role_change_requests_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'role change request % has ended', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'pending' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a role change request ends once, moving its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'expired' AND OLD.created_at > clock_timestamp() - interval '7 days' THEN
        RAISE EXCEPTION 'a role change request stays open for seven days'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.organization_id, NEW.kind, NEW.membership_id, NEW.from_role_code,
        NEW.phone_e164, NEW.to_role_code, NEW.requested_by_user_id, NEW.created_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.kind, OLD.membership_id, OLD.from_role_code,
        OLD.phone_e164, OLD.to_role_code, OLD.requested_by_user_id, OLD.created_at)
    THEN
        RAISE EXCEPTION 'only a role change request''s ending changes'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
