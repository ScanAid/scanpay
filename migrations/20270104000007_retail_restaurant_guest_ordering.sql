-- Ordering by guests from the QR code on their table (04 §8.4; V32; M3 of the
-- menu and guest-ordering design, approved by Mwapsam 31 Dec 2026): each
-- branch's setting, the codes on its tables, a table's sitting, its guests'
-- phones, and what they order. Nothing here starts or records a payment.
--   * Every key carries `organization_id`, and row-level security is forced.
--     Two more policies let one row be found before its organization is
--     known: a table code by the code itself, and a phone by its token's hash.
--   * An order line, a kitchen ticket and a bill share each name the staff
--     member or the guest who made it: exactly one.
--   * New for every Restaurant order, staff's too: its table is in its till
--     session's branch. Only the command checked that before.
--   * Existing rows all pass and none is rewritten. No table a shop uses is
--     changed. The orders, order lines, kitchen tickets and bill shares are
--     locked for the moment it takes: run it when restaurants are quiet.
-- Tested by crates/infra/db/tests/restaurant_guest_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- A branch's setting: off (no row is off too), the menu only, or ordering,
-- which goes to one till.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_guest_settings (
    organization_id    uuid NOT NULL,
    branch_ref         uuid NOT NULL,
    mode               text NOT NULL CHECK (mode IN ('off', 'menu', 'order')),
    till_id            uuid,
    updated_by_user_id uuid NOT NULL,
    updated_at         timestamptz NOT NULL,
    version            integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, branch_ref),
    FOREIGN KEY (till_id, organization_id) REFERENCES retail.tills (id, organization_id),
    CHECK ((mode = 'order') = (till_id IS NOT NULL))
);
ALTER TABLE retail.restaurant_guest_settings ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_guest_settings FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_guest_settings TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
GRANT SELECT, INSERT ON retail.restaurant_guest_settings TO retail_producer;
GRANT UPDATE (mode, till_id, updated_by_user_id, updated_at, version)
    ON retail.restaurant_guest_settings TO retail_producer;

CREATE FUNCTION retail.restaurant_guest_settings_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.version <> (CASE WHEN TG_OP = 'INSERT' THEN 1 ELSE OLD.version + 1 END) THEN
        RAISE EXCEPTION 'a change moves its version by one' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.till_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM retail.tills t
                        WHERE t.organization_id = NEW.organization_id AND t.id = NEW.till_id
                          AND t.branch_ref = NEW.branch_ref AND t.status = 'active') THEN
        RAISE EXCEPTION 'guests order at an active till of their branch' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_settings_fit() FROM PUBLIC;
CREATE TRIGGER fit BEFORE INSERT OR UPDATE ON retail.restaurant_guest_settings
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_guest_settings_fit();

-- ---------------------------------------------------------------------------
-- Codes: 128 random bits, as 22 characters. One works on a table at a time,
-- and one in a branch for the menu alone. A revoked one never works again.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_table_codes (
    organization_id    uuid NOT NULL,
    id                 uuid NOT NULL,
    branch_ref         uuid NOT NULL,
    table_id           uuid,
    code               text NOT NULL CHECK (code ~ '^[A-Za-z0-9_-]{22}$'),
    status             text NOT NULL CHECK (status IN ('active', 'revoked')),
    created_by_user_id uuid NOT NULL,
    created_at         timestamptz NOT NULL,
    revoked_by_user_id uuid,
    revoked_at         timestamptz,
    PRIMARY KEY (organization_id, id),
    UNIQUE (code),
    FOREIGN KEY (organization_id, table_id)
        REFERENCES retail.restaurant_tables (organization_id, id),
    CHECK ((status = 'revoked') = (revoked_at IS NOT NULL)),
    CHECK ((revoked_at IS NULL) = (revoked_by_user_id IS NULL))
);
CREATE UNIQUE INDEX restaurant_table_codes_one_per_table
    ON retail.restaurant_table_codes (organization_id, table_id)
    WHERE status = 'active' AND table_id IS NOT NULL;
CREATE UNIQUE INDEX restaurant_table_codes_one_menu_per_branch
    ON retail.restaurant_table_codes (organization_id, branch_ref)
    WHERE status = 'active' AND table_id IS NULL;
