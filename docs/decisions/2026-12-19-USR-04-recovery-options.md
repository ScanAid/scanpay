# Decision pack: USR-04 account recovery, session revocation and security notifications

- **Status:** **Open, revision 2 (19 Dec 2026).** Revision 1 was reviewed by Mwapsam the same day. Accepted in principle: the 24-hour hold, fresh-signature approval from an existing device, and lockouts in the API rather than by SMS. Four changes required (held devices can't transact; trusted-device notifications; the support-check deviation kept unresolved; session types defined separately), plus a no-trusted-device recovery path. This revision makes those changes. Nothing in it is Accepted until Mwapsam accepts the revised policy.
- **Implementation is blocked** until three things happen: this policy is accepted, the support-check question in §8 is resolved by its owners, and the shared-domain migration passes condition 8 (self-review, Mwapsam's approval, green CI, register entry). No migration is written into `migrations/` or applied anywhere before then.
- **Owners:** Mwapsam as product owner and, while solo, engineering lead; security is the usual co-owner (05 §4: "proposals to confirm with security before G0 passes"). The independent review before G1 may reopen any item.
- **Sources:** 01 USR-04; 05 §4 "Credentials and recovery" (a G0 control) and "Authentication and account-recovery protocol (P0-6)"; migration `20261217000011` (`user_credentials`, `user_sessions`); 00 v1.3 (checked, see §8).

---

## Where things stand

- **Signing in on a new device is the same as enrolling.** A phone OTP plus a new device key gives that device a full session at once. Sessions on the user's other devices are untouched, and nobody is told.
- **So a stolen or swapped SIM is a full takeover**, with no delay and no trace the real user can see.
- **A returning device can't sign in with its key.** Every sign-in is by OTP and registers a new key, because challenge-signature sign-in on a registered device is not built (05 §4). This matters below: without it, every returning user would look like a new device.
- **Members can't end their own sessions.** Only cashier sessions can be revoked.
- **There's no push channel.** SMS (Africa's Talking) is the only way to reach a user outside the API.

---

## 1. Four kinds of session and credential

Recovery and revocation act on each of these separately. Today the first three are all "the user's"; the fourth belongs to the organization.

| Kind | What it is | Today's table | Who it belongs to |
| --- | --- | --- | --- |
| **Account session** | A user's signed-in session on one device: access token plus a rotating refresh family | `shared.user_sessions` | The user |
| **Trusted device** | A user's device key. **New: each has a trust state:** `trusted` (the user's first device, or approved) or `pending` (signed in by OTP while the user has another trusted device; §2) | `shared.user_credentials` (state column added) | The user |
| **Cashier session** | A member operating one till terminal, started with that member's account session and the terminal's signed challenge | `shared.cashier_sessions` | The member, on the organization's till |
| **Till device** | The terminal's own enrolled key, which proves the hardware | retail devices (`POST /v1/devices`) | The organization |

**Rules between them:**

1. An account session belongs to exactly one device key, and it is only as trusted as that key. A session on a `pending` key is a **pending session** (§3).
2. A cashier session can be started only from a full session on a `trusted` key. **New:** the cashier session records which account session started it, so revoking that account session can end it too.
3. Revoking a device key revokes every account session on it, and every cashier session started from those sessions. It never touches another user's sessions, or the till device.
4. Revoking a till device (organization command, already built) ends every cashier session on that terminal, whoever started it, and nothing else.
5. Recovery and compromise handling (§5, §7) act only on the affected user's keys and sessions. Other cashiers on the same terminal keep their sessions.

---

## 2. When a sign-in is held

| Case | Result |
| --- | --- |
| The user has no device key yet (new user) | The new key is `trusted`; full session, as today |
| The user signs in on a device whose key is already registered | Challenge-signature sign-in with that key (**new**, required by this policy, listed in 05 §4 as not built); no OTP, no hold |
| The user signs in by OTP and already has at least one `trusted`, unrevoked key | The new key is `pending` and the session is pending. **The 24-hour hold starts** (accepted) |
| The user signs in by OTP and every key they had is revoked | Treated as the first device, since revoking was deliberate (for example, they signed out of their last device) |

The hold length is configuration, default 24 hours, with a test proving the default.

---

## 3. What a pending session can do (required change 1)

**A pending session can only see its own status and finish or abandon approval.** Everything else is refused with a new code, `403 session_pending`, stored like any refusal.

