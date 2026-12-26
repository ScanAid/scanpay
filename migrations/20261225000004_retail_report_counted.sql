-- retail.report_counted (POS-17; Mwapsam, 25 Dec 2026): a mark for each sale,
-- return or refund that is in the report totals. The worker's consumer and the
-- Owner's rebuild both write it, so a sale a rebuild has counted is never
-- counted again when its event arrives late, and the other way round. A mark
-- is only ever added: no UPDATE and no DELETE, and a rebuild marks what it
-- counts without removing any.
-- No backfill: items counted before this migration were counted by events, and
-- an event is still delivered once (its command key); the first rebuild marks
-- them all.
-- DEPLOY ORDER: a worker built before this migration neither takes the lock nor
-- reads the marks, so it must not still be running when a rebuild runs: stop
-- every worker, migrate, start the new workers, then the API
-- (docs/runbooks/deploy-order.md).
-- Tested by crates/infra/db/tests/report_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.report_counted (
    organization_id uuid NOT NULL,
    kind            text NOT NULL CHECK (kind IN ('sale', 'return', 'refund')),
    item_id         uuid NOT NULL,
    counted_at      timestamptz NOT NULL,
    PRIMARY KEY (organization_id, kind, item_id)
);

ALTER TABLE retail.report_counted ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.report_counted FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.report_counted TO retail_producer;

CREATE POLICY own_organization ON retail.report_counted TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