ALTER TABLE retail.restaurant_table_codes ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_table_codes FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_table_codes TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
-- The guest's request holds a code and no organization. It finds that row only.
CREATE POLICY presented_code ON retail.restaurant_table_codes FOR SELECT TO retail_producer
    USING (code = nullif(current_setting('app.guest_code', true), ''));
GRANT SELECT, INSERT ON retail.restaurant_table_codes TO retail_producer;
GRANT UPDATE (status, revoked_by_user_id, revoked_at)
    ON retail.restaurant_table_codes TO retail_producer;

CREATE FUNCTION retail.restaurant_table_codes_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF OLD.status = 'revoked' THEN
            RAISE EXCEPTION 'a revoked code never changes' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.status <> 'active' THEN
        RAISE EXCEPTION 'a code starts active' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.table_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM retail.restaurant_tables t
                        WHERE t.organization_id = NEW.organization_id AND t.id = NEW.table_id
                          AND t.branch_ref = NEW.branch_ref AND t.status = 'active') THEN
        RAISE EXCEPTION 'a code is for an active table of its branch' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_table_codes_fit() FROM PUBLIC;
CREATE TRIGGER fit BEFORE INSERT OR UPDATE ON retail.restaurant_table_codes
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_table_codes_fit();

-- ---------------------------------------------------------------------------
-- Every order's table is in its till session's branch.
-- ---------------------------------------------------------------------------

CREATE FUNCTION retail.restaurant_orders_table_in_branch() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    -- A table or session that doesn't exist is for the foreign keys to refuse.
    IF EXISTS (SELECT 1 FROM retail.restaurant_tables t
                 JOIN retail.till_sessions s ON s.organization_id = t.organization_id
                                            AND s.branch_ref IS DISTINCT FROM t.branch_ref
                WHERE t.organization_id = NEW.organization_id AND t.id = NEW.table_id
                  AND s.id = NEW.till_session_id) THEN
        RAISE EXCEPTION 'an order''s table is in its till''s branch' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_orders_table_in_branch() FROM PUBLIC;
CREATE TRIGGER table_in_branch BEFORE INSERT ON retail.restaurant_orders
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_orders_table_in_branch();

-- ---------------------------------------------------------------------------
-- Sittings: the guests at one table, from their first order until the table's
-- order is paid or cancelled, or staff close it. Tied to the session of the
-- till that takes guests' orders, so changing that till moves only new ones.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_sittings (
    organization_id      uuid NOT NULL,
    id                   uuid NOT NULL,
    table_id             uuid NOT NULL,
    till_session_id      uuid NOT NULL,
    order_id             uuid,
    state                text NOT NULL CHECK (state IN ('waiting', 'open', 'closed')),
    started_at           timestamptz NOT NULL,
    confirmed_by_user_id uuid,
    confirmed_at         timestamptz,
    closed_by_user_id    uuid,
    closed_at            timestamptz,
    close_reason         text CHECK (char_length(close_reason) BETWEEN 1 AND 200
                                     AND close_reason = btrim(close_reason)),
    version              integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, table_id)
        REFERENCES retail.restaurant_tables (organization_id, id),
    FOREIGN KEY (till_session_id, organization_id)
        REFERENCES retail.till_sessions (id, organization_id),
    FOREIGN KEY (organization_id, order_id)
        REFERENCES retail.restaurant_orders (organization_id, id),
    -- Its order, who confirmed it and when come together.
    CHECK ((order_id IS NULL) = (confirmed_at IS NULL)),
    CHECK ((confirmed_by_user_id IS NULL) = (confirmed_at IS NULL)),
    CHECK (state <> 'waiting' OR order_id IS NULL),
    CHECK (state <> 'open' OR order_id IS NOT NULL),
    CHECK ((state = 'closed') = (closed_at IS NOT NULL)),
    CHECK ((closed_at IS NULL) = (close_reason IS NULL)),
    CHECK ((closed_at IS NULL) = (closed_by_user_id IS NULL))
);
CREATE UNIQUE INDEX restaurant_sittings_one_live_per_table
    ON retail.restaurant_sittings (organization_id, table_id) WHERE state <> 'closed';