| Allowed | Refused (examples, not exhaustive) |
| --- | --- |
| `GET /v1/me/sign-in` (**new**): this sign-in's state, when the hold ends, and what to do next | Sales, tenders, voids, refunds, reprints and receipt reads |
| `POST /v1/sessions/refresh`, so a pending session survives the hold | Starting a cashier session, opening or closing a till session |
| `DELETE /v1/sessions/current`: abandon this sign-in (revokes the pending key) | Team, role and invitation changes, including accepting an invitation |
| Starting the no-trusted-device recovery (§5) from this session | Enrolling or revoking devices; revoking or listing other sessions |
| | Any business or staff read: products, sales, members, tills, approvals, cashier sessions |
| | `select_organization`: a pending session isn't bound to any organization |

Refusal is the default: a new endpoint is refused for pending sessions unless it is added to the allowed list on purpose. A test sends every documented operation as a pending session, the same pattern as the cross-tenant suite.

**The hold ending does not grant access by itself** (required change 1). After 24 hours a pending sign-in is in one of three states:

- **Approved** from a trusted device during or after the hold (§4): the key becomes `trusted` and the session full. This is the primary route.
- **Cancelled** by a trusted device: the pending key and its sessions are revoked.
- **Still pending:** it stays pending. The user must get approval, or start the no-trusted-device recovery (§5), which has its own checks. It never becomes full just because time passed.

---

## 4. Approval from a trusted device

Accepted in revision 1: the trusted device requests a challenge and signs it with its device key (step-up, as till devices already do). An access token alone can't approve. Approval and cancellation are each audited (R9) with both device ids.

`GET /v1/me/sign-ins` (**new**) lists the user's pending sign-ins for a trusted device; `POST /v1/me/sign-ins/{id}/approve` and `/cancel` act on one.

---

## 5. Recovery with no trusted device available (required addition 6)

For a user whose trusted devices are lost or broken. It is a **separate, higher-risk process**, never a side effect of an OTP sign-in. It starts from a pending session with an explicit request (`POST /v1/me/recovery`), and completes only through one of the approved fallbacks below.

**Fallback options:**

| Option | Summary | Recommendation |
| --- | --- | --- |
| **(a) Peer approval inside the business** | After the 24-hour hold, another active member with authority over the user's role approves with their own fresh signature: an Owner for an Owner, an Owner or Manager for Manager, Finance, Cashier or Viewer (DEC-31's `team.manage` and `team.manage_staff`). Approvers can't approve their own recovery (R7). If the user belongs to several organizations, a peer in each organization approves for that organization's access only | **Yes, as the Phase 1 fallback.** It's a second person who knows the user, with a device they already trust |
| (b) OTP plus a longer wait | A 72-hour wait, a second OTP at the end, then completion | **No as a standing fallback.** It is OTP-only recovery with a delay, which the review ruled out unless explicitly approved. Kept here so the choice is visible |
| (c) Scanpay support check | A Scanpay operator verifies the user (05 §4) | Required by 05 §4 but **not available in Phase 1** (§8) |

**Safe default until §8 is resolved:** only (a) is built. A user with no trusted device and no peer approver, typically a **sole Owner who lost their only phone**, can't recover their account in Phase 1. Their business keeps running, because cashiers' own sessions are untouched (§1), but nobody can change the team or devices until §8 is decided. This cost is stated plainly so it is decided on purpose.

**Abuse controls for recovery:**

1. One recovery in progress per user; a new request replaces nothing and is refused `409 recovery_in_progress`.
2. At most 3 recovery requests per user in 30 days, and requests count against the per-phone and per-address sign-in limits already in force.
3. Any trusted device of the user can cancel it, and **using any trusted device of the user cancels it automatically**: a device that still works isn't lost, so approval (§4) is the route instead.
4. Peer approval needs a fresh signature, can't be given by the recovering user, and is audited with the approver, reason and both device ids.
5. On completion: the user's other keys are revoked, with their account sessions and the cashier sessions those started (§1, rule 3), since they are presumed lost. The recovered session then holds the **held commands** below for a further 72 hours.
6. Notifications at start, at each approval, on cancellation and on completion (§6), to every remaining trusted device and by SMS.

**Held commands after recovery (72 hours):** team changes, including role changes and removing or suspending an Owner; enrolling or revoking till devices; and starting another user's recovery approval. Selling and reading work. This limits what an intruder who gets through a peer's approval can do before the real user notices.

---

## 6. Security notifications (required change 2)

**Trusted devices first, SMS as a supplement.**

