-- Scanpay database role bootstrap (ADR-017 option B, accepted 17 Dec 2026).
--
-- Run as a superuser, once per cluster and again in each Scanpay database:
-- locally by ops/postgres/initdb/10-scanpay-roles.sh, on servers by
-- docs/runbooks/database-roles.md. Idempotent: running it again changes
-- nothing that is already correct.
--
-- Never run by a migration: CREATE ROLE is cluster-wide and needs CREATEROLE,
-- which scanpay_migrator must not hold (ADR-017 A5). Sets no passwords; the
-- caller does that for the three login roles.

DO $bootstrap$
DECLARE
    domains constant text[] := ARRAY[
        'shared', 'organization', 'workflow', 'messaging', 'commerce',
        'payments', 'retail', 'finance', 'notifications', 'support'
    ];
    -- NOLOGIN: the owners, per-domain producer and contract roles, and the
    -- shared platform roles (A2 authentication lookups; A3 workers).
    internal_roles text[] := ARRAY[
        'scanpay_owner', 'scanpay_ledger',
        'shared_auth', 'shared_dispatcher', 'shared_job_runner'
    ];
    login_roles constant text[] := ARRAY['scanpay_app', 'scanpay_worker', 'scanpay_migrator'];
    domain text;
    role_name text;
BEGIN
    FOREACH domain IN ARRAY domains LOOP
        internal_roles := internal_roles || (domain || '_producer') || (domain || '_contract');
    END LOOP;

    FOREACH role_name IN ARRAY internal_roles LOOP
        IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = role_name) THEN
            EXECUTE format('CREATE ROLE %I NOLOGIN', role_name);
        END IF;
        EXECUTE format(
            'ALTER ROLE %I NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEROLE NOCREATEDB NOREPLICATION',
            role_name);
    END LOOP;

    FOREACH role_name IN ARRAY login_roles LOOP
        IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = role_name) THEN
            EXECUTE format('CREATE ROLE %I LOGIN', role_name);
        END IF;
        EXECUTE format(
            'ALTER ROLE %I LOGIN NOSUPERUSER NOBYPASSRLS NOCREATEROLE NOCREATEDB NOREPLICATION',
            role_name);
    END LOOP;

    -- The API and the worker hold no privileges of their own: each
    -- transaction runs SET LOCAL ROLE <domain>_producer (05 TX-4).
    FOREACH domain IN ARRAY domains LOOP
        EXECUTE format('GRANT %I TO scanpay_app WITH INHERIT FALSE, SET TRUE', domain || '_producer');
        EXECUTE format('GRANT %I TO scanpay_worker WITH INHERIT FALSE, SET TRUE', domain || '_producer');
    END LOOP;
    GRANT shared_dispatcher, shared_job_runner TO scanpay_worker WITH INHERIT FALSE, SET TRUE;

    -- Migrations run as scanpay_owner, so every object they create is owned
    -- by it and never by a role a running service uses (00 §5).
    GRANT scanpay_owner, scanpay_ledger TO scanpay_migrator WITH INHERIT TRUE, SET TRUE;
    ALTER ROLE scanpay_migrator SET role = 'scanpay_owner';

    -- Each domain's contract views are owned by its contract role (ADR-017
    -- option B). The owner may only SET ROLE to it, which is what
    -- ALTER VIEW ... OWNER TO needs; it inherits nothing from it, and no
    -- runtime role reaches it (owner, 17 Dec 2026).
    FOREACH domain IN ARRAY domains LOOP
        EXECUTE format('GRANT %I TO scanpay_owner WITH INHERIT FALSE, SET TRUE', domain || '_contract');
    END LOOP;
    -- The same for shared_auth, which owns the authentication lookup
    -- functions (A2).
    GRANT shared_auth TO scanpay_owner WITH INHERIT FALSE, SET TRUE;

    -- This database: only the login roles connect; only the owner creates
    -- schemas.
    EXECUTE format('REVOKE ALL ON DATABASE %I FROM PUBLIC', current_database());
    EXECUTE format('GRANT CONNECT ON DATABASE %I TO scanpay_app, scanpay_worker, scanpay_migrator',
        current_database());
    EXECUTE format('GRANT CREATE ON DATABASE %I TO scanpay_owner', current_database());
END
$bootstrap$;

-- sqlx keeps its bookkeeping table in public (CLAUDE.md, startup sequence):
-- the owner writes it while migrating, and the API and worker read it to
-- check that the schema is current. Nothing else lives in public.
GRANT CREATE ON SCHEMA public TO scanpay_owner;
ALTER DEFAULT PRIVILEGES FOR ROLE scanpay_owner IN SCHEMA public
    GRANT SELECT ON TABLES TO scanpay_app, scanpay_worker;
-- A database migrated before this bootstrap has the table already, owned by
-- whoever ran migrate then.
DO $sqlx$
BEGIN
    IF to_regclass('public._sqlx_migrations') IS NOT NULL THEN
        ALTER TABLE public._sqlx_migrations OWNER TO scanpay_owner;
        GRANT SELECT ON TABLE public._sqlx_migrations TO scanpay_app, scanpay_worker;
    END IF;
END
$sqlx$;
