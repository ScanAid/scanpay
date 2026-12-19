# API latency baseline (05 §6)

Status: **staging baseline passed, accepted by Mwapsam (engineering lead) on 19 Dec 2026**, with provisional latency targets (below). Nothing here is independently reviewed. The baseline shows that the tested workload runs correctly under the tested conditions; it does not show Scanpay's maximum capacity.

## Provisional latency targets (decided 19 Dec 2026)

Set by Mwapsam as engineering lead from Run 2's end-to-end figures, with room for network variation. They are **end-to-end operational targets** measured at the client, network included, not claims about server processing time. Review them once measurements from real POS devices on representative networks exist.

| Operation | p95 target | p99 target |
| --- | ---: | ---: |
| Create a sale (`POST /v1/sales`) | ≤ 750 ms | ≤ 1,200 ms |
| Tender (`POST /v1/sales/{id}/tenders`) | ≤ 750 ms | ≤ 1,200 ms |
| Read a receipt (`GET /v1/receipts/{number}`) | ≤ 750 ms | ≤ 1,200 ms |
| Owner's sales list (`GET /v1/sales`) | ≤ 900 ms | ≤ 1,500 ms |

Run 2 is inside every target. Nothing checks these targets automatically yet: no alert or CI gate uses them.

## Workstreams

| Workstream | Decision (Mwapsam, 19 Dec 2026) |
| --- | --- |
| Staging baseline | Passed |
| Latency targets | Set provisionally |
| Owner sales-list investigation | Open; cause found the same day (see Run 2), closing it is the engineering lead's call |
| Capacity across several organizations | Deferred: a separate performance milestone, not blocking G0 |
| Long-duration endurance test | Deferred |
| POS network-condition testing (real devices, mobile networks) | Deferred |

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

### Run 2: staging, 19 Dec 2026

- **Target:** https://scanpayzambia.com, the staging API (Docker Compose `--profile staging`) behind Cloudflare, after the deploy with the request limits.
- **Client:** loadgen's release build on the developer's laptop, over the internet. Cloudflare answered from its Johannesburg edge (`cf-ray` ending `JNB`).
- **Sign-in:** the "Kabwe Mart (E2E test)" Owner's refresh token, so no SMS codes were sent. The run added tills `LG01`–`LG04` and three "Load test item" products to that organization; they can't be removed.
- **Load:** 4 terminals, 60 cash sales each, one cycle every 2.5 s (319 requests a minute planned for the organization, 77 per terminal).
- **Outcome:** 844 measured requests in 152.5 s, none failed and none refused by a limit. Every till session's expected cash matched its float plus the cash taken, and every till session closed at its count.

| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| products.list | 24 | 0 | 309.2 | 506.9 | 715.3 | 715.3 |
| receipt.read | 240 | 0 | 306.1 | 411.4 | 491.6 | 832.4 |
| receipt.reprint | 24 | 0 | 308.9 | 397.8 | 399.2 | 399.2 |
| sale.create | 240 | 0 | 318.3 | 439.6 | 567.5 | 654.0 |
| sale.tender | 240 | 0 | 307.7 | 406.2 | 414.2 | 508.1 |
| sales.list | 30 | 0 | 474.7 | 595.3 | 604.7 | 604.7 |
| setup.cashier_challenge | 4 | 0 | 279.6 | 293.0 | 293.0 | 293.0 |
| setup.cashier_session_end | 4 | 0 | 307.7 | 322.0 | 322.0 | 322.0 |
| setup.cashier_session_start | 4 | 0 | 279.7 | 305.6 | 305.6 | 305.6 |
| setup.device_enroll | 4 | 0 | 281.9 | 301.5 | 301.5 | 301.5 |
| setup.device_revoke | 4 | 0 | 314.8 | 425.5 | 425.5 | 425.5 |
| setup.enrollment_code | 4 | 0 | 277.3 | 294.0 | 294.0 | 294.0 |
| setup.product_create | 3 | 0 | 304.9 | 324.0 | 324.0 | 324.0 |
| setup.products_list | 1 | 0 | 302.3 | 302.3 | 302.3 | 302.3 |
| setup.refresh | 1 | 0 | 929.0 | 929.0 | 929.0 | 929.0 |
| setup.till_create | 4 | 0 | 291.4 | 309.4 | 309.4 | 309.4 |
| setup.till_session_close | 4 | 0 | 306.0 | 409.3 | 409.3 | 409.3 |
| setup.till_session_current | 4 | 0 | 303.2 | 409.5 | 409.5 | 409.5 |
| setup.till_session_open | 4 | 0 | 286.8 | 405.9 | 405.9 | 405.9 |
| setup.tills_list | 1 | 0 | 278.3 | 278.3 | 278.3 | 278.3 |

