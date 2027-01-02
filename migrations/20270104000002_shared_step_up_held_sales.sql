-- Deciding a held offline sale on one's own phone takes an action-bound
-- step-up (slice 2f; ADR-018): the commands that accept, reject or resolve one
-- join those a step-up can be for. Nothing else about
-- `shared.step_up_results` changes.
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
                          'change_member_status', 'accept_held_sale', 'reject_held_sale',
                          'resolve_held_sale', 'accept_held_ticket_sale',
                          'reject_held_ticket_sale'));

-- Retail's commands take a step-up for the first time. The function is
-- shared_auth's, and consumes only the context user's own.
SET ROLE shared_auth;
GRANT EXECUTE ON FUNCTION shared.consume_step_up(uuid, text, uuid, uuid) TO retail_producer;
SET ROLE scanpay_owner;
