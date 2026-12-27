-- Restaurant kitchen tickets (04 §8.4; V5, decided by Mwapsam 26 Dec 2026;
-- the ticket rules chosen 27 Dec 2026): sending an order records what
-- changed since the last ticket, and the API records and lists tickets;
-- printing, screens and course timing stay with clients.
--   * A ticket (`restaurant_kitchen_tickets`) is numbered per order (1, 2, 3
--     ...) and fed per branch (`feed_no` 1, 2, 3 ... in the order the tickets
--     commit, so a kitchen reading the feed after its last number misses
--     none; writers take a transaction lock per branch). It is in its
--     order's branch, and a cancelled order takes none.
--   * A ticket line (`restaurant_kitchen_ticket_lines`) reports a line's
--     latest record against what the kitchen last had: `new` for a line
--     never sent, `changed` for a sent line whose quantity or modifiers
--     differ, `removed` for a sent line since removed (and never again).
--     A line removed before it was ever sent is not owed to the kitchen.
--   * At commit a ticket has a line and leaves no change unsent.
--   * A record that cuts a sent line (removes it, or lowers its quantity
--     below what was sent) carries a reason (`restaurant_order_lines.reason`);
--     who may cut is the command's check (`till.manage`).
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

-- A cut of a sent line says why. Every record so far predates tickets, so
-- none needs one.
ALTER TABLE retail.restaurant_order_lines
    ADD COLUMN reason text
        CHECK (reason IS NULL OR (char_length(reason) BETWEEN 1 AND 200 AND reason = btrim(reason)));

CREATE TABLE retail.restaurant_kitchen_tickets (
    organization_id     uuid NOT NULL,
    id                  uuid NOT NULL,
    order_id            uuid NOT NULL,
    ticket_no           integer NOT NULL CHECK (ticket_no > 0),
    branch_ref          uuid NOT NULL,
    feed_no             bigint NOT NULL CHECK (feed_no > 0),
    till_session_ref    uuid NOT NULL,
    sent_by_user_id     uuid NOT NULL,
    device_ref          uuid,
    cashier_session_ref uuid,
    sent_at             timestamptz NOT NULL,
    PRIMARY KEY (organization_id, id),
    UNIQUE (organization_id, id, order_id),
    UNIQUE (organization_id, order_id, ticket_no),
    UNIQUE (organization_id, branch_ref, feed_no),
    FOREIGN KEY (organization_id, order_id)
        REFERENCES retail.restaurant_orders (organization_id, id)
);

ALTER TABLE retail.restaurant_kitchen_tickets ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_kitchen_tickets FORCE ROW LEVEL SECURITY;

-- Tickets are only ever added.
GRANT SELECT, INSERT ON retail.restaurant_kitchen_tickets TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_kitchen_tickets TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE TABLE retail.restaurant_kitchen_ticket_lines (
    organization_id   uuid NOT NULL,
    ticket_id         uuid NOT NULL,
    order_id          uuid NOT NULL,
    line_no           smallint NOT NULL CHECK (line_no BETWEEN 1 AND 1000),
    change            text NOT NULL CHECK (change IN ('new', 'changed', 'removed')),
    seq               integer NOT NULL,
    quantity          integer CHECK (quantity IS NULL OR quantity BETWEEN 1 AND 9999),
    previous_quantity integer CHECK (previous_quantity IS NULL OR previous_quantity BETWEEN 1 AND 9999),
    PRIMARY KEY (organization_id, ticket_id, line_no),
    FOREIGN KEY (organization_id, ticket_id, order_id)
        REFERENCES retail.restaurant_kitchen_tickets (organization_id, id, order_id),
    FOREIGN KEY (organization_id, order_id, seq)
        REFERENCES retail.restaurant_order_lines (organization_id, order_id, seq),
    CHECK ((change = 'removed') = (quantity IS NULL)),
    CHECK ((change = 'new') = (previous_quantity IS NULL))
);

-- What the kitchen last had of each line.
CREATE INDEX restaurant_kitchen_ticket_lines_by_line
    ON retail.restaurant_kitchen_ticket_lines (organization_id, order_id, line_no, seq DESC);

ALTER TABLE retail.restaurant_kitchen_ticket_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_kitchen_ticket_lines FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON retail.restaurant_kitchen_ticket_lines TO retail_producer;

CREATE POLICY own_organization ON retail.restaurant_kitchen_ticket_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- A ticket continues its order's numbering and its branch's feed, in its
-- order's branch, and never for a cancelled order.
CREATE FUNCTION retail.restaurant_kitchen_tickets_continue() RETURNS trigger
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
    IF order_status IS NULL OR order_status = 'cancelled' THEN
        RAISE EXCEPTION 'a cancelled order is never sent'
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
REVOKE ALL ON FUNCTION retail.restaurant_kitchen_tickets_continue() FROM PUBLIC;

CREATE TRIGGER tickets_continue BEFORE INSERT ON retail.restaurant_kitchen_tickets
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_kitchen_tickets_continue();

