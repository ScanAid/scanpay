# MTN: contract template, summary of terms (15 Dec 2026)

**Source:** MTN Mobile Money Limited, "Collection and Disbursement Services Contract" template (2024). It is **unsigned** and the client fields are blank.

**Evidence status:** template only. It is not a contract with Scanpay and not a confirmation of anything.

**Confidentiality:** the template has a confidentiality clause (cl. 8), so this note gives clause-referenced summaries only. The full text is not stored in the repo.

**Relevance:** Phase 5 input (see `docs/findings/2026-12-15-payment-settlement-design-notes.md`).

## What the template states

| Clause | Summary |
| --- | --- |
| cl. 1.1–1.2 | The service lets the client collect payments for **its own** bills and services into a Collections Account |
| Annex 2, Annex 4 | EFT settlement to the client's bank account, **net** of commissions, on the next business day (weekends and holidays roll forward) |
| Annex 4 | Fees: collection 2.5%; USSD channel +0.25%; disbursement 1%; customer bill-payment fee K1–K5 by band |
| cl. 7.1 | Tariffs may change |
| cl. 4.4 | Wallet holding limits apply |
| cl. 6.1.4–6.1.5 | AML/CFT duties; the client must reverse unauthorised transactions; records kept 7 years |
| cl. 3.1 | Integration to be completed within 45 days |
| cl. 12.1 | No subcontracting or assignment without consent |
| cl. 16 | Termination on 30 days' notice |
| Recitals | MTN Mobile Money Limited states it holds a payment systems licence under the National Payment Systems Act (stated, not independently verified) |

## Evidence boundary: what it does **not** establish

- **Multi-merchant use.** No permission to collect for third-party merchants: the scope is the client's own bills, and cl. 12.1 bars subcontracting.
- **Disbursement.** No disbursement procedure, and nothing on how the disbursement wallet is funded.
- **Commission timing.** It doesn't say whether commission is debited in real time or netted at settlement (V11).
- **Account names.** "Bill", "Settlement" and "Collections" account naming is inconsistent.
- **Scanpay's own regulatory status.**

## Questions for MTN Zambia (V7, V9, V11)

1. Will MTN approve multi-merchant collection and disbursement in writing (a rider)?
2. Please provide the Transaction Manual and the signed contract.
3. How is the disbursement wallet funded, and which wallet is debited the disbursement fee?
4. Is commission debited in real time, or netted at settlement?
5. Please provide the statement formats and their item-level detail.
