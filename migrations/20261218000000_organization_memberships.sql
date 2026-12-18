-- organization's access tables (Organization Draft 0.4 §3.1–3.3, §3.5, §3.8,
-- §5.2, §7; DEC-31, decided 17 Dec 2026): the access head, memberships and
-- their append-only transitions, the role and permission reference data,
-- organization's command keys, and the member_permissions_v1 contract view.
-- Tested by crates/infra/db/tests/organization_tables.rs.
--
-- Decided 18 Dec 2026 (Mwapsam):
--   * roles are keyed by their text code, not a uuid (a departure from 0.4
--     §3.5): memberships.role_code references roles(code);
--   * permission codes, one per row of DEC-31's matrix (Proposed, 05 §2);
--   * scope: no invitations (they need a CR-4 lookup), no delegable
--     permission grants (0.4 §3.6; only status.post, which is deferred), and
--     no branch_scope column (U6 is Open; adding it later is additive).
--
-- Every write to memberships goes with its history row and keeps an active
-- Owner: deferred checks at commit are the second guard behind the head lock
-- (0.4 §3.2, R-06). Runs as scanpay_migrator, whose sessions act as
-- scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- ---------------------------------------------------------------------------
-- Reference data (0.4 §3.5): the five system roles and DEC-31's permissions.
-- Platform-wide, not tenant rows, so no organization_id and no row-level
-- security. Changed only by a migration; at runtime they are read only.
-- ---------------------------------------------------------------------------

CREATE TABLE organization.roles (
    code text PRIMARY KEY CHECK (code IN ('owner', 'manager', 'finance', 'cashier', 'viewer'))
);

CREATE TABLE organization.permissions (
    code             text PRIMARY KEY CHECK (code ~ '^[a-z]+\.[a-z_]+$'),
    description      text NOT NULL,
    requires_step_up boolean NOT NULL DEFAULT false
);

CREATE TABLE organization.role_permissions (
    role_code       text NOT NULL REFERENCES organization.roles (code),
    permission_code text NOT NULL REFERENCES organization.permissions (code),
    PRIMARY KEY (role_code, permission_code)
);

INSERT INTO organization.roles (code) VALUES
    ('owner'), ('manager'), ('finance'), ('cashier'), ('viewer');

INSERT INTO organization.permissions (code, description) VALUES
    ('team.manage',       'Invite or change any member; Owner or Finance needs a second Owner''s approval and step-up'),
    ('team.manage_staff', 'Invite or change Cashier and Viewer members'),
    ('device.manage',     'Register or revoke a device; issue an enrollment code'),
    ('till.manage',       'Create or edit tills'),
    ('catalogue.manage',  'Create or edit products and prices'),
    ('till.operate',      'Start a cashier session; open or close a till session'),
    ('sale.create',       'Submit a sale'),
    ('sale.void',         'Void any open sale (V20)'),
    ('sale.void_own',     'Void one''s own open sales (V20)'),
    ('receipt.reprint',   'Record a reprint'),
    ('sale.read',         'Read sales and receipts'),
    ('sale.read_own',     'Read the sales of one''s own till session'),
    ('catalogue.read',    'Read products'),
    ('cash.approve',      'Phase 2: approve a cash-up variance or a cash refund, never one''s own (R7)');

INSERT INTO organization.role_permissions (role_code, permission_code)
SELECT role_code, permission_code
FROM (VALUES
    ('team.manage',       ARRAY['owner']),
    ('team.manage_staff', ARRAY['owner', 'manager']),
    ('device.manage',     ARRAY['owner', 'manager']),
    ('till.manage',       ARRAY['owner', 'manager']),
    ('catalogue.manage',  ARRAY['owner', 'manager']),
    ('till.operate',      ARRAY['owner', 'manager', 'cashier']),
    ('sale.create',       ARRAY['owner', 'manager', 'cashier']),
    ('sale.void',         ARRAY['owner', 'manager']),
    ('sale.void_own',     ARRAY['cashier']),
    ('receipt.reprint',   ARRAY['owner', 'manager', 'cashier']),
    ('sale.read',         ARRAY['owner', 'manager', 'finance', 'viewer']),
    ('sale.read_own',     ARRAY['cashier']),
    ('catalogue.read',    ARRAY['owner', 'manager', 'finance', 'cashier', 'viewer']),
    ('cash.approve',      ARRAY['owner', 'manager'])
) AS matrix (permission_code, roles)
CROSS JOIN LATERAL unnest(roles) AS role_code;