CREATE UNIQUE INDEX restaurant_sittings_by_order
    ON retail.restaurant_sittings (organization_id, order_id) WHERE order_id IS NOT NULL;
CREATE INDEX restaurant_sittings_live_by_session
    ON retail.restaurant_sittings (organization_id, till_session_id) WHERE state <> 'closed';
ALTER TABLE retail.restaurant_sittings ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_sittings FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_sittings TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
GRANT SELECT, INSERT ON retail.restaurant_sittings TO retail_producer;
GRANT UPDATE (order_id, state, confirmed_by_user_id, confirmed_at, closed_by_user_id, closed_at,
              close_reason, version)
    ON retail.restaurant_sittings TO retail_producer;

-- ---------------------------------------------------------------------------
-- Guests' phones. Only the hash of a phone's random token is kept: no name,
-- number or location. Staff confirm each phone once, with its first order.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_guest_phones (
    organization_id      uuid NOT NULL,
    id                   uuid NOT NULL,
    sitting_id           uuid NOT NULL,
    token_hash           bytea NOT NULL CHECK (length(token_hash) = 32),
    joined_at            timestamptz NOT NULL,
    confirmed_by_user_id uuid,
    confirmed_at         timestamptz,
    blocked_by_user_id   uuid,
    blocked_at           timestamptz,
    PRIMARY KEY (organization_id, id),
    -- What guest orders point at, so a phone orders only in its own sitting.
    UNIQUE (organization_id, sitting_id, id),
    UNIQUE (token_hash),
    FOREIGN KEY (organization_id, sitting_id)
        REFERENCES retail.restaurant_sittings (organization_id, id),
    CHECK ((confirmed_by_user_id IS NULL) = (confirmed_at IS NULL)),
    CHECK ((blocked_by_user_id IS NULL) = (blocked_at IS NULL))
);
ALTER TABLE retail.restaurant_guest_phones ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_guest_phones FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_guest_phones TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
-- The guest's request holds a token and no organization. It finds that row only.
CREATE POLICY presented_token ON retail.restaurant_guest_phones FOR SELECT TO retail_producer
    USING (token_hash = decode(nullif(current_setting('app.guest_token_hash', true), ''), 'hex'));
GRANT SELECT, INSERT ON retail.restaurant_guest_phones TO retail_producer;
GRANT UPDATE (confirmed_by_user_id, confirmed_at, blocked_by_user_id, blocked_at)
    ON retail.restaurant_guest_phones TO retail_producer;

CREATE FUNCTION retail.restaurant_guest_phones_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.confirmed_at IS NOT NULL OR NEW.blocked_at IS NOT NULL THEN
            RAISE EXCEPTION 'a phone joins unconfirmed' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF NOT EXISTS (SELECT 1 FROM retail.restaurant_sittings s
                        WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sitting_id
                          AND s.state <> 'closed') THEN
            RAISE EXCEPTION 'a phone joins a live sitting' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
    ELSIF (OLD.confirmed_at IS NOT NULL
           AND (NEW.confirmed_at, NEW.confirmed_by_user_id)
               IS DISTINCT FROM (OLD.confirmed_at, OLD.confirmed_by_user_id))
       OR (OLD.blocked_at IS NOT NULL
           AND (NEW.blocked_at, NEW.blocked_by_user_id)
               IS DISTINCT FROM (OLD.blocked_at, OLD.blocked_by_user_id)) THEN
        RAISE EXCEPTION 'a phone is confirmed once and blocked once' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_phones_fit() FROM PUBLIC;
CREATE TRIGGER fit BEFORE INSERT OR UPDATE ON retail.restaurant_guest_phones
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_guest_phones_fit();

-- ---------------------------------------------------------------------------
-- Guest orders and their lines: what a guest sent, as they saw it. The phone
-- makes the id, so a retry is the same order.
-- ---------------------------------------------------------------------------

