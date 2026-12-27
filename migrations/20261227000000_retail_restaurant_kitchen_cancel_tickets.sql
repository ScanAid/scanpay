-- Restaurant cancel tickets (04 §8.4; V5, decided by Mwapsam 27 Dec 2026):
-- cancelling an order the kitchen has seen sends one last ticket, marked
-- `cancel` with the order's cancel reason, that removes every line the
-- kitchen has, against what it had. An order the kitchen never saw gets
-- none.
--   * A ticket is now a `send` (as before; the default, so a ticket written
--     without a kind, as before this migration, is a send) or a `cancel`.
--   * A send is never for a cancelled order; a cancel only for one, at most
--     once an order, with a reason, continuing the order's numbering and the
--     branch's feed like any ticket.
--   * Each line of a cancel ticket is `removed`, at the line's latest record
--     (which may be one the kitchen never had: a change made after the last
--     send), against the quantity the kitchen last had, and only for a line
--     the kitchen has. At commit the ticket has a line and leaves nothing in
--     the kitchen.
-- Tested by crates/infra/db/tests/restaurant_kitchen_ticket_tables.rs and
-- crates/domains/retail/tests/restaurant_kitchen_tickets.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE retail.restaurant_kitchen_tickets
    ADD COLUMN kind text NOT NULL DEFAULT 'send' CHECK (kind IN ('send', 'cancel')),
    ADD COLUMN cancel_reason text
        CHECK (cancel_reason IS NULL
               OR (char_length(cancel_reason) BETWEEN 1 AND 200
                   AND cancel_reason = btrim(cancel_reason))),
    ADD CONSTRAINT restaurant_kitchen_tickets_cancel_has_reason
        CHECK ((kind = 'cancel') = (cancel_reason IS NOT NULL));

-- An order is cancelled to the kitchen once.
CREATE UNIQUE INDEX restaurant_kitchen_tickets_one_cancel
    ON retail.restaurant_kitchen_tickets (organization_id, order_id)
    WHERE kind = 'cancel';

-- A ticket continues its order's numbering and its branch's feed, in its
-- order's branch; a send never for a cancelled order, a cancel only for one.
CREATE OR REPLACE FUNCTION retail.restaurant_kitchen_tickets_continue() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    order_status text;
    order_branch uuid;
    order_session uuid;
BEGIN
    SELECT o.status, s.branch_ref, s.id INTO order_status, order_branch, order_session
      FROM retail.restaurant_orders o
      JOIN retail.till_sessions s
        ON s.organization_id = o.organization_id AND s.id = o.till_session_id
     WHERE o.organization_id = NEW.organization_id AND o.id = NEW.order_id;
    IF order_status IS NULL OR (NEW.kind = 'send' AND order_status = 'cancelled') THEN
        RAISE EXCEPTION 'a cancelled order is never sent'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.kind = 'cancel' AND order_status <> 'cancelled' THEN
        RAISE EXCEPTION 'a cancel ticket is for a cancelled order'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.branch_ref <> order_branch OR NEW.till_session_ref <> order_session THEN
        RAISE EXCEPTION 'a ticket is in its order''s branch and session'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.ticket_no <> (SELECT coalesce(max(t.ticket_no), 0) + 1
                           FROM retail.restaurant_kitchen_tickets t
                          WHERE t.organization_id = NEW.organization_id
                            AND t.order_id = NEW.order_id) THEN
        RAISE EXCEPTION 'a ticket continues its order''s numbering'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.feed_no <> (SELECT coalesce(max(t.feed_no), 0) + 1
                         FROM retail.restaurant_kitchen_tickets t
                        WHERE t.organization_id = NEW.organization_id
                          AND t.branch_ref = NEW.branch_ref) THEN
        RAISE EXCEPTION 'a ticket continues its branch''s feed'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;

-- A ticket line reports its line's latest record against what the kitchen
-- last had: on a send, as before; on a cancel, removed, for a line the
-- kitchen has, against the quantity it had.
CREATE OR REPLACE FUNCTION retail.restaurant_kitchen_ticket_lines_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    record      retail.restaurant_order_lines%ROWTYPE;
    latest      integer;
    last        retail.restaurant_kitchen_ticket_lines%ROWTYPE;
    ticket_kind text;
