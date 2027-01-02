# Staging deploy (`deploy.yml`)

**Status: Proposed (28 Dec 2026), not yet run.** It scripts the safe manual deploy in `docs/engineering/staging-verification-checklist.md` §A and the G1 closure report §6. Its first run on staging is the rehearsal `deploy-order.md` still owes. The host is decided: Infratel Zambia (ADR-008, 28 Dec 2026). This workflow targets the staging host there (Docker Compose `--profile staging` at `scanpayzambia.com`). It deploys staging only; the production deploy method isn't decided.

## What runs

`.github/workflows/deploy.yml` runs in either of two cases:

- `CI` passes on a push to `main`;
- someone starts it by hand with a commit on `main` whose CI passed. Leave the commit empty to deploy the head of `main`.

Each run:

1. It waits for approval in the `staging` environment. That approval is the per-deploy approval the checklist asks for.
2. It checks that the commit is on `main`, that CI passed for it on a push, and that it came through a merged pull request (see "Direct pushes are refused" below).
3. It copies `ops/deploy/staging.sh` from the commit being deployed to the host and runs it there over SSH. If the output lacks the deploy record, the job fails, so a script that stops early can't pass. Until 31 Dec 2026 the script went over SSH's standard input, and every run stopped silently after the database dump while reporting success. The script takes these steps on the host:
   1. **Preflight checks.** The host's `.env` exists and sets `SCANPAY_ENV=staging`, `LOG_FORMAT=json` and a non-empty `API_TRUSTED_PROXIES`. No values are printed. The tracked checkout on the host has no local changes.
   2. **Checkout.** It checks out the commit, detached, and confirms the commit is on `origin/main`.
   3. **Build.** It builds the image as `scanpay:<first 12 characters of the SHA>`. The previous image keeps its own tag, so a rollback image exists.
   4. **Dump.** It runs `pg_dump` to `~/scanpay-backups/pre-deploy-<time>-<sha>.dump` on the host (`SCANPAY_BACKUP_DIR` overrides the folder). If the dump fails or is empty, the deploy stops before anything changes.
   5. **Stop workers, and the API if a migration is waiting.** It stops every worker and confirms none is running. If the checkout holds a migration the database doesn't have, it stops the API too, since an older API can fail on a newer schema; staging answers nothing until step 8. With none waiting, the API keeps serving until it is replaced. The script does this on every deploy, whatever the migrations, so it never depends on someone reading the list correctly.
   6. **Migrate.** It runs `migrate`.
      - If `migrate` fails and applied nothing, the script restarts the previous worker and API and the deploy fails. It knows the previous version even if an earlier failed deploy left its API stopped. It restarts that version only if it was serving when this deploy began, or its commit holds every migration the database has; otherwise both are left **stopped**, and the message says nothing was applied.
      - If it applied some migrations before failing, the worker and the API are left **stopped** and the deploy fails. Fix forward, or restore the dump with Mwapsam's approval.
   7. **New worker.** It starts the new worker and checks that the worker is still running, with no restarts, after 10 s. If not, the new API is started all the same, so sales go on, and then the deploy fails: events wait for a worker.
   8. **New API.** It starts the new API and waits for `/health`.
4. It runs the smoke suite against `STAGING_BASE_URL`.
5. It writes the deploy record to the run summary. The record holds the commit, the image, the previous commit and image, where the dump is, when the worker stopped and started, and the migrations applied. The log and smoke report are kept as the run's artifact.

## Direct pushes are refused

Added 2 Jan 2027, at Mwapsam's request, after commits pushed straight to `main` deployed without review. Before it touches the host, a run asks GitHub about the commit and every commit on `main` since `REVIEWED_UP_TO` in `deploy.yml` (`ops/deploy/merged-only.sh`). Each must be the merge or squash commit of a pull request merged into `main`. Otherwise the run fails and names the commits. If GitHub doesn't answer, it fails too.

- **After a direct push, later merges are refused as well,** because deploying them would carry the unreviewed commit. Have the pushed commits reviewed, then move `REVIEWED_UP_TO` to the last of them in a pull request that links the review.
- **Use "Create a merge commit" or "Squash and merge".** "Rebase and merge" with more than one commit is refused.
- **It can't undo what is already out.** `REVIEWED_UP_TO` starts at `9a38d58`, the last direct push before the rule. That commit and the five before it still need a review after the fact.
- **It isn't a substitute for the settings on GitHub.** It doesn't check that anyone reviewed the pull request, and someone who can push to `main` can change this check too. The ruleset (`docs/engineering/branch-protection.md`) and the `staging` reviewer are what stop that.

## What stays manual

- Copying the dump off the host.
- Any post-deploy step `deploy-order.md` names for the migrations applied, for example rebuilding report days or resetting an outbox event. Its "do not create an organization / ask for a ticket refund / rebuild until…" rules are met once the run has finished.
- Old dumps and images are never deleted.
- Rolling back. A manual run with an older merge commit deploys that code over the current schema. The API refuses a schema that is behind it but only warns about one that is ahead (`deploy-order.md`), so roll back only when no migration has been applied since that commit.

## One-time setup (a person with admin rights)

On GitHub (Settings → Environments → **New environment** `staging`):

- **Required reviewers:** Mwapsam. Without this, a green CI on `main` deploys with no approval.
- **Deployment branches:** `main` only.
- **Secrets:**
  - `STAGING_SSH_KEY`, the private half of a new key used only for deploying;
  - `STAGING_SSH_KNOWN_HOSTS`, the host's key line, taken from the host itself (`ssh-keyscan` output checked against `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` run on the host).
- **Variables:**
  - `STAGING_SSH_HOST` and `STAGING_SSH_USER`;
  - `STAGING_SSH_PORT`, optional, default 22;
  - `STAGING_DEPLOY_DIR`, the compose directory (a clone of this repository holding `.env`);
  - `STAGING_BASE_URL`, `https://scanpayzambia.com`.

On the host:

- A deploy user in the `docker` group whose `~/.ssh/authorized_keys` holds the deploy key's public half. The workflow copies the script to `/tmp` with `scp`, then runs it with `bash`, so a `command=` restriction would have to allow both. Restricting the key further is a follow-up.
- `git fetch origin main` works for that user in `STAGING_DEPLOY_DIR`. The repository is read with the host's own credential, never with the GitHub secret.
- `curl` is installed.
- `.env` sets `POS_RECORDED_TENDERS=true` (Mwapsam, 2 Jan 2027, staging only). A person adds the line, then recreates the API (`docker compose --profile staging up -d --no-deps api`) or lets the next deploy do it. The preflight doesn't check it: without the line, recorded and split tenders stay off. Steps and record: `docs/engineering/staging-verification-checklist.md`, V5 and section C.

Record the setup, including who holds the deploy key, in `docs/engineering/secret-rotation-record.md`.