**Reading it:**

- **The network is most of every figure.** Right after the run, `GET /health`, which does no database work, took 268–361 ms on a reused connection in 8 of 9 requests (median 293 ms; one took 672 ms). So roughly 290 ms of each figure is the round trip through Cloudflare to the server, and the rest, the server's share plus jitter, is 13–25 ms at p50 for sales, tenders, receipts and the product list. The floor is not split further: where the server is hosted (ADR-008) and the path from Cloudflare to it aren't recorded here.
- **A new connection costs more:** about 0.2 s to connect and 0.2 s more for TLS, so a terminal that reconnects for each request would see roughly 0.4 s more. loadgen reuses connections, as a client should.
- **`sales.list` stands out:** about 180 ms above the floor at p50, against 13–25 ms for the other requests; locally its p50 was 27 ms. **Cause, found the same day: response size, because loadgen doesn't ask for compression, not the server.** See "Owner sales-list investigation" below.
- **`setup.refresh` (929 ms)** is one request, and it includes opening the connection.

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

### Owner sales-list investigation (19 Dec 2026)

Asked for by Mwapsam: find where the extra time comes from before optimising anything. Findings, all against staging with the Owner's token:

1. **Idle, the list is as fast as any other read.** On a reused connection, with gzip asked for, `GET /v1/sales` took about 300–345 ms at every page size (1, 10, 50 and 200 sales), in line with `/health` and the receipt read. So the query and the page size do not make the server slow.
2. **Under load, the server still answers it fast.** During a second, shorter load run (4 terminals, 24 sales each; 355 requests, none failed), a separate client sent the owner's list and a receipt read every 1.3 s. Their median time to first byte was 310 ms and 308 ms. In the same run, loadgen's own `sales.list` p50 was 506 ms again.
3. **Uncompressed size explains loadgen's figure.** Cloudflare compresses a response only when the client asks (`Accept-Encoding`), and loadgen's HTTP client (`reqwest` without its `gzip` feature) didn't ask during Runs 1 and 2. Medians on a reused connection, idle:

   | Page | gzip: bytes | gzip: total | uncompressed: bytes | uncompressed: total |
   | --- | ---: | ---: | ---: | ---: |
   | 1 sale | 235 | 395 ms | 356 | 363 ms |
   | 50 sales (the default page) | 1,604 | 373 ms | 14,664 | 495 ms |
   | 200 sales | 5,647 | 322 ms | 58,464 | 686 ms |

   A 15 KB uncompressed page needs more round trips to arrive than a 1.6 KB one; the other reads' answers are under 400 bytes either way.

**Ruled out:** the query plan (the keyset uses `pos_sales_newest (organization_id, created_at DESC, id DESC)`; the receipt-number subquery uses the unique `(organization_id, sale_id)` index), extra queries for owner permissions (the same member path serves the fast idle and under-load reads), and serialization (the server's time to first byte doesn't grow with page size). `EXPLAIN` wasn't run on staging's database: there is no access to it from here, and the timings don't call for it.

**What follows:** no server change. Clients must ask for compression (05 §4, client networking requirements). loadgen asks for gzip from 19 Dec 2026, after this investigation (test `the_client_asks_for_gzip_and_decodes_it`), so later runs measure what a real client sees. Runs 1 and 2 were measured without it: Run 2's `sales.list` figures overstate a real client's time by about 120 ms at the default page; the other operations' answers are under 400 bytes, so their figures are unaffected. A new staging run would give the corrected `sales.list` figure.

### Still to measure (deferred, 19 Dec 2026)

- **Staging from a phone network:** Run 2 came from a laptop's connection; a till on a mobile network will see a different floor.
- **Capacity:** several organizations at once, to find where latency starts to climb. It needs several test owners, because one organization is capped by its limits.
- **A cold start and a long run** (an hour or more), to see whether latency drifts as tables grow.
