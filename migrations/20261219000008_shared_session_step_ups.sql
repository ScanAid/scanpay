-- Step-up (TEAM-05; decided by Mwapsam 19 Dec 2026): a fresh signature from
-- the session's sign-in device key over a one-time server challenge. The
-- challenge is stateless (sealed by the server, as cashier challenges are);
-- using it writes one row here, whose id is the challenge's, so a challenge
-- steps up once. A step-up belongs to one session and lasts 5 minutes
-- (Proposed; at most 15 by constraint). Rows are never changed or deleted.
--
-- Sign-in's AuthTx writes it as shared_producer with app.user_id set, for
-- one of the user's own sessions (the composite foreign key stops a user
-- naming someone else's session). Organization and workflow read the
-- context user's step-ups through session_step_up_v1, inside the command
-- that needs one. Tested by crates/infra/db/tests/step_up_tables.rs. Runs as
-- scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

-- The target of the composite foreign key: id is already unique.
ALTER TABLE shared.user_sessions
    ADD CONSTRAINT user_sessions_id_user_unique UNIQUE (id, user_id);

CREATE TABLE shared.session_step_ups (
    id            uuid PRIMARY KEY,
    user_id       uuid NOT NULL,
    session_id    uuid NOT NULL,
    stepped_up_at timestamptz NOT NULL,
    expires_at    timestamptz NOT NULL,
    FOREIGN KEY (session_id, user_id) REFERENCES shared.user_sessions (id, user_id),
    CHECK (expires_at > stepped_up_at AND expires_at <= stepped_up_at + interval '15 minutes')
);

CREATE INDEX session_step_ups_session ON shared.session_step_ups (session_id, expires_at);

ALTER TABLE shared.session_step_ups ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.session_step_ups FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON shared.session_step_ups TO shared_producer;
CREATE POLICY own_user ON shared.session_step_ups TO shared_producer
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid)
    WITH CHECK (user_id = nullif(current_setting('app.user_id', true), '')::uuid);

-- ---------------------------------------------------------------------------
-- session_step_up_v1: the context user's step-ups, for the domains whose
-- commands need one (organization: promotions to Owner or Finance; workflow:
-- deciding them). A command checks its own session's row is unexpired.
-- ---------------------------------------------------------------------------

GRANT SELECT ON shared.session_step_ups TO shared_contract;
CREATE POLICY contract_read ON shared.session_step_ups FOR SELECT TO shared_contract
    USING (user_id = nullif(current_setting('app.user_id', true), '')::uuid);

CREATE VIEW shared.session_step_up_v1 WITH (security_barrier) AS
    SELECT s.session_id, s.user_id, s.expires_at
    FROM shared.session_step_ups s
    WHERE s.user_id = nullif(current_setting('app.user_id', true), '')::uuid;

GRANT SELECT ON shared.session_step_up_v1 TO organization_producer, workflow_producer;

ALTER VIEW shared.session_step_up_v1 OWNER TO shared_contract;