GRANT SELECT ON organization.roles, organization.permissions, organization.role_permissions
    TO organization_producer;

-- ---------------------------------------------------------------------------
-- org_access_heads (0.4 §3.1): every access command locks its organization's
-- head first; the version moves by one per committed transition and is
-- copied into each event.
-- ---------------------------------------------------------------------------

CREATE TABLE organization.org_access_heads (
    organization_id   uuid PRIMARY KEY,
    aggregate_version bigint NOT NULL CHECK (aggregate_version >= 0),
    created_at        timestamptz NOT NULL
);

CREATE FUNCTION organization.head_moves_by_one() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF NEW.aggregate_version <> OLD.aggregate_version + 1 THEN
        RAISE EXCEPTION 'the access head moves by one version per transition'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION organization.head_moves_by_one() FROM PUBLIC;

CREATE TRIGGER moves_by_one BEFORE UPDATE ON organization.org_access_heads
    FOR EACH ROW EXECUTE FUNCTION organization.head_moves_by_one();

-- ---------------------------------------------------------------------------
-- memberships (0.4 §3.2). The identifying columns never change: the producer
-- may update only role_code, status and version.
-- ---------------------------------------------------------------------------

CREATE TABLE organization.memberships (
    id                     uuid PRIMARY KEY,
    organization_id        uuid NOT NULL,
    user_id                uuid NOT NULL,
    role_code              text NOT NULL REFERENCES organization.roles (code),
    status                 text NOT NULL CHECK (status IN ('active', 'suspended', 'revoked', 'departed')),
    joined_at              timestamptz NOT NULL,
    founding               boolean NOT NULL,
    previous_membership_id uuid REFERENCES organization.memberships (id),
    version                integer NOT NULL CHECK (version > 0),
    UNIQUE (id, organization_id)
);

-- One live membership per person, one founder per organization.
CREATE UNIQUE INDEX memberships_one_live_per_person
    ON organization.memberships (organization_id, user_id)
    WHERE status IN ('active', 'suspended');
CREATE UNIQUE INDEX memberships_one_founder
    ON organization.memberships (organization_id) WHERE founding;
CREATE INDEX memberships_by_status ON organization.memberships (organization_id, status);
CREATE INDEX memberships_by_user ON organization.memberships (user_id);

-- A membership starts active at version 1. A change moves the version by
-- one and changes status or role, never both (0.4 §3.3). Status moves only
-- as §5.2 allows; revoked and departed are final.
CREATE FUNCTION organization.membership_rules() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.status <> 'active' OR NEW.version <> 1 THEN
            RAISE EXCEPTION 'a membership starts active at version 1'
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a membership change moves its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.status = OLD.status) = (NEW.role_code = OLD.role_code) THEN
        RAISE EXCEPTION 'a membership change changes status or role, never both or neither'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status <> OLD.status
       AND (OLD.status, NEW.status) NOT IN (
           ('active', 'suspended'), ('active', 'revoked'), ('active', 'departed'),
           ('suspended', 'active'), ('suspended', 'revoked'), ('suspended', 'departed'))
    THEN
        RAISE EXCEPTION 'membership status cannot move from % to %', OLD.status, NEW.status
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.role_code <> OLD.role_code AND OLD.status NOT IN ('active', 'suspended') THEN
        RAISE EXCEPTION 'an ended membership keeps its role'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION organization.membership_rules() FROM PUBLIC;

CREATE TRIGGER rules BEFORE INSERT OR UPDATE ON organization.memberships
    FOR EACH ROW EXECUTE FUNCTION organization.membership_rules();

-- ---------------------------------------------------------------------------
-- membership_transitions (0.4 §3.3): append-only, one row per membership
-- version.
-- ---------------------------------------------------------------------------

