# ADR-008: Hosting provider and region

- **Status:** Decided, 28 Dec 2026, by Mwapsam (product owner), deciding directly. It replaces "Selected — Infratel Zambia, confirmation pending" (05 §7)
- **Owner:** Engineering lead, with operations
- **Decision deadline or gate:** G0 (the staging environment "on the confirmed host", 06 §4) and before production architecture approval (06 §6)
- **Date:** 18 Oct 2026 (GD-4, selected); decided 28 Dec 2026

## Context

- GD-4 (18 Oct 2026, 06 decision log) selected Infratel Zambia "subject to confirmation".
- 05 §6 and 06 §2 and §6 carried the host as Selected, with written confirmation still pending.
- Staging already runs on that host: Docker Compose `--profile staging` (API, worker, migrate, PostgreSQL), served at `https://scanpayzambia.com` behind Cloudflare (`docs/engineering/g0-staging-run-2026-12-19.md`).
- Backups, point-in-time recovery, the restore drill (G1 criterion 5) and the deploy method were all waiting on this decision (`docs/engineering/g1-closure-report-2026-12-27.md` §6).
- ADR-013 (decided 21 Oct 2026) makes PostgreSQL self-managed by Scanpay on whatever host is chosen.

## Options

- **A. Infratel Zambia for staging and production.** This is the host staging already runs on. Data stays in Zambia, and the database is ours to run (ADR-013).
- **B. Infratel Zambia for staging only.** Production stays Selected until Infratel's written confirmation arrives. Pilot planning would keep an open hosting question.
- **C. Another provider.** Nothing in 00–06 proposes one, and the staging work done so far would have to be moved.

## Decision

**A: Infratel Zambia hosts staging and production, in Zambia,** on the host staging runs on today. The name of the data centre site is not recorded here.

## Consequences

**What this decision doesn't settle.** Infratel's written confirmation of the arrangement, data locations, network and physical security, and the disaster-recovery site, with proposed RPO and RTO (06 §2, "Infratel confirmation"), is still owed. That is **evidence for this decision**, not a condition on it. If what it says conflicts with this ADR, the ADR reopens.

**Operations:**
- PostgreSQL backups, WAL archiving and point-in-time recovery are built on this host (ADR-013). The restore runbook and drill are next (G1 criterion 5). This decision unblocks them; it doesn't do them.
- **Staging deploys:** `.github/workflows/deploy.yml` with `ops/deploy/staging.sh` (`docs/runbooks/staging-deploy.md`). Its status stays Proposed until a run on staging is recorded.
- **Production deploys:** the method isn't decided. 05 §6 asks for blue-green or rolling deploys, which the staging script doesn't do.

**Documents updated together:** 05 §6 and §7, 06 §2 and §6 (the register and the decision log), CLAUDE.md, `docs/engineering/g0-evidence.md`, `docs/engineering/g1-evidence.md` and `docs/runbooks/staging-deploy.md`.
