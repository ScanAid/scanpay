-- Transit ticket refunds (04 §8.4; V2, decided by Mwapsam 27 Dec 2026:
-- cancelling a paid ticket before departure is an approved refund, like a
-- cash refund).
--   * A cashier at any till of the organization asks to cancel a `valid`
--     ticket while its trip is scheduled: a refund is `requested` for the
--     cash part of the ticket, at most its fare and, with the sale locked,
--     never past the cash its sale's tenders kept less the sale's other
--     refunds that weren't rejected. One refund a ticket, rejected ones
--     aside. While a refund is requested or authorized the ticket can't be
--     validated.
--   * workflow's approval decides it (never the requester; an organization
--     with one active member decides its own, audited): `authorized` or
--     `rejected`.
--   * The opener of an open till session executes an authorized refund while
--     the trip is still scheduled: a `refund_out` movement of its amount,
--     the refund `executed` and the ticket `cancelled`, in one transaction;
--     its seat is free.
-- This extends Transit's own tickets with `cancelled`; it does not change
-- Retail's or Restaurant's lifecycle (04 §8.4).
-- Tested by crates/infra/db/tests/transit_ticket_refund_tables.rs and
-- crates/domains/retail/tests/transit_ticket_refunds.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Refunds.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.transit_ticket_refunds (
    id                   uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    organization_id      uuid NOT NULL,
    ticket_id            uuid NOT NULL,
    sale_id              uuid NOT NULL,
    currency             char(3) NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    amount_minor         bigint NOT NULL CHECK (amount_minor > 0),
    requested_by_user_id uuid NOT NULL,
    device_ref           uuid NOT NULL,
    cashier_session_ref  uuid NOT NULL,
    state                text NOT NULL
                             CHECK (state IN ('requested', 'authorized', 'rejected', 'executed')),
    requested_at         timestamptz NOT NULL,
    approval_ref         uuid,
    decided_at           timestamptz,
    executed_by_user_id  uuid,
    executed_at          timestamptz,
    till_session_id      uuid,
    version              integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, ticket_id)
        REFERENCES retail.transit_tickets (organization_id, id),
    FOREIGN KEY (organization_id, sale_id)
        REFERENCES retail.transit_ticket_sales (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    CHECK ((state = 'requested') = (approval_ref IS NULL)),
    CHECK ((approval_ref IS NULL) = (decided_at IS NULL)),
    CHECK ((state = 'executed') = (executed_at IS NOT NULL)),
    CHECK ((executed_at IS NULL) = (executed_by_user_id IS NULL)),
    CHECK ((executed_at IS NULL) = (till_session_id IS NULL))
);

-- One refund a ticket, rejected ones aside.
CREATE UNIQUE INDEX transit_ticket_refunds_one_per_ticket
    ON retail.transit_ticket_refunds (organization_id, ticket_id) WHERE state <> 'rejected';
CREATE INDEX transit_ticket_refunds_by_sale
    ON retail.transit_ticket_refunds (organization_id, sale_id);

ALTER TABLE retail.transit_ticket_refunds ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.transit_ticket_refunds FORCE ROW LEVEL SECURITY;

-- A refund is requested, decided, then executed: never deleted, and its
-- ticket and amount never change.
GRANT SELECT, INSERT ON retail.transit_ticket_refunds TO retail_producer;
GRANT UPDATE (state, approval_ref, decided_at, executed_by_user_id, executed_at, till_session_id,
              version)
    ON retail.transit_ticket_refunds TO retail_producer;

CREATE POLICY own_organization ON retail.transit_ticket_refunds TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A refund is requested for a valid ticket of its sale, in the ticket's
-- currency, while its trip is scheduled, for at most the ticket's fare and,
-- with the sale locked, within the cash the sale's tenders kept less its
-- other refunds that weren't rejected.
CREATE FUNCTION retail.transit_ticket_refunds_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    ticket_sale     uuid;
    ticket_status   text;
    ticket_currency text;
    ticket_amount   bigint;
    trip_status     text;
    kept            numeric;
    taken           numeric;
BEGIN
    IF NEW.state <> 'requested' OR NEW.version <> 1 THEN
        RAISE EXCEPTION 'a refund starts requested, at version 1' USING ERRCODE = 'check_violation';
    END IF;
    PERFORM 1 FROM retail.transit_ticket_sales s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sale_id
       FOR UPDATE;
    SELECT k.sale_id, k.status, k.currency, k.amount_minor, t.status
      INTO ticket_sale, ticket_status, ticket_currency, ticket_amount, trip_status
      FROM retail.transit_tickets k
      JOIN retail.transit_trips t
        ON t.organization_id = k.organization_id AND t.id = k.trip_id
     WHERE k.organization_id = NEW.organization_id AND k.id = NEW.ticket_id;
    IF ticket_sale IS DISTINCT FROM NEW.sale_id OR ticket_status IS DISTINCT FROM 'valid'
       OR trip_status IS DISTINCT FROM 'scheduled' THEN
        RAISE EXCEPTION 'a refund is for a valid ticket of its sale, before its trip departs'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.currency <> ticket_currency OR NEW.amount_minor > ticket_amount THEN
        RAISE EXCEPTION 'a refund is in its ticket''s currency and at most its fare'
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT coalesce(sum(d.amount_minor), 0) INTO kept
      FROM retail.transit_ticket_tenders d
     WHERE d.organization_id = NEW.organization_id AND d.sale_id = NEW.sale_id
       AND d.origin = 'cash';
    SELECT coalesce(sum(r.amount_minor), 0) INTO taken
      FROM retail.transit_ticket_refunds r
     WHERE r.organization_id = NEW.organization_id AND r.sale_id = NEW.sale_id
       AND r.state <> 'rejected';
    IF taken + NEW.amount_minor > kept THEN
        RAISE EXCEPTION 'ticket sale %: refunds stay within the cash its tenders kept', NEW.sale_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_refunds_fit() FROM PUBLIC;

