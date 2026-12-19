# API latency baseline (05 §6)

Status: **measurement started, 19 Dec 2026.** No targets are set: 05 §6 sets SLOs only after baseline measurement, and choosing them is the engineering lead's decision. Nothing here is reviewed.

## What is measured

The latency of each POS operation, from sending the request to receiving the whole response, at a realistic pace: several terminals, each ringing up a cash sale every few seconds, and an owner reading the sales list. 05 §6's endpoint classes were written for payments (create, status, history, resolve); until it is revised for the POS, these are the classes measured:

| Operation | Request | Each cycle at each terminal |
| --- | --- | --- |
| `sale.create` | `POST /v1/sales` (one or two lines) | Every cycle |
| `sale.tender` | `POST /v1/sales/{id}/tenders` (cash, with change) | Every cycle |
| `receipt.read` | `GET /v1/receipts/{number}` | Every cycle |
| `receipt.reprint` | `POST /v1/receipts/{number}/reprints` | Every tenth cycle |
| `products.list` | `GET /v1/products?limit=100&active=true` (as the till) | Every tenth cycle |
| `sales.list` | `GET /v1/sales?limit=50` (as the owner) | Every 5 seconds, not per terminal |
| `setup.*` | Sign-in, tills, enrollment, cashier and till sessions, cash-up, revoking | Once per terminal, reported separately |

Throughput capacity is **not** measured. The accepted request limits (120 a minute per terminal, 1,200 per organization) cap what one organization can send, and turning them off for a test would need a setting that turns them off in production too. The tool refuses a pace above 100 a minute per terminal or 1,000 per organization, so a run measures latency, not the limiter. Capacity across many organizations is a later measurement, with several test owners.

Each run also checks the money: at the end, every till session's expected cash on the server must equal its float plus exactly the cash the run's sales took, or the run fails.

## The tool

`apps/loadgen` (a tool, not a deployed binary; the Docker image builds only `api`, `worker` and `migrate`). Its settings, its percentile calculation and its report have unit tests; the HTTP flow is exercised by running it, and every failed request is counted in the report.

Settings (`LOADGEN_*`):

| Variable | Meaning | Default |
| --- | --- | --- |
| `LOADGEN_BASE_URL` | The API, `http://` or `https://` | Required |
| `LOADGEN_PHONE`, `LOADGEN_OTP_CODE` | Sign in with a fixed code (a local API with `AUTH_LOCAL_OTP_CODE`) | — |
| `LOADGEN_REFRESH_TOKEN_FILE` | Or sign in by refreshing a session; the rotated token is written back to the file | — |
| `LOADGEN_ORGANIZATION_ID` | An organization the person owns; unset creates one (needs the worker) | Unset |
| `LOADGEN_TERMINALS` | Simulated tills, 1–20 | 4 |
| `LOADGEN_CYCLES` | Sales per terminal, 1–10,000 | 25 |
| `LOADGEN_INTERVAL_MS` | Time per cycle at a terminal, 500–600,000 | 2,000 |
| `LOADGEN_OUT` | The report | `target/perf/baseline.md` |

It creates tills `LG01`… and three products named "Load test item 1–3" if they don't exist, and reuses them on later runs. Each terminal is enrolled, gets a cashier session and a till session (float K100), and at the end its till session is closed at the expected cash, its cashier session ended and its device revoked. Tills and products stay, because the API has no way to remove them.

Run locally against a release build (API on port 3100 with `AUTH_LOCAL_OTP_CODE`, and the worker):

```sh
cargo build --release -p api -p worker -p loadgen
LOADGEN_BASE_URL=http://127.0.0.1:3100 LOADGEN_PHONE=+260970099001 LOADGEN_OTP_CODE=123456 \
  ./target/release/loadgen
```

## Results

Recorded runs follow. Each names its environment, because a laptop's figures say nothing about staging's.

### Run 1: local laptop, 19 Dec 2026 (reference only)

- **Machine:** a laptop (Intel Core i5-1335U, 8 GB), Windows 11. The API and worker are release builds; PostgreSQL 17.11 runs in Docker on the same machine. The API logs JSON at `info`.
- **Not representative of staging or production:** there is no network between client, API and database, and the laptop was also running an editor and other programs.
- **Load:** 8 terminals, 60 cash sales each, one cycle every 2.5 s, in one organization (626 requests a minute planned, under the 1,000 the tool allows).
- **Outcome:** 1,646 measured requests, none failed. Every till session's expected cash matched its float plus the cash taken, and every till session closed at its count.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 48 | 0 | 23.0 | 55.4 | 83.1 | 83.1 |
| receipt.read | 480 | 0 | 25.3 | 59.3 | 82.7 | 97.0 |
| receipt.reprint | 48 | 0 | 32.7 | 69.4 | 100.6 | 100.6 |
| sale.create | 480 | 0 | 45.2 | 81.7 | 112.1 | 137.8 |
| sale.tender | 480 | 0 | 37.7 | 85.7 | 107.9 | 134.6 |
| sales.list | 30 | 0 | 27.1 | 67.5 | 87.5 | 87.5 |
| setup.cashier_challenge | 8 | 0 | 10.3 | 20.1 | 20.1 | 20.1 |
| setup.cashier_session_end | 8 | 0 | 22.0 | 36.2 | 36.2 | 36.2 |
| setup.cashier_session_start | 8 | 0 | 33.2 | 82.9 | 82.9 | 82.9 |
| setup.device_enroll | 8 | 0 | 11.6 | 19.2 | 19.2 | 19.2 |
| setup.device_revoke | 8 | 0 | 20.7 | 40.8 | 40.8 | 40.8 |
| setup.enrollment_code | 8 | 0 | 33.8 | 56.6 | 56.6 | 56.6 |
| setup.otp_request | 1 | 0 | 57.5 | 57.5 | 57.5 | 57.5 |
| setup.otp_verify | 1 | 0 | 50.3 | 50.3 | 50.3 | 50.3 |
| setup.products_list | 1 | 0 | 31.5 | 31.5 | 31.5 | 31.5 |
| setup.till_create | 4 | 0 | 75.2 | 125.0 | 125.0 | 125.0 |
| setup.till_session_close | 8 | 0 | 23.2 | 30.9 | 30.9 | 30.9 |
| setup.till_session_current | 8 | 0 | 15.4 | 35.0 | 35.0 | 35.0 |
| setup.till_session_open | 8 | 0 | 32.9 | 53.8 | 53.8 | 53.8 |
| setup.tills_list | 1 | 0 | 31.0 | 31.0 | 31.0 | 31.0 |

An earlier run the same day (4 terminals, 25 sales each) found two faults in the tool, both fixed: it read the opening float from the wrong field, and it counted the expected "no session yet" answer as a failure. Its figures were similar.

### Still to measure

- **Staging,** from Zambia over the internet: the figure 05 §6's targets should start from. It needs the staging API redeployed with this build's rate limits and `API_TRUSTED_PROXIES` set.
- **Capacity:** several organizations at once, to find where latency starts to climb. It needs several test owners, because one organization is capped by its limits.
- **A cold start and a long run** (an hour or more), to see whether latency drifts as tables grow.