-- A record's modifiers as a set, to compare what the kitchen had with now.
CREATE FUNCTION retail.restaurant_order_record_modifiers(organization uuid, order_ref uuid, record integer)
    RETURNS uuid[]
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    SELECT coalesce(array_agg(m.modifier_ref ORDER BY m.modifier_ref), '{}')
      FROM retail.restaurant_order_line_modifiers m
     WHERE m.organization_id = organization AND m.order_id = order_ref AND m.seq = record
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_record_modifiers(uuid, uuid, integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION retail.restaurant_order_record_modifiers(uuid, uuid, integer) TO retail_producer;

-- A ticket line reports its line's latest record against what the kitchen
-- last had.
CREATE FUNCTION retail.restaurant_kitchen_ticket_lines_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    record retail.restaurant_order_lines%ROWTYPE;
    latest integer;
    last   retail.restaurant_kitchen_ticket_lines%ROWTYPE;
BEGIN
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
    IF NEW.quantity IS DISTINCT FROM record.quantity THEN
        RAISE EXCEPTION 'a ticket line has its record''s quantity'
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT * INTO last FROM retail.restaurant_kitchen_ticket_lines k
     WHERE k.organization_id = NEW.organization_id AND k.order_id = NEW.order_id
       AND k.line_no = NEW.line_no
     ORDER BY k.seq DESC LIMIT 1;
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
REVOKE ALL ON FUNCTION retail.restaurant_kitchen_ticket_lines_fit() FROM PUBLIC;

CREATE TRIGGER ticket_line_fits BEFORE INSERT ON retail.restaurant_kitchen_ticket_lines
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_kitchen_ticket_lines_fit();

-- The lines of an order the kitchen doesn't have as they stand: never sent
-- and live, or sent and since removed, or sent with another quantity or
-- other modifiers.
CREATE FUNCTION retail.restaurant_order_unsent_lines(organization uuid, order_ref uuid)
    RETURNS TABLE (line_no smallint)
    LANGUAGE sql STABLE
    SET search_path = pg_catalog
AS $function$
    WITH now AS (
        SELECT DISTINCT ON (l.line_no) l.line_no, l.seq, l.action, l.quantity
          FROM retail.restaurant_order_lines l
         WHERE l.organization_id = organization AND l.order_id = order_ref
         ORDER BY l.line_no, l.seq DESC
    ), sent AS (
        SELECT DISTINCT ON (k.line_no) k.line_no, k.seq, k.change, k.quantity
          FROM retail.restaurant_kitchen_ticket_lines k
         WHERE k.organization_id = organization AND k.order_id = order_ref
         ORDER BY k.line_no, k.seq DESC
    )
    SELECT n.line_no
      FROM now n LEFT JOIN sent s ON s.line_no = n.line_no
     WHERE CASE
             WHEN s.line_no IS NULL THEN n.action <> 'remove'
             WHEN s.change = 'removed' THEN false
             WHEN n.action = 'remove' THEN true
             ELSE n.quantity <> s.quantity
                  OR retail.restaurant_order_record_modifiers(organization, order_ref, n.seq)
                     <> retail.restaurant_order_record_modifiers(organization, order_ref, s.seq)
           END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_unsent_lines(uuid, uuid) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION retail.restaurant_order_unsent_lines(uuid, uuid) TO retail_producer;

-- At commit, a ticket has a line and its order has nothing unsent.
CREATE FUNCTION retail.restaurant_kitchen_ticket_is_whole() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_kitchen_ticket_lines k
                    WHERE k.organization_id = NEW.organization_id AND k.ticket_id = NEW.id) THEN
        RAISE EXCEPTION 'ticket %: a ticket has a line', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM retail.restaurant_order_unsent_lines(NEW.organization_id, NEW.order_id)) THEN
        RAISE EXCEPTION 'ticket %: a ticket leaves nothing unsent', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_kitchen_ticket_is_whole() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER ticket_is_whole
    AFTER INSERT ON retail.restaurant_kitchen_tickets
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_kitchen_ticket_is_whole();

-- A record that cuts a sent line below what the kitchen has carries a
-- reason.
CREATE FUNCTION retail.restaurant_order_lines_cut_has_reason() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sent integer;
BEGIN
    SELECT coalesce(k.quantity, 0) INTO sent
      FROM retail.restaurant_kitchen_ticket_lines k
     WHERE k.organization_id = NEW.organization_id AND k.order_id = NEW.order_id
       AND k.line_no = NEW.line_no
     ORDER BY k.seq DESC LIMIT 1;
    IF coalesce(NEW.quantity, 0) < coalesce(sent, 0) AND NEW.reason IS NULL THEN
        RAISE EXCEPTION 'cutting a line the kitchen has needs a reason'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_order_lines_cut_has_reason() FROM PUBLIC;

CREATE TRIGGER cut_has_reason BEFORE INSERT ON retail.restaurant_order_lines
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_order_lines_cut_has_reason();
