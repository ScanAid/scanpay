-- shared.outbox_events.next_attempt_at (04 §8.0.6, CR-9; decided 18 Dec 2026,
-- Mwapsam): when the dispatcher may try a failed event again, so retries back
-- off instead of using up their attempts within seconds. NULL means due now,
-- which is how every new event starts.
--
-- Only shared_dispatcher may set it, like the other delivery columns
-- (ADR-017 A3). Producers insert through a column list that leaves it out, so
-- they can't. Tested by crates/infra/db/tests/shared_tables.rs and
-- crates/tx/tests/dispatch_tx.rs. Runs as scanpay_migrator, whose sessions act
-- as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE shared.outbox_events ADD COLUMN next_attempt_at timestamptz;

GRANT UPDATE (next_attempt_at) ON shared.outbox_events TO shared_dispatcher;

-- The dispatcher claims undelivered events in age order and checks each
-- aggregate's earlier versions, which may be dead-lettered.
DROP INDEX shared.outbox_events_pending;
CREATE INDEX outbox_events_undelivered ON shared.outbox_events (occurred_at)
    WHERE published_at IS NULL;
CREATE INDEX outbox_events_undelivered_by_aggregate
    ON shared.outbox_events (producer, aggregate_type, aggregate_id, aggregate_version)
    WHERE published_at IS NULL;
