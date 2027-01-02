-- Slice 2d (decided by Mwapsam 27 Dec 2026): a branch has a phone and an
-- address, both optional, which its receipts carry. The Owner changes them;
-- ScanPay staff may record the first branch's when they register a business,
-- and the founding claim copies them for the owner to check, because the
-- claimant is not a member yet and can't read the branch.
--
-- Also shared.receipt_shop_v1, the contract view retail reads when it issues a
-- receipt: each branch's business name (the trading name, else the legal
-- one), TPIN, phone and address, in the session's organization only.
--
-- Existing branches and claims have neither. Tested by
-- crates/infra/db/tests/branch_tables.rs.
-- Runs as scanpay_migrator, whose sessions act as scanpay_owner.

DO $guard$
BEGIN
    IF current_user <> 'scanpay_owner' THEN
        RAISE EXCEPTION 'migrations run as scanpay_migrator, acting as scanpay_owner (ADR-017); current role is %', current_user;
    END IF;
END
$guard$;

ALTER TABLE shared.branches
    ADD COLUMN phone text CHECK (phone ~ '^\+[1-9][0-9]{7,14}$'),
    ADD COLUMN address text
        CHECK (char_length(address) BETWEEN 1 AND 200 AND address = btrim(address)
               AND address !~ '[[:cntrl:]]');

GRANT UPDATE (phone, address) ON shared.branches TO shared_producer;

ALTER TABLE shared.founding_claims
    ADD COLUMN branch_phone text CHECK (branch_phone ~ '^\+[1-9][0-9]{7,14}$'),
    ADD COLUMN branch_address text
        CHECK (char_length(branch_address) BETWEEN 1 AND 200
               AND branch_address = btrim(branch_address)
               AND branch_address !~ '[[:cntrl:]]');

-- As in 20261228000001, with the two new columns among those that never
-- change (the producer is granted no update of them either).
CREATE OR REPLACE FUNCTION shared.founding_claims_transition() RETURNS trigger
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
        NEW.tpin, NEW.product, NEW.created_by_user_id, NEW.created_at, NEW.expires_at,
        NEW.branch_phone, NEW.branch_address)
       IS DISTINCT FROM
       (OLD.id, OLD.organization_id, OLD.phone_e164, OLD.legal_name, OLD.trading_name,
        OLD.tpin, OLD.product, OLD.created_by_user_id, OLD.created_at, OLD.expires_at,
        OLD.branch_phone, OLD.branch_address)
    THEN
        RAISE EXCEPTION 'only a founding claim''s ending changes' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END
$function$;

CREATE VIEW shared.receipt_shop_v1 WITH (security_barrier) AS
    SELECT b.id AS branch_id, b.organization_id,
           coalesce(o.trading_name, o.legal_name) AS business_name,
           o.tpin, b.phone AS branch_phone, b.address AS branch_address
    FROM shared.branches b
    JOIN shared.organizations o ON o.id = b.organization_id
    WHERE b.organization_id = nullif(current_setting('app.organization_id', true), '')::uuid;

GRANT SELECT ON shared.receipt_shop_v1 TO retail_producer;

ALTER VIEW shared.receipt_shop_v1 OWNER TO shared_contract;