| Channel | What | Recommendation |
| --- | --- | --- |
| **Security-event feed** (**new**) | `GET /v1/me/security-events`: new sign-ins (pending or first device), approvals, cancellations, recovery start, approvals and completion, refresh-token reuse, OTP lockouts. Each event has an acknowledged flag | **Yes.** It's the trusted-device channel available today |
| **Alert header** (**new**) | Every response to a trusted device's session carries `x-security-alert: 1` while it has unacknowledged events, so any request from the app surfaces them, not only a feed poll | **Yes.** Costs nothing, and clients can't miss an alert while the app is in use |
| **Push** | Real-time alert to a trusted device | **Later.** Needs the push provider decision and the notifications domain (deferred). The feed and header stay the contract; push becomes one more delivery |
| **SMS** | Account changes: new sign-ins, approvals, cancellations, recovery events, token reuse. Not lockouts (accepted: an attacker could trigger them at will, at Scanpay's cost) | **Yes, as the supplement** |

Clients must check the feed on launch and while open (05 §4 client networking requirements gets one line). The limit is stated: until push exists, a trusted device learns of an attack only when its app is used.

Events are written in the same transaction as the change; the SMS goes through the outbox and a worker consumer, so a slow gateway never delays a sign-in. Messages carry no code, token or device detail beyond a coarse description.

**Refresh-token reuse** (required change 2):

1. The whole refresh family is revoked (built today).
2. **New:** the device key that family belonged to is set back to `pending`. Its next sign-in needs approval from another trusted device, or counts as the first device if it was the user's only one.
3. **New:** the event goes to every trusted device's feed and header, and by SMS.

---

## 7. Signing out and revocation

- `GET /v1/me/sessions`: the user's account sessions and keys, each with its trust state.
- `DELETE /v1/sessions/{id}`: end one of your own account sessions, from a full session on a trusted key. Cashier sessions started from it end too (§1, rule 2).
- `DELETE /v1/sessions/current`: sign out here; revokes this device's key (05 §4 "Logout").
- `DELETE /v1/me/devices/{id}`: revoke one of your own keys, with a fresh signature from another trusted key.
- Revocation is immediate: the next request with a revoked access token gets `401`.

---

## 8. The support check: unresolved governing-policy decision (required change 3)

**What the documents say:**

- **05 §4**, "Credentials and recovery", a **G0 control**: recovery "requires verified number plus a support check and revokes all sessions". The P0-6 protocol adds Support-role rules and, for merchant owners, "ops verification against KYC records".
- **00 v1.3** (checked 19 Dec 2026): it has **no rule on account recovery, devices, OTP or support checks**. Its related rules are R7 (authorization is server-side) and its readiness item that authentication, authorization and tenant isolation have test evidence. So 00 doesn't settle this, and no 00 change is needed for it. The governing requirement is 05 §4 itself, owned by the engineering lead with security. If you read 00 differently, the pack is held until that's settled.

**The deviation:** Phase 1 can't meet the support check as written, because there's no support role, no operations console (ADR-016 Open) and no KYC record to check against.

**This pack does not accept a permanent exception.** It records the deviation as **Open**, with these options for its owners:

| Option | Meaning |
| --- | --- |
| (i) Time-bound exception | 05 §4 records that until a support role and console exist, recovery is peer approval only (§5 (a)); a user with no trusted device and no peer can't recover. The exception ends at a named gate (proposed: before any merchant pilot, G1), when either the support check exists or the policy is revisited |
| (ii) Build the support check in Phase 1 | An operator identity, an audited operator endpoint and a second-person rule (05: support never skips the wait). This is a design of its own, tied to ADR-016 |
| (iii) Amend 05 §4 permanently | Replace the support check with peer approval. Not recommended: merchant owners with no peer would never be recoverable |

Until it's decided: G0 can't pass with this control open, since 05 §4 lists it as a G0 control. The G0 tracker shows it as Open, and the build follows the safe default in §5 (peer approval only), behind configuration, with a test proving the default (OPEN-CODE).

---

## 9. What gets built once accepted

Listed so the size is visible:

- One shared migration: a trust state on `user_credentials`; pending sign-ins and recoveries; security events; and the account session that started each cashier session.
- Challenge-signature sign-in on a registered device.
- The endpoints in §3–§7.
- The pending-session suite: every documented operation refused for a pending session except the allowed list.
- The outbox consumer for SMS.
- Amendments to 05 §4, 01 USR-04's note, 06's decision log, the G0 tracker and `CLAUDE.md`.

---

## Decisions needed

| # | Question | Proposed |
| --- | --- | --- |
| 1 | Four kinds of session and credential, and the rules between them (§1) | As written |
| 2 | When a sign-in is held, including device-key sign-in for returning devices (§2) | As written |
| 3 | Pending sessions: status and approval only; the hold ending never grants access (§3) | As written |
| 4 | No-trusted-device recovery: peer approval as the only Phase 1 fallback, with the abuse controls and 72-hour held commands (§5) | (a), with the controls |
| 5 | Notifications: feed and alert header first, SMS as supplement; push later; token reuse sets the key back to pending (§6) | As written |
| 6 | The support check (§8) | **Open** for its owners: (i), (ii) or (iii). Proposed: (i), ending before the merchant pilot |