CREATE TABLE retail.restaurant_guest_orders (
    organization_id    uuid NOT NULL,
    id                 uuid NOT NULL CHECK (substring(id::text, 15, 1) = '7'),
    sitting_id         uuid NOT NULL,
    guest_phone_id     uuid NOT NULL,
    state              text NOT NULL CHECK (state IN ('waiting', 'accepted', 'refused', 'withdrawn')),
    line_count         smallint NOT NULL CHECK (line_count BETWEEN 1 AND 20),
    sent_at            timestamptz NOT NULL,
    decided_by_user_id uuid,
    decided_at         timestamptz,
    refuse_reason      text CHECK (char_length(refuse_reason) BETWEEN 1 AND 200
                                   AND refuse_reason = btrim(refuse_reason)),
    version            integer NOT NULL CHECK (version > 0),
    PRIMARY KEY (organization_id, id),
    FOREIGN KEY (organization_id, sitting_id, guest_phone_id)
        REFERENCES retail.restaurant_guest_phones (organization_id, sitting_id, id),
    CHECK ((state = 'waiting') = (decided_at IS NULL)),
    CHECK ((state = 'refused') = (refuse_reason IS NOT NULL)),
    -- No one decided an order taken from a phone staff had already confirmed.
    CHECK (state <> 'refused' OR decided_by_user_id IS NOT NULL),
    CHECK (state IN ('accepted', 'refused') OR decided_by_user_id IS NULL)
);
CREATE UNIQUE INDEX restaurant_guest_orders_one_waiting_per_phone
    ON retail.restaurant_guest_orders (organization_id, guest_phone_id) WHERE state = 'waiting';
CREATE INDEX restaurant_guest_orders_by_sitting
    ON retail.restaurant_guest_orders (organization_id, sitting_id, sent_at);
ALTER TABLE retail.restaurant_guest_orders ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_guest_orders FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_guest_orders TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
GRANT SELECT, INSERT ON retail.restaurant_guest_orders TO retail_producer;
GRANT UPDATE (state, decided_by_user_id, decided_at, refuse_reason, version)
    ON retail.restaurant_guest_orders TO retail_producer;

-- `unit_price_minor` is one unit with its extras and answers, as the menu had
-- them. An extra's and an option's own name and price never change, so the
-- lists of their ids are the record.
CREATE TABLE retail.restaurant_guest_order_lines (
    organization_id  uuid NOT NULL,
    guest_order_id   uuid NOT NULL,
    line_no          smallint NOT NULL CHECK (line_no BETWEEN 1 AND 20),
    product_ref      uuid NOT NULL,
    product_name     text NOT NULL CHECK (char_length(product_name) BETWEEN 1 AND 200),
    unit_price_minor bigint NOT NULL CHECK (unit_price_minor BETWEEN 1 AND 100000000),
    quantity         integer NOT NULL CHECK (quantity BETWEEN 1 AND 99),
    modifier_refs    uuid[] NOT NULL CHECK (cardinality(modifier_refs) <= 10),
    option_refs      uuid[] NOT NULL CHECK (cardinality(option_refs) <= 5),
    note             text CHECK (char_length(note) BETWEEN 1 AND 140 AND note = btrim(note)
                                 AND note !~ '[[:cntrl:]]'),
    PRIMARY KEY (organization_id, guest_order_id, line_no),
    FOREIGN KEY (organization_id, guest_order_id)
        REFERENCES retail.restaurant_guest_orders (organization_id, id),
    FOREIGN KEY (product_ref, organization_id) REFERENCES retail.products (id, organization_id)
);
ALTER TABLE retail.restaurant_guest_order_lines ENABLE ROW LEVEL SECURITY;
ALTER TABLE retail.restaurant_guest_order_lines FORCE ROW LEVEL SECURITY;
CREATE POLICY own_organization ON retail.restaurant_guest_order_lines TO retail_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
GRANT SELECT, INSERT ON retail.restaurant_guest_order_lines TO retail_producer;

CREATE FUNCTION retail.restaurant_guest_order_lines_while_waiting() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_guest_orders g
                    WHERE g.organization_id = NEW.organization_id AND g.id = NEW.guest_order_id
                      AND g.state = 'waiting') THEN
        RAISE EXCEPTION 'an order''s lines are written when it is sent' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_order_lines_while_waiting() FROM PUBLIC;
