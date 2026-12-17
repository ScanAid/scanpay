# Payment providers

Provider integrations are **Phase 5** (POS-first decision, 15 Dec 2026). The POS must work without any provider.

**How adapters are built:**
- An adapter is built only from what is recorded here **and confirmed in writing** by the provider, never from generic documentation (05 §3).
- Each provider has its own evidence folder, its own approval decision and its own integration sub-gate (rule PROV, Proposed).

**What each provider's folder should hold:**
- The confirmed integration notes: API version, callback authentication, status query, rate limits, refunds, statements and sandbox behaviour.
- The capability matrix, including the settlement model, and the stop rules (00 §4).
- The adapter certification report, once F1–F15 have been run (05 §3).

**Confidentiality:** the provider documents received carry confidentiality clauses, so only clause-referenced summaries are kept here, not the documents themselves.

## Status (17 Dec 2026): nothing is confirmed

| Provider | Received | Notes | Confirmed |
| --- | --- | --- | --- |
| MTN | Unsigned contract template (2024); Ericsson Open API doc PA9 (platform, MTN Group internal); sandbox probe results | [contract template terms](mtn-momo/2026-12-15-contract-template-terms.md), [Open API notes](mtn-momo/2026-12-15-open-api-doc-notes.md), [probe findings](../findings/2026-12-14-momo-sandbox-probe.md) | No. V7 is Open |
| Zamtel | Agreement made out to Scanpay Payment Solutions Limited; Zamtel's execution and cl. 3.1/3.2 still to confirm | [agreement terms](zamtel-kwacha/2026-12-15-agreement-terms.md) | No. V12 and V13 are Open |
| Airtel | Nothing | — | No. V18 is Open |

Design input for Phase 5: [payment settlement design notes](../findings/2026-12-15-payment-settlement-design-notes.md).
