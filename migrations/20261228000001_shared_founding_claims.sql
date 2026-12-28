-- shared.founding_claims (decided by Mwapsam 27 Dec 2026: ScanPay registers
-- businesses): a staff member with `register_business` creates the
-- organization for its owner's phone, and the claim waits for that phone to
-- sign in and accept it; accepting makes them the founding Owner (through
-- organization, on `founding_claim.accepted`). A claim ends once: accepted,
-- cancelled (with a reason; slice R2) or expired. At most one is open per
-- organization. Also the organization's TPIN, format only (10 digits), which
-- receipts will carry (slice 2d); organizations created before this have none.
--
-- The registered details the owner checks are copied onto the claim, because
-- the claimant is not a member and can't read the organization. The claimant
-- sees a claim through its own policy: pending and addressed to their own
-- verified phone, or accepted by them (so a retry replays). Tested by
-- crates/infra/db/tests/registration_tables.rs and
-- crates/domains/shared/tests/founding_claims.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE shared.organizations ADD COLUMN tpin text CHECK (tpin ~ '^[0-9]{10}$');

CREATE TABLE shared.founding_claims (
    id                 uuid PRIMARY KEY,
    organization_id    uuid NOT NULL REFERENCES shared.organizations (id),
    phone_e164         text NOT NULL CHECK (phone_e164 ~ '^\+[1-9][0-9]{7,14}$'),
    legal_name         text NOT NULL CHECK (char_length(legal_name) BETWEEN 1 AND 200),
    trading_name       text CHECK (char_length(trading_name) BETWEEN 1 AND 200),
    tpin               text NOT NULL CHECK (tpin ~ '^[0-9]{10}$'),
    product            text NOT NULL CHECK (product IN ('retail', 'restaurant', 'fuel', 'transit')),
    status             text NOT NULL CHECK (status IN ('pending', 'accepted', 'cancelled', 'expired')),
    created_by_user_id uuid NOT NULL REFERENCES shared.users (id),
    created_at         timestamptz NOT NULL,
    expires_at         timestamptz NOT NULL,
    ended_at           timestamptz,
    ended_by_user_id   uuid REFERENCES shared.users (id),
    end_reason         text CHECK (char_length(end_reason) BETWEEN 1 AND 500),
    version            integer NOT NULL CHECK (version > 0),
    CHECK (expires_at > created_at),
    CHECK ((status = 'pending') = (ended_at IS NULL)),
    CHECK ((status IN ('pending', 'expired')) = (ended_by_user_id IS NULL)),
    CHECK ((status = 'cancelled') = (end_reason IS NOT NULL))
);

CREATE UNIQUE INDEX founding_claims_one_pending
    ON shared.founding_claims (organization_id) WHERE status = 'pending';
CREATE INDEX founding_claims_by_phone
    ON shared.founding_claims (phone_e164) WHERE status = 'pending';

-- A pending claim ends once; nothing but its ending ever changes.
CREATE FUNCTION shared.founding_claims_transition() RETURNS trigger
    LANGUAGE plpgsql
    SET search_path = pg_catalog
AS $function$
BEGIN
    IF OLD.status <> 'pending' THEN
        RAISE EXCEPTION 'founding claim % has ended', OLD.id USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.status = 'pending' OR NEW.version <> OLD.version + 1 THEN
        RAISE EXCEPTION 'a founding claim ends once, moving its version by one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.id, NEW.organization_id, NEW.phone_e164, NEW.legal_name, NEW.trading_name,
        NEW.tpin, NEW.product, NEW.created_by_user_id, NEW.created_at, NEW.expires_at)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.phone_e164, OLD.legal_name, OLD.trading_name,
        OLD.tpin, OLD.product, OLD.created_by_user_id, OLD.created_at, OLD.expires_at)
    THEN
        RAISE EXCEPTION 'only a founding claim''s ending changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;
REVOKE ALL ON FUNCTION shared.founding_claims_transition() FROM PUBLIC;

CREATE TRIGGER transition BEFORE UPDATE ON shared.founding_claims
    FOR EACH ROW EXECUTE FUNCTION shared.founding_claims_transition();

ALTER TABLE shared.founding_claims ENABLE ROW LEVEL SECURITY;
ALTER TABLE shared.founding_claims FORCE ROW LEVEL SECURITY;

GRANT SELECT, INSERT ON shared.founding_claims TO shared_producer;
GRANT UPDATE (status, ended_at, ended_by_user_id, end_reason, version)
    ON shared.founding_claims TO shared_producer;

CREATE POLICY own_organization ON shared.founding_claims TO shared_producer
    USING (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid)
    WITH CHECK (organization_id = nullif(current_setting('app.organization_id', true), '')::uuid);

-- The claimant: pending claims to their own verified phone, in any
-- organization, and the ones they accepted, read only.
CREATE POLICY claimant_read ON shared.founding_claims FOR SELECT TO shared_producer
    USING ((status = 'pending'
            AND phone_e164 IN (SELECT i.value_e164 FROM shared.user_identifiers i
                               WHERE i.user_id = nullif(current_setting('app.user_id', true), '')::uuid
                                 AND i.verified_at IS NOT NULL))
           OR (status = 'accepted'
               AND ended_by_user_id = nullif(current_setting('app.user_id', true), '')::uuid));