CREATE TABLE organization.membership_transitions (
    id                   uuid PRIMARY KEY,
    organization_id      uuid NOT NULL,
    membership_id        uuid NOT NULL,
    membership_version   integer NOT NULL CHECK (membership_version > 0),
    transition_type      text NOT NULL CHECK (transition_type IN ('activated', 'status_changed', 'role_changed')),
    from_status          text,
    to_status            text,
    from_role_code       text REFERENCES organization.roles (code),
    to_role_code         text REFERENCES organization.roles (code),
    reason_code          text NOT NULL CHECK (reason_code ~ '^[a-z][a-z_]{0,62}$'),
    reason_text          text,
    actor_kind           text NOT NULL CHECK (actor_kind IN ('member', 'staff', 'system')),
    actor_user_id        uuid,
    actor_membership_id  uuid,
    session_ref          uuid,
    approval_request_ref uuid,
    occurred_at          timestamptz NOT NULL,
    FOREIGN KEY (membership_id, organization_id)
        REFERENCES organization.memberships (id, organization_id),
    UNIQUE (membership_id, membership_version),
    CHECK (CASE transition_type
        WHEN 'activated' THEN from_status IS NULL AND to_status = 'active'
                              AND from_role_code IS NULL AND to_role_code IS NOT NULL
        WHEN 'status_changed' THEN from_status IS NOT NULL AND to_status IS NOT NULL
                              AND from_status <> to_status
                              AND from_role_code IS NULL AND to_role_code IS NULL
        WHEN 'role_changed' THEN from_role_code IS NOT NULL AND to_role_code IS NOT NULL
                              AND from_role_code <> to_role_code
                              AND from_status IS NULL AND to_status IS NULL
    END),
    CHECK ((actor_kind = 'system') = (actor_user_id IS NULL)),
    CHECK ((actor_kind = 'system') = (session_ref IS NULL)),
    CHECK ((actor_kind = 'member') = (actor_membership_id IS NOT NULL)),
    CHECK (actor_kind <> 'staff' OR reason_text IS NOT NULL)
);

CREATE FUNCTION organization.reject_change() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    RAISE EXCEPTION '%.% is append-only', TG_TABLE_SCHEMA, TG_TABLE_NAME
        USING ERRCODE = 'check_violation';
END
$function$;
REVOKE ALL ON FUNCTION organization.reject_change() FROM PUBLIC;

CREATE TRIGGER append_only BEFORE UPDATE OR DELETE ON organization.membership_transitions
    FOR EACH ROW EXECUTE FUNCTION organization.reject_change();

-- At commit, each membership a transaction touched must have its history row
-- at its final version, and its organization, if it has any live member,
-- must have an active Owner. Judged on the final state, so a transaction
-- that changes several memberships is checked once it is done (0.4 §3.2).
CREATE FUNCTION organization.membership_checks_at_commit() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
DECLARE
    final_version integer;
BEGIN
    SELECT version INTO final_version FROM organization.memberships WHERE id = NEW.id;
    IF NOT EXISTS (
        SELECT 1 FROM organization.membership_transitions
        WHERE membership_id = NEW.id AND membership_version = final_version)
    THEN
        RAISE EXCEPTION 'membership % has no history row for version %', NEW.id, final_version
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (
        SELECT 1 FROM organization.memberships
        WHERE organization_id = NEW.organization_id AND status IN ('active', 'suspended'))
       AND NOT EXISTS (
        SELECT 1 FROM organization.memberships
        WHERE organization_id = NEW.organization_id AND status = 'active' AND role_code = 'owner')
    THEN
        RAISE EXCEPTION 'organization % would have no active Owner', NEW.organization_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION organization.membership_checks_at_commit() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER checks_at_commit AFTER INSERT OR UPDATE ON organization.memberships
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION organization.membership_checks_at_commit();

-- ---------------------------------------------------------------------------
-- command_keys (0.4 §3.8; 05 §4 TX-7): organization's own commands. A system
-- command has no user and is keyed by the event that triggered it (0.4 §5.0).
-- ---------------------------------------------------------------------------

CREATE TABLE organization.command_keys (
    id                  uuid PRIMARY KEY,
    organization_id     uuid NOT NULL,
    actor_user_id       uuid,
    command_kind        text NOT NULL CHECK (command_kind ~ '^[a-z][a-z_]{0,62}$'),
    key                 uuid NOT NULL,
    fingerprint_version smallint NOT NULL CHECK (fingerprint_version > 0),
    fingerprint         bytea NOT NULL CHECK (length(fingerprint) = 32),
    outcome             text CHECK (outcome IN ('succeeded', 'refused')),
    refusal_code        text CHECK (refusal_code ~ '^[a-z][a-z_]{0,62}$'),
    result              jsonb,
    created_at          timestamptz NOT NULL,
    completed_at        timestamptz,
    UNIQUE (organization_id, command_kind, key),
    CHECK ((outcome IS NULL) = (completed_at IS NULL)),
    CHECK (outcome IS NULL OR (outcome = 'refused') = (refusal_code IS NOT NULL)),
    CHECK (outcome IS NULL OR (outcome = 'succeeded') = (result IS NOT NULL))
);

