-- TEAM-05 (decided by Mwapsam 25 Dec 2026): suspending or removing an Owner,
-- and an Owner removing themselves, take an action-bound step-up like
-- changing an Owner's role. `change_member_status` joins the commands a
-- step-up can be for; nothing else about `shared.step_up_results` changes.
-- Tested by crates/infra/db/tests/step_up_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE shared.step_up_results DROP CONSTRAINT step_up_results_action_check;
ALTER TABLE shared.step_up_results
    ADD CONSTRAINT step_up_results_action_check
        CHECK (action IN ('change_member_role', 'invite_member', 'decide_approval',
                          'change_member_status'));