CREATE TRIGGER fit BEFORE INSERT ON retail.transit_ticket_refunds
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_refunds_fit();

-- A refund moves from requested to authorized or rejected, and from
-- authorized to executed; rejected and executed are final.
CREATE FUNCTION retail.transit_ticket_refunds_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT ((OLD.state = 'requested' AND NEW.state IN ('authorized', 'rejected'))
            OR (OLD.state = 'authorized' AND NEW.state = 'executed')) THEN
        RAISE EXCEPTION 'a refund cannot move from % to %', OLD.state, NEW.state
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a refund change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_refunds_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON retail.transit_ticket_refunds
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_refunds_transition();

-- At commit, a ticket is cancelled exactly when its refund is executed.
CREATE FUNCTION retail.transit_ticket_refunds_cancel_their_ticket() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    ticket uuid;
BEGIN
    IF TG_TABLE_NAME = 'transit_tickets' THEN
        ticket := NEW.id;
    ELSE
        ticket := NEW.ticket_id;
    END IF;
    IF (SELECT k.status = 'cancelled' FROM retail.transit_tickets k
         WHERE k.organization_id = NEW.organization_id AND k.id = ticket)
       IS DISTINCT FROM
       EXISTS (SELECT 1 FROM retail.transit_ticket_refunds r
                WHERE r.organization_id = NEW.organization_id AND r.ticket_id = ticket
                  AND r.state = 'executed') THEN
        RAISE EXCEPTION 'ticket %: cancelled exactly when its refund is executed', ticket
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.transit_ticket_refunds_cancel_their_ticket() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER cancel_their_ticket AFTER UPDATE ON retail.transit_ticket_refunds
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_refunds_cancel_their_ticket();
CREATE CONSTRAINT TRIGGER cancelled_by_refund AFTER UPDATE ON retail.transit_tickets
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.transit_ticket_refunds_cancel_their_ticket();

-- ---------------------------------------------------------------------------
-- Tickets: a valid ticket can be cancelled (its seat is free), and isn't
-- validated while a refund of it is requested or authorized.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.transit_tickets DROP CONSTRAINT transit_tickets_status_check;
ALTER TABLE retail.transit_tickets
    ADD CONSTRAINT transit_tickets_status_check
        CHECK (status IN ('pending', 'valid', 'validated', 'voided', 'cancelled'));

-- As 20261227000005's, with valid to cancelled while the trip is scheduled
-- and no validation while a refund is open.
CREATE OR REPLACE FUNCTION retail.transit_tickets_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    trip_status text;
BEGIN
    IF NOT ((OLD.status = 'pending' AND NEW.status IN ('valid', 'voided'))
            OR (OLD.status = 'valid' AND NEW.status IN ('validated', 'cancelled'))) THEN
        RAISE EXCEPTION 'a ticket cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status IN ('valid', 'validated', 'cancelled') THEN
        SELECT t.status INTO trip_status
          FROM retail.transit_trips t
         WHERE t.organization_id = OLD.organization_id AND t.id = OLD.trip_id;
        IF trip_status IS DISTINCT FROM 'scheduled' THEN
            RAISE EXCEPTION 'ticket %: its trip is %', OLD.id, trip_status
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    IF NEW.status = 'validated' AND EXISTS (
        SELECT 1 FROM retail.transit_ticket_refunds r
         WHERE r.organization_id = OLD.organization_id AND r.ticket_id = OLD.id
           AND r.state IN ('requested', 'authorized')) THEN
        RAISE EXCEPTION 'ticket %: a refund of it is open', OLD.id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a ticket change moves its version by one' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- As 20261227000005's, with a paid sale's tickets also allowed cancelled.
CREATE OR REPLACE FUNCTION retail.transit_ticket_sales_tickets_follow() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM retail.transit_tickets k
                WHERE k.organization_id = NEW.organization_id AND k.sale_id = NEW.id
                  AND NOT CASE NEW.status
                              WHEN 'paid' THEN k.status IN ('valid', 'validated', 'cancelled')
                              WHEN 'voided' THEN k.status = 'voided'
                              ELSE k.status = 'pending'
                          END) THEN
        RAISE EXCEPTION 'ticket sale %: its tickets follow it (paid: valid; voided: voided)',
            NEW.id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
