# Branch protection for `main` (Phase 1 entry condition 8)

- **Status:** Drafted 17 Dec 2026. **Not applied.** The repository administrator applies these settings in GitHub. Nothing here is configured automatically.
- **Repository:** `Mwapsam/scanpay-backend`
- **Owner's decisions (Mwapsam, 17 Dec 2026):**
  - **Required checks:** tests, linters and security checks must all pass before a merge.
  - **No direct pushes to `main`.**
  - **AI can't commit or push.** AI tools may prepare changes in a working copy, but a person commits and pushes them. No AI tool is given a token with write access to the repository.

## 1. Ruleset for `main`

In GitHub: **Settings → Rules → Rulesets → New branch ruleset**. Name it `main`, set enforcement to **Active**, and target the default branch.

| Setting | Value | Why |
| --- | --- | --- |
| Bypass list | **Empty**, administrators included | A documented rule that admins can skip isn't enforcement |
| Restrict deletions | On | |
| Block force pushes | On | |
| Require a pull request before merging | On | No direct pushes |
| Required approvals | **0 while there is one maintainer; 1 once a second engineer joins** | GitHub never counts the author's own approval. With one maintainer, 1 would block every change. The code-owner rule below still forces a second person on database paths |
| Dismiss stale approvals when new commits are pushed | On | The approval covers the code that merges |
| Require review from Code Owners | **Off during the solo-development rule; On once a second engineer joins** | Makes `.github/CODEOWNERS` binding. With one code owner who is also the author, On would block every migration (see below) |
| Require approval of the most recent reviewable push | On once required approvals is 1 | Someone other than the last pusher approves |
| Require conversation resolution before merging | On | |
| Require status checks to pass | On, with the checks in §2 | Tests, linters and security checks must pass |
| Require branches to be up to date before merging | On | Checks run against what will actually merge |
| Require linear history | Optional | Not a control; team preference |

**While there is one engineer (the solo-development rule, 06 §2A condition 8, expiring at G1 at the latest), set "Require review from Code Owners" to Off.** GitHub never lets authors approve their own pull requests, so with one code owner who is also the author, that setting would block every migration for good. During the solo period:
- A migration's gate is its self-review checklist (`docs/engineering/migration-self-review.md`) and Mwapsam's explicit approval, recorded in the pull request. That gate is procedural; GitHub can't enforce it.
- CI does enforce two things: the real-role PostgreSQL tests, and the check that every migration file is in `docs/engineering/solo-migration-register.md`.

**When a second engineer joins:**
1. Add them as a collaborator with write access.
2. Uncomment their CODEOWNERS lines (see the OPEN note in `.github/CODEOWNERS`).
3. Set required approvals to 1, and turn "Require review from Code Owners" back On.
4. Remove the register check from CI. New migrations no longer go in the register.

The G1 independent review covers everything merged during the solo period.

**Until the ruleset is on, one thing catches a direct push:** the staging deploy refuses it (`docs/runbooks/staging-deploy.md`, 2 Jan 2027). It doesn't keep the commit off `main`.

## 2. Required status checks

These are the job names in `.github/workflows/ci.yml`. A required check must have run at least once on a pull request before GitHub offers it in the list.

| Check (job name) | What must pass |
| --- | --- |
| `fmt, clippy, test` | `cargo fmt --check`; `cargo clippy` with warnings denied; `cargo test --workspace` |
| `container` | The image builds from its pinned inputs (`Dockerfile`); the compose staging stack starts on a fresh database, `migrate` succeeds, the API answers `/health`, and the API and worker exit 0 when stopped (05 §6) |
| `security: dependencies` | `cargo deny check advisories bans sources`: no known-vulnerable crate (RustSec), no banned crate, only crates.io sources |
| `security: secrets` | gitleaks finds no secret in the change or its history |
| `migrations` (added with the first migration) | `apps/migrate` applies every migration to a fresh PostgreSQL; the role, RLS and tenant-isolation tests pass as the real roles (ADR-017; 04 §8.0.9; 05 TX-11) |

**Licence checks are Open.** `cargo deny check licenses` needs an agreed allow-list of licences (owner: engineering lead). It becomes a required check once that list is written into `deny.toml`.

## 3. Repository security settings

In GitHub: **Settings → Code security**:
- Secret scanning: on
- Push protection: on (it blocks a push that contains a recognised secret)
- Dependabot alerts: on

## 4. Verifying the settings (the evidence for condition 8)

Record each result in the readiness checklist (`docs/engineering/phase1-readiness-review-checklist.md`, §1):
1. A direct push to `main` is rejected.
2. A pull request with a failing test, a clippy warning or a failing security check can't merge.
3. A pull request that changes `migrations/` can't merge with only its author's approval.
4. An administrator can't bypass any of the above.