BEGIN
    SELECT t.kind INTO ticket_kind FROM retail.restaurant_kitchen_tickets t
     WHERE t.organization_id = NEW.organization_id AND t.id = NEW.ticket_id;
    SELECT * INTO record FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.seq = NEW.seq;
    SELECT max(l.seq) INTO latest FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.order_id = NEW.order_id
       AND l.line_no = NEW.line_no;
    IF record.seq IS NULL OR record.line_no <> NEW.line_no OR record.seq <> latest THEN
        RAISE EXCEPTION 'a ticket line reports its line''s latest record'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT * INTO last FROM retail.restaurant_kitchen_ticket_lines k
     WHERE k.organization_id = NEW.organization_id AND k.order_id = NEW.order_id
       AND k.line_no = NEW.line_no AND k.ticket_id <> NEW.ticket_id
     ORDER BY k.seq DESC LIMIT 1;
    IF ticket_kind = 'cancel' THEN
        IF last.seq IS NULL OR last.change = 'removed' THEN
            RAISE EXCEPTION 'a cancel ticket removes only what the kitchen has'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF NEW.change <> 'removed' OR NEW.quantity IS NOT NULL
           OR NEW.previous_quantity IS DISTINCT FROM last.quantity OR NEW.seq < last.seq THEN
            RAISE EXCEPTION 'a cancel ticket reports a line removed, against what the kitchen had'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.quantity IS DISTINCT FROM record.quantity THEN
        RAISE EXCEPTION 'a ticket line has its record''s quantity'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF last.seq IS NULL THEN
        IF NEW.change <> 'new' OR record.action = 'remove' THEN
            RAISE EXCEPTION 'a line never sent is reported new, and only while live'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
    ELSE
        IF last.change = 'removed' OR NEW.seq <= last.seq THEN
            RAISE EXCEPTION 'a ticket line reports something the kitchen doesn''t have'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF NEW.change <> (CASE WHEN record.action = 'remove' THEN 'removed' ELSE 'changed' END)
           OR NEW.previous_quantity IS DISTINCT FROM last.quantity THEN
            RAISE EXCEPTION 'a sent line is reported changed or removed, against what the kitchen had'
                USING ERRCODE = 'integrity_constraint_violation';
        END IF;
    END IF;
    RETURN NEW;
END
$function$;

-- At commit a ticket has a line; a send leaves its order nothing unsent, and
-- a cancel leaves nothing in the kitchen.
CREATE OR REPLACE FUNCTION retail.restaurant_kitchen_ticket_is_whole() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_kitchen_ticket_lines k
                    WHERE k.organization_id = NEW.organization_id AND k.ticket_id = NEW.id) THEN
        RAISE EXCEPTION 'ticket %: a ticket has a line', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.kind = 'cancel' THEN
        IF EXISTS (
            SELECT 1
              FROM (SELECT DISTINCT ON (k.line_no) k.line_no, k.change
                      FROM retail.restaurant_kitchen_ticket_lines k
                     WHERE k.organization_id = NEW.organization_id
                       AND k.order_id = NEW.order_id AND k.ticket_id <> NEW.id
                     ORDER BY k.line_no, k.seq DESC) had
             WHERE had.change <> 'removed'
               AND NOT EXISTS (SELECT 1 FROM retail.restaurant_kitchen_ticket_lines c
                                WHERE c.organization_id = NEW.organization_id
                                  AND c.ticket_id = NEW.id AND c.line_no = had.line_no)) THEN
            RAISE EXCEPTION 'ticket %: a cancel ticket leaves nothing in the kitchen', NEW.id
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NULL;
    END IF;
    IF EXISTS (SELECT 1 FROM retail.restaurant_order_unsent_lines(NEW.organization_id, NEW.order_id)) THEN
        RAISE EXCEPTION 'ticket %: a ticket leaves nothing unsent', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
