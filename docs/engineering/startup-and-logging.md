# Startup, shutdown, logging and tracing

Moved out of CLAUDE.md on 27 Dec 2026, word for word. Read it before touching a binary's `main`, configuration or telemetry, or adding log events.

## Startup sequence

Every binary's `main` is synchronous and does exactly this:

```rust
const SERVICE: Service = Service { name: "scanpay-api", version: env!("CARGO_PKG_VERSION") };
let (config, telemetry) = match scanpay_telemetry::start(SERVICE, ApiConfig::from_env) { … };
scanpay_telemetry::run(telemetry, run(config))
```

1. **Load `./.env`** (working directory only; parent directories are never searched). A missing file is normal. A malformed or unreadable one is a configuration problem: dotenvy stops at the bad line, so later variables would silently go unset. Its problem is held, not lost, until logging exists.
2. **Install logging once** from `RUST_LOG`, `LOG_FORMAT` and `OTEL_EXPORTER_OTLP_ENDPOINT`. There is no bootstrap logger and no reinstall: nothing is logged before this point, and `tracing` allows one global subscriber. Then log `starting` with the service name and version.
3. **Build config** (`Env` → `ApiConfig`, `DbConfig`).
4. **Any problem from 1–3** (including invalid logging settings): log each one as an `error`, exit 1.
5. **Async work**, inside `scanpay_telemetry::run`, which builds the runtime. Each binary wraps its work in `scanpay_db::with_pool`, which connects, runs it, and closes the pool on every path:
   - `api`: connect (refuse a superuser or BYPASSRLS role, always) → refuse a role that owns, or is a member of a role that owns, a schema or table (ADR-017) → check the schema is current → bind → serve.
   - `worker`: connect → the same ownership check → check the schema → deliver due outbox events to their consumers until shutdown, finishing the event in hand (jobs, once they exist).
   - `migrate`: connect → apply forward-only migrations → exit.
6. **Shutdown:** Ctrl-C or SIGTERM stops new connections, in-flight requests finish, the pool closes, the runtime stops, and only then is telemetry dropped, flushing exported spans outside the runtime. Do not leave an outbox row half-dispatched on a normal shutdown. Every step is bounded, so the whole sequence fits inside the usual 30 s before SIGKILL: in-flight requests 15 s (then dropped), pool close 3 s, runtime stop 2 s, span flush 5 s. A dropped request's open transaction is rolled back by PostgreSQL; its outcome is unknown to the caller, who retries with the same idempotency key.

Migrations are applied only by `apps/migrate`. The API and worker refuse to start if any embedded migration is not applied, failed part-way, or was changed after it was applied; a database with migrations the build does not know is newer than the build and only warned about. `migrate` creates sqlx's bookkeeping table `public._sqlx_migrations` on first run; it is not a domain table. Build commit and time join `Service` once CI supplies them.

## Logging and tracing

- Output goes through `tracing` only; `print!`/`eprint!` are denied by workspace lints. Libraries emit events; only `scanpay-telemetry` decides where they go.
- Spans record chosen fields only (`#[instrument(skip_all)]` or `info_span!` with explicit fields). Never put secrets, tokens, OTPs, PINs or personal data (phone numbers, names) in fields or messages.
- HTTP requests carry an `x-request-id` on an `http.request` span (method, path, `request_id`); never log headers or bodies. Each request span is a trace root, so every request is its own trace; the process-long `service` span covers only startup, the binary's own work and shutdown. A caller's id is kept only if it is a single header of 1–128 characters from `[A-Za-z0-9._-]`; otherwise it is replaced with a new UUID, so a caller cannot inject newlines or bulk into every log line.
- Audit records go to the `shared` audit table, not to logs. Logs are not evidence. A future `security` target is for genuine security signals (authentication failures, role escalation, RLS violations), never a substitute for the audit table (R9).
- Database connection failures are logged by kind and SQLSTATE only (e.g. 28P01 wrong password), never the server's message, which names the user.
- Pure validators in `crates/types` are not instrumented: hot paths, and their inputs are personal data.
- OpenTelemetry (05 §1): spans are exported over OTLP/HTTP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (`http://` or `https://`), with `service.name` and `service.version`; nothing is exported otherwise. The value is trimmed and validated at startup and passed to the exporter explicitly (`<endpoint>/v1/traces`), so it never reads a different raw value; `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` is refused if set. Which collector is a deployment decision. Span fields leave the process when export is on, so the no-secrets, no-personal-data rule applies to them too.

### Defaults, filtering and formats

- **`RUST_LOG` default when unset:** `info,sqlx=warn,hyper=warn,tower=warn,tower_http=info`. `tower_http=info` is required, not redundant: directive targets match by plain string prefix, so `tower=warn` alone would also silence request logs (tested in `scanpay-telemetry`). Production must not default to `debug` or `trace`.
- **Targets are module paths.** Per-crate filtering is done with directives, e.g. `RUST_LOG=info,scanpay_payments=debug,scanpay_workflow=info`. No separate logger objects and no per-crate subscribers; target filtering replaces the "sub-logger" pattern. Pre-MVP no extra targets exist because no domain crate has logic yet; once they do, per-crate directives are the intended way to raise detail.
- **`LOG_FORMAT` values:** `text` (default when unset) or `json`. Production must set `LOG_FORMAT=json` explicitly. Any other value is a configuration problem: the binary logs it and exits 1, as for an invalid `RUST_LOG`.
- **No field values in messages that duplicate span fields.** Redaction is the emitter's responsibility; the subscriber does not redact.

### Trace and event conventions

- **Commands** emit `info!` with `command_key`, `aggregate_id`, `organization_id` (id only, not name) and `outcome`. Business refusals are `info!` with `refusal = <code>`; unexpected errors are `error!`.
- **State transitions** emit `info!` with `from`, `to`, and the aggregate id. No payloads.
- **Provider calls** are spans named `provider.<provider>.<operation>` carrying `provider`, `operation`, `idempotency_key`. No request or response bodies, no phone numbers, no MSISDNs.
- **Detailed flow inside a domain** uses `trace!` (or a `debug!` for branch-level decisions worth keeping at info+ in local runs). Hot paths do not emit per-item events at `info`.
- **HTTP request spans** are named `http.request` and carry `method`, `path` and `request_id` (the `x-request-id` value). The command span carries the command key, so logs join to the idempotency record.
- **Callback and polling paths** must not log per-attempt at `info`. Use `debug!`/`trace!` for retries and duplicate callbacks; R6 (harmless duplicates) is exactly the case where noisy logs would otherwise drown the signal.
- **Sampling/rate limiting:** none by default. If a path is too noisy, lower its target to `debug`; do not add a bespoke sampler.
