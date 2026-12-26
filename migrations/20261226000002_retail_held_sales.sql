-- retail's review queue for offline sales (Phase 3; POS-22; V17, decided by
-- Mwapsam 25 Dec 2026).
--
-- A sale a device made offline that needs a person's decision is not
-- refused and not dropped: it is kept whole here, with why. It is older than
-- 72 hours (`too_old`), a unit price differs from the catalogue's now
-- (`price_changed`), a product is no longer sold (`product_inactive`), or
-- its till has no open session (`session_closed`). A held sale is not a
-- sale: it has no receipt, no cash movement, no stock change and no report
-- line. An Owner or Manager (`sync.review`), never the member who synced
-- it, accepts it (it then becomes a sale at the price the device charged,
-- flagged with its reasons) or rejects it with a reason (it stays a record
-- and never becomes a sale).
--
-- A held sale moves once, from `held` to `accepted` or `rejected`, which
-- also records who decided it and when; nothing else about it changes
-- (checked by the trigger below), and rows are never deleted: retail_producer
-- holds SELECT, INSERT and UPDATE on the four decision columns and the
-- version, nothing else. Row-level security is forced.
--
-- offline_sales gains `flags`: the reasons a sale was accepted from the
-- queue (empty for a sale accepted on arrival). The table stays insert-only.
-- No backfill: no sale was held before this. Tested by the retail crate's
-- tests/held_sales.rs and crates/infra/db/tests/retail_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

CREATE TABLE retail.held_sales (
    organization_id      uuid NOT NULL,
    sale_id              uuid NOT NULL,
    device_ref           uuid NOT NULL,
    till_id              uuid NOT NULL,
    synced_by_user_id    uuid NOT NULL,
    cashier_session_ref  uuid NOT NULL,
    provisional_ref      text NOT NULL CHECK (provisional_ref ~ '^P-[A-Z0-9]{1,8}-[0-9]{1,9}$'),
    made_at              timestamptz NOT NULL,
    held_at              timestamptz NOT NULL,
    reasons              text[] NOT NULL
        CHECK (cardinality(reasons) >= 1
               AND reasons <@ ARRAY['too_old', 'price_changed', 'product_inactive', 'session_closed']::text[]),
    currency             char(3) NOT NULL,
    lines                jsonb NOT NULL CHECK (jsonb_typeof(lines) = 'array' AND jsonb_array_length(lines) >= 1),
    payable_minor        bigint NOT NULL CHECK (payable_minor > 0),
    cash_received_minor  bigint NOT NULL CHECK (cash_received_minor >= 0),
    change_minor         bigint NOT NULL CHECK (change_minor >= 0),
    status               text NOT NULL DEFAULT 'held' CHECK (status IN ('held', 'accepted', 'rejected')),
    resolved_by_user_id  uuid,
    resolved_at          timestamptz,
    reject_reason        text CHECK (reject_reason IS NULL OR char_length(reject_reason) BETWEEN 1 AND 200),
    version              integer NOT NULL DEFAULT 1,
    PRIMARY KEY (organization_id, sale_id),
    UNIQUE (organization_id, device_ref, provisional_ref),
    CHECK ((status = 'held') = (resolved_by_user_id IS NULL AND resolved_at IS NULL)),
    CHECK ((status = 'rejected') = (reject_reason IS NOT NULL)),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id)
);

CREATE FUNCTION retail.held_sales_decided_once() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'held' THEN
        RAISE EXCEPTION 'a held sale is decided once' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'held' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a held sale moves to accepted or rejected, its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.organization_id, NEW.sale_id, NEW.device_ref, NEW.till_id, NEW.synced_by_user_id,
        NEW.cashier_session_ref, NEW.provisional_ref, NEW.made_at, NEW.held_at, NEW.reasons,
        NEW.currency, NEW.lines, NEW.payable_minor, NEW.cash_received_minor, NEW.change_minor)
       IS DISTINCT FROM
       (OLD.organization_id, OLD.sale_id, OLD.device_ref, OLD.till_id, OLD.synced_by_user_id,
        OLD.cashier_session_ref, OLD.provisional_ref, OLD.made_at, OLD.held_at, OLD.reasons,
        OLD.currency, OLD.lines, OLD.payable_minor, OLD.cash_received_minor, OLD.change_minor)
    THEN
        RAISE EXCEPTION 'only a held sale''s decision changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.held_sales_decided_once() FROM PUBLIC;

CREATE TRIGGER decided_once BEFORE UPDATE ON retail.held_sales
    FOR EACH ROW EXECUTE FUNCTION retail.held_sales_decided_once();

CREATE INDEX held_sales_newest ON retail.held_sales (organization_id, sale_id DESC);

ALTER TABLE retail.held_sales ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.held_sales FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.held_sales TO retail_producer;
GRANT UPDATE (status, resolved_by_user_id, resolved_at, reject_reason, version)
    ON retail.held_sales TO retail_producer;

CREATE POLICY own_organization ON retail.held_sales TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

ALTER TABLE retail.offline_sales
    ADD COLUMN flags text[] NOT NULL DEFAULT '{}'
    CHECK (flags <@ ARRAY['too_old', 'price_changed', 'product_inactive', 'session_closed']::text[]);