CREATE TRIGGER while_waiting BEFORE INSERT ON retail.restaurant_guest_order_lines
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_guest_order_lines_while_waiting();

-- ---------------------------------------------------------------------------
-- What exists: who recorded an order line, sent a kitchen ticket or made a
-- bill share is staff or a guest, exactly one.
-- ---------------------------------------------------------------------------

ALTER TABLE retail.restaurant_order_lines
    ALTER COLUMN recorded_by_user_id DROP NOT NULL,
    ADD COLUMN guest_order_id uuid,
    ADD COLUMN guest_line_no smallint,
    ADD CONSTRAINT restaurant_order_lines_guest_line_fkey
        FOREIGN KEY (organization_id, guest_order_id, guest_line_no)
        REFERENCES retail.restaurant_guest_order_lines (organization_id, guest_order_id, line_no),
    ADD CONSTRAINT restaurant_order_lines_one_recorder
        CHECK (num_nonnulls(recorded_by_user_id, guest_order_id) = 1),
    ADD CONSTRAINT restaurant_order_lines_guest_line_named
        CHECK ((guest_order_id IS NULL) = (guest_line_no IS NULL)),
    ADD CONSTRAINT restaurant_order_lines_guests_only_add
        CHECK (guest_order_id IS NULL OR action = 'add');
CREATE UNIQUE INDEX restaurant_order_lines_guest_line_once
    ON retail.restaurant_order_lines (organization_id, guest_order_id, guest_line_no)
    WHERE guest_order_id IS NOT NULL;

ALTER TABLE retail.restaurant_kitchen_tickets
    ALTER COLUMN sent_by_user_id DROP NOT NULL,
    ADD COLUMN guest_order_id uuid,
    ADD CONSTRAINT restaurant_kitchen_tickets_guest_order_fkey
        FOREIGN KEY (organization_id, guest_order_id)
        REFERENCES retail.restaurant_guest_orders (organization_id, id),
    ADD CONSTRAINT restaurant_kitchen_tickets_one_sender
        CHECK (num_nonnulls(sent_by_user_id, guest_order_id) = 1),
    ADD CONSTRAINT restaurant_kitchen_tickets_guests_only_send
        CHECK (guest_order_id IS NULL OR kind = 'send');
CREATE UNIQUE INDEX restaurant_kitchen_tickets_guest_order_once
    ON retail.restaurant_kitchen_tickets (organization_id, guest_order_id)
    WHERE guest_order_id IS NOT NULL;

ALTER TABLE retail.restaurant_bill_shares
    ALTER COLUMN created_by_user_id DROP NOT NULL,
    ADD COLUMN guest_phone_id uuid,
    ADD CONSTRAINT restaurant_bill_shares_guest_phone_fkey
        FOREIGN KEY (organization_id, guest_phone_id)
        REFERENCES retail.restaurant_guest_phones (organization_id, id),
    ADD CONSTRAINT restaurant_bill_shares_one_maker
        CHECK (num_nonnulls(created_by_user_id, guest_phone_id) = 1);

-- ---------------------------------------------------------------------------
-- How they fit together.
-- ---------------------------------------------------------------------------

