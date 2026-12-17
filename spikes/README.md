# Spikes (throwaway)

Pre-freeze spikes (06 §2A): code that answers questions only a build can answer, run against a **disposable** database. Nothing here is production code, nothing is reused, and no schema here is the production schema. Spikes are outside the Cargo workspace.

When a spike's questions are answered, record what was observed in `docs/findings/`, carry the consequences into the chunk draft, 05 or an ADR in `docs/adr/`, then delete the spike (06 §2A).

| Spike | Questions | Findings | Status |
| --- | --- | --- | --- |
| `postgres/` | Tenant `set_config` scope; RLS through owner-privilege contract views; PostgreSQL 17 `transaction_timeout`; SQLSTATEs as seen through SQLx; lost-connection errors | [2026-10-21-postgres-spike.md](../docs/findings/2026-10-21-postgres-spike.md) | Carried into the drafts and deleted on 22 Oct 2026; the code is in git history (commit `b94f840`) |

No spike is active. A new spike must refuse any database host other than the local machine, and drop everything it creates even when a check fails.