CREATE FUNCTION organization.command_key_outcome_is_final() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.outcome IS NOT NULL THEN
        RAISE EXCEPTION 'command key % already has its outcome', OLD.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION organization.command_key_outcome_is_final() FROM PUBLIC;

CREATE TRIGGER outcome_is_final BEFORE UPDATE ON organization.command_keys
    FOR EACH ROW EXECUTE FUNCTION organization.command_key_outcome_is_final();

CREATE FUNCTION organization.command_key_has_outcome() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF EXISTS (SELECT 1 FROM organization.command_keys WHERE id = NEW.id AND outcome IS NULL) THEN
        RAISE EXCEPTION 'command key % committed without an outcome', NEW.id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END
$function$;
REVOKE ALL ON FUNCTION organization.command_key_has_outcome() FROM PUBLIC;

CREATE CONSTRAINT TRIGGER has_outcome_at_commit AFTER INSERT ON organization.command_keys
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION organization.command_key_has_outcome();

-- ---------------------------------------------------------------------------
-- Row-level security and grants. Nothing is deleted; history is never
-- updated; a command key's outcome is written once. nullif: on a pooled
-- connection that once had a context, a missing setting reads as '' rather
-- than NULL, and ''::uuid would raise instead of matching nothing.
-- ---------------------------------------------------------------------------

ALTER TABLE organization.org_access_heads ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.org_access_heads FORCE ROW LEVEL SECURITY;
ALTER TABLE organization.memberships ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.memberships FORCE ROW LEVEL SECURITY;
ALTER TABLE organization.membership_transitions ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.membership_transitions FORCE ROW LEVEL SECURITY;
ALTER TABLE organization.command_keys ENABLE ROW LEVEL SECURITY;
ALTER TABLE organization.command_keys FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON organization.org_access_heads TO organization_producer;
GRANT UPDATE (aggregate_version) ON organization.org_access_heads TO organization_producer;
GRANT SELECT, INSERT ON organization.memberships TO organization_producer;
GRANT UPDATE (role_code, status, version) ON organization.memberships TO organization_producer;
GRANT SELECT, INSERT ON organization.membership_transitions TO organization_producer;
GRANT SELECT, INSERT ON organization.command_keys TO organization_producer;
GRANT UPDATE (outcome, refusal_code, result, completed_at)
    ON organization.command_keys TO organization_producer;

CREATE POLICY own_organization ON organization.org_access_heads TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON organization.memberships TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON organization.membership_transitions TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY own_organization ON organization.command_keys TO organization_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- member_permissions_v1 (0.4 §7, §7.1): who may do what, now, in the
-- session's organization. Live memberships only (active and suspended, with
-- their status); one row per permission. Owned by organization_contract,
-- which reads the base tables under its own policies (ADR-017 option B;
-- 0.4 §7.2). Readers: 0.4 §7's list, plus shared, which authorizes
-- organization selection and every command (05 §4 TX-5).
-- ---------------------------------------------------------------------------

GRANT CREATE ON SCHEMA organization TO organization_contract;
GRANT SELECT ON organization.memberships, organization.org_access_heads,
    organization.role_permissions, organization.permissions TO organization_contract;
CREATE POLICY contract_read ON organization.memberships FOR SELECT TO organization_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);
CREATE POLICY contract_read ON organization.org_access_heads FOR SELECT TO organization_contract
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

CREATE VIEW organization.member_permissions_v1 WITH (security_barrier) AS
    SELECT m.organization_id,
           m.user_id,
           m.id AS membership_id,
           m.status AS membership_status,
           m.role_code,
           p.code AS permission_code,
           p.requires_step_up,
           h.aggregate_version AS access_version
    FROM organization.memberships m
    JOIN organization.org_access_heads h ON h.organization_id = m.organization_id
    JOIN organization.role_permissions rp ON rp.role_code = m.role_code
    JOIN organization.permissions p ON p.code = rp.permission_code
    WHERE m.status IN ('active', 'suspended')
      AND m.organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT USAGE ON SCHEMA organization TO
    shared_producer, workflow_producer, payments_producer, commerce_producer,
    retail_producer, finance_producer, messaging_producer;
GRANT SELECT ON organization.member_permissions_v1 TO
    shared_producer, workflow_producer, payments_producer, commerce_producer,
    retail_producer, finance_producer, messaging_producer;

ALTER VIEW organization.member_permissions_v1 OWNER TO organization_contract;