CREATE FUNCTION retail.restaurant_sittings_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    the_order retail.restaurant_orders%ROWTYPE;
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.state <> 'waiting' OR NEW.version <> 1 THEN
            RAISE EXCEPTION 'a sitting starts waiting' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF NOT EXISTS (SELECT 1 FROM retail.restaurant_tables t
                         JOIN retail.till_sessions s ON s.organization_id = t.organization_id
                                                    AND s.branch_ref = t.branch_ref
                         JOIN retail.restaurant_guest_settings g
                           ON g.organization_id = s.organization_id
                          AND g.branch_ref = s.branch_ref AND g.till_id = s.till_id
                        WHERE t.organization_id = NEW.organization_id AND t.id = NEW.table_id
                          AND t.status = 'active' AND s.id = NEW.till_session_id
                          AND s.state = 'open') THEN
            RAISE EXCEPTION 'a sitting is at an active table, on its branch''s open guest-order till' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a change moves its version by one' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF (OLD.state, NEW.state) NOT IN (('waiting', 'open'), ('waiting', 'closed'), ('open', 'closed')) THEN
        RAISE EXCEPTION 'a sitting cannot move from % to %', OLD.state, NEW.state USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF OLD.order_id IS NOT NULL
       AND (NEW.order_id, NEW.confirmed_by_user_id, NEW.confirmed_at)
           IS DISTINCT FROM (OLD.order_id, OLD.confirmed_by_user_id, OLD.confirmed_at) THEN
        RAISE EXCEPTION 'a sitting keeps its order and who confirmed it' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    SELECT * INTO the_order FROM retail.restaurant_orders o
     WHERE o.organization_id = NEW.organization_id AND o.id = NEW.order_id;
    IF NEW.state = 'open'
       AND (the_order.status, the_order.table_id, the_order.till_session_id)
           IS DISTINCT FROM ('open', NEW.table_id, NEW.till_session_id) THEN
        RAISE EXCEPTION 'a sitting''s order is open, at its table and in its till session' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.state = 'closed' THEN
        IF OLD.state = 'waiting' AND NEW.order_id IS NOT NULL THEN
            RAISE EXCEPTION 'a sitting closed unconfirmed has no order' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF the_order.status IN ('open', 'billed') THEN
            RAISE EXCEPTION 'a sitting closes once its order is paid or cancelled' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF EXISTS (SELECT 1 FROM retail.restaurant_guest_orders g
                    WHERE g.organization_id = NEW.organization_id AND g.sitting_id = NEW.id
                      AND g.state = 'waiting') THEN
            RAISE EXCEPTION 'a sitting closes with no order waiting' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_sittings_fit() FROM PUBLIC;
CREATE TRIGGER fit BEFORE INSERT OR UPDATE ON retail.restaurant_sittings
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_sittings_fit();

CREATE FUNCTION retail.restaurant_guest_orders_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    sitting   retail.restaurant_sittings%ROWTYPE;
    phone     retail.restaurant_guest_phones%ROWTYPE;
    can_order boolean;
BEGIN
    SELECT * INTO sitting FROM retail.restaurant_sittings s
     WHERE s.organization_id = NEW.organization_id AND s.id = NEW.sitting_id;
    SELECT * INTO phone FROM retail.restaurant_guest_phones p
     WHERE p.organization_id = NEW.organization_id AND p.id = NEW.guest_phone_id;
    -- Until the order has a bill, and while the till is open.
    SELECT EXISTS (SELECT 1 FROM retail.till_sessions t
                    WHERE t.organization_id = NEW.organization_id
                      AND t.id = sitting.till_session_id AND t.state = 'open')
           AND (sitting.order_id IS NULL
                OR EXISTS (SELECT 1 FROM retail.restaurant_orders o
                            WHERE o.organization_id = NEW.organization_id
                              AND o.id = sitting.order_id AND o.status = 'open'))
      INTO can_order;
    IF TG_OP = 'INSERT' THEN
        IF NEW.state <> 'waiting' OR NEW.version <> 1 THEN
            RAISE EXCEPTION 'a guest order starts waiting' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        IF phone.blocked_at IS NOT NULL OR sitting.state = 'closed' OR NOT can_order THEN
            RAISE EXCEPTION 'this sitting or phone takes no orders' USING ERRCODE = 'integrity_constraint_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF OLD.state <> 'waiting' THEN
        RAISE EXCEPTION 'a guest order is decided once' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a change moves its version by one' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.state = 'accepted'
       AND (sitting.state <> 'open' OR phone.confirmed_at IS NULL
            OR phone.blocked_at IS NOT NULL OR NOT can_order) THEN
        RAISE EXCEPTION 'an order is accepted in an open sitting, from a confirmed phone' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_orders_fit() FROM PUBLIC;
CREATE TRIGGER fit BEFORE INSERT OR UPDATE ON retail.restaurant_guest_orders
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_guest_orders_fit();

-- At commit: an order has the lines it says, and an accepted one is whole on the
-- table's order and at the kitchen.
CREATE FUNCTION retail.restaurant_guest_orders_whole() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    now_state text;
    written   integer;
    taken     integer;
BEGIN
    SELECT g.state INTO now_state FROM retail.restaurant_guest_orders g
     WHERE g.organization_id = NEW.organization_id AND g.id = NEW.id;
    SELECT count(*) INTO written FROM retail.restaurant_guest_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.guest_order_id = NEW.id;
    SELECT count(*) INTO taken FROM retail.restaurant_order_lines l
     WHERE l.organization_id = NEW.organization_id AND l.guest_order_id = NEW.id;
    IF written <> NEW.line_count THEN
        RAISE EXCEPTION 'guest order %: it has the lines it says', NEW.id USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF taken <> (CASE WHEN now_state = 'accepted' THEN written ELSE 0 END)
       OR (now_state = 'accepted')
          <> EXISTS (SELECT 1 FROM retail.restaurant_kitchen_tickets k
                      WHERE k.organization_id = NEW.organization_id AND k.guest_order_id = NEW.id) THEN
        RAISE EXCEPTION 'guest order %: accepted whole, with its kitchen ticket, or not at all', NEW.id USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_orders_whole() FROM PUBLIC;
CREATE CONSTRAINT TRIGGER whole AFTER INSERT OR UPDATE ON retail.restaurant_guest_orders
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION retail.restaurant_guest_orders_whole();

CREATE FUNCTION retail.restaurant_guest_lines_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_guest_order_lines l
                     JOIN retail.restaurant_guest_orders g
                       ON g.organization_id = l.organization_id AND g.id = l.guest_order_id
                     JOIN retail.restaurant_sittings s
                       ON s.organization_id = g.organization_id AND s.id = g.sitting_id
                    WHERE l.organization_id = NEW.organization_id
                      AND l.guest_order_id = NEW.guest_order_id AND l.line_no = NEW.guest_line_no
                      AND l.product_ref = NEW.product_ref AND l.quantity = NEW.quantity
                      AND g.state = 'accepted' AND s.order_id = NEW.order_id) THEN
        RAISE EXCEPTION 'a guest''s line goes on their own table''s order, as they sent it' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_lines_fit() FROM PUBLIC;
CREATE TRIGGER guest_line_fits BEFORE INSERT ON retail.restaurant_order_lines
    FOR EACH ROW WHEN (NEW.guest_order_id IS NOT NULL)
    EXECUTE FUNCTION retail.restaurant_guest_lines_fit();

CREATE FUNCTION retail.restaurant_guest_tickets_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_guest_orders g
                     JOIN retail.restaurant_sittings s
                       ON s.organization_id = g.organization_id AND s.id = g.sitting_id
                    WHERE g.organization_id = NEW.organization_id AND g.id = NEW.guest_order_id
                      AND g.state = 'accepted' AND s.order_id = NEW.order_id) THEN
        RAISE EXCEPTION 'a guest''s ticket is for their own table''s order' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_tickets_fit() FROM PUBLIC;
CREATE TRIGGER guest_ticket_fits BEFORE INSERT ON retail.restaurant_kitchen_tickets
    FOR EACH ROW WHEN (NEW.guest_order_id IS NOT NULL)
    EXECUTE FUNCTION retail.restaurant_guest_tickets_fit();

CREATE FUNCTION retail.restaurant_guest_shares_fit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM retail.restaurant_guest_phones p
                     JOIN retail.restaurant_sittings s
                       ON s.organization_id = p.organization_id AND s.id = p.sitting_id
                     JOIN retail.restaurant_bills b
                       ON b.organization_id = s.organization_id AND b.order_id = s.order_id
                    WHERE p.organization_id = NEW.organization_id AND p.id = NEW.guest_phone_id
                      AND p.confirmed_at IS NOT NULL AND p.blocked_at IS NULL
                      AND s.state = 'open' AND b.id = NEW.bill_id) THEN
        RAISE EXCEPTION 'a guest holds a share of their own table''s bill' USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION retail.restaurant_guest_shares_fit() FROM PUBLIC;
CREATE TRIGGER guest_share_fits BEFORE INSERT ON retail.restaurant_bill_shares
    FOR EACH ROW WHEN (NEW.guest_phone_id IS NOT NULL)
    EXECUTE FUNCTION retail.restaurant_guest_shares_fit();
