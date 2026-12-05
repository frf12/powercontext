---
title: "RFC 0000: Stateless context checks without credentials"
description: "Revises RFC 2086 to remove the reused-context credential and its time-to-live, replacing the correlated two-phase context check with stateless input and output privacy scans."
---

- Proposal Name: `stateless_context_check`
- Start Date: 2026-12-05
- RFC PR: [oceanbase/powercontext#0000](https://github.com/oceanbase/powercontext/pull/0000)
- Tracking Issue: [oceanbase/powercontext#3047](https://github.com/oceanbase/powercontext/issues/3047)

# Summary

This RFC revises [RFC 2086](2086-core-inference-gates-and-optional-gateway.md) to remove the reused-context
credential and its five-minute time-to-live. It replaces the credential-correlated `context/check` operation with two
stateless, point-in-time privacy scans, and treats an injected recalled-context block as a conversation snapshot with
the same freshness semantics as a tool result. The four privacy-governance tiers (`disabled`, `shadow`, `advisory`,
`enforcing`) remain unchanged from RFC 2086.

The Gateway keeps its two-phase admission: it still checks the final request before sending it and checks the raw
response before releasing it. It simply no longer binds the release phase to the send phase, and no longer issues,
carries, or revalidates any reuse proof.

# Motivation

Issue #3047 is a lifecycle gap, not a provider-latency problem. A reused recalled-context proof can be valid at
`before_send` and expire while the provider is generating; Core then withholds the completed, possibly-billed answer
and the Gateway returns HTTP 409 `context-refresh-required`. Ordinary tool loops have no safe way to cross that expiry.

The credential machinery introduced by RFC 2086 does two jobs, and both are unnecessary:

- It **correlates** the release phase with the send phase through a `request_binding`.
- It **revalidates** a replayed recalled block so Core can prove the block is still "fresh" and was genuinely
  Core-assembled.

**Freshness is a false property.** Model context is append-only: once a block has been tokenized it cannot be un-seen,
and the model reuses it exactly as it reuses a tool result that it read several turns earlier. Withholding the next
response cannot repair an answer that was already computed against that snapshot; it only punishes the honest path that
kept calling back into Core. An injected recall block should therefore be treated as a snapshot with the same semantics
as a tool result, and re-assembled only at the next context boundary.

**Provenance verification does not defend against an adversarial boundary.** A malicious caller that can reach the
upstream model simply skips the check and talks to the provider directly, so the credential never runs. The binding only
guards the honest-but-buggy case, which a contract and regression test covers more cheaply than an authenticated
envelope. Burdening every honest request with a check that cannot stop a malicious one is not a valid security boundary.

Removing the credential eliminates the time-to-live, the expiry race, and the entire refresh-recovery surface that grew
around it. The failure reported in #3047 disappears because there is nothing left to expire.

# Guide-level explanation

## Privacy tiers

The privacy policy keeps RFC 2086's four governance tiers, unchanged. The tiers describe how the two checkpoint scans
behave; none of them issues, carries, or revalidates a context credential or a time-to-live.

- `disabled` — no interception at the model boundary.
- `shadow` — observe at the two checkpoints without blocking.
- `advisory` — observe at the two checkpoints without blocking.
- `enforcing` — block or withhold at the two checkpoints; content leaves only after an allow.

The exact `shadow`/`advisory` distinction remains the policy-governance concern owned by RFC 2086 and is not changed
here. For this RFC, only `enforcing` blocks or withholds.

**`disabled`.** The Gateway performs its own authorization and recall, assembles context, sends the request, and
passes the model's answer or tool call straight to the host:

1. A new user request arrives; the Gateway performs required permission checks.
2. The Gateway asks Core to recall and assemble context.
3. The Gateway sends the request to the model.
4. The model returns an answer or a tool call; the Gateway passes it directly to the host.
5. The host runs the tool and calls the model again, or a new user question restarts step 1.

**`shadow`, `advisory`, `enforcing`.** The Gateway runs the same two stateless scans through Core around the model
call; only `enforcing` turns an adverse verdict into a block or withhold:

1. A new user request arrives; the Gateway performs required permission checks.
2. The Gateway asks Core to recall and assemble context.
3. The Gateway submits the assembled context to Core for an input scan.
4. The Gateway sends the request to the model.
5. The model returns an answer or a tool call; the Gateway submits the output to Core for an output scan.
6. The Gateway passes the result directly to the host.
7. The host runs the tool and calls the model again, or a new user question restarts step 1.

`disabled` means no interception: bytes may leave the trusted boundary unimpeded. The other tiers scan the actual
request and actual raw response under current policy at the moment they are about to move, and only `enforcing` blocks
or withholds. No tier issues, carries, or revalidates any credential, and no tier has a credential time-to-live.

## How to think about injected context

An injected recalled-context block is a **tool result**. The model has already read it, and it reuses that text for the
rest of the loop without re-reading the source, exactly as it reuses code it read through a tool earlier. Freshness is
therefore not a property the release phase can or should maintain. A context block is rebuilt only when the next recall
boundary runs, not when the model is mid-generation.

## What users observe

- No more HTTP 409 `context-refresh-required` in the middle of a loop, and no "retry after generation" ambiguity.
- Recalled context is stable across the tool continuations of one turn; it changes only at the next prepare.
- `enforcing` deployments block or withhold before sending and before release; `shadow` and `advisory` observe without
  blocking; `disabled` has no interception.

# Reference-level explanation

## Contract changes

### Context preparation

`POST /v1/context/prepare` drops the opt-in `include_reuse` field and the
`prepared-context-with-reuse.v1` envelope. The result returns to the strict four-field prepared-context shape.

```json
{
  "scope_id": "project:powercontext",
  "query": "Fix the API client",
  "max_bytes": 8000,
  "include_code": false
}
```

```json
{
  "schema": "powercontext.prepared-context.v1",
  "status": "ready",
  "content": "Context",
  "content_bytes": 7
}
```

No `reuse` member, `expires_at`, `constraints`, or `binding` is returned.

### Check phase: before send

`POST /v1/context/check` with `phase: "before_send"` keeps `scope_id`, `target_profile`, and `payload`, and drops
`prepared_contexts`.

```json
{
  "scope_id": "project:powercontext",
  "phase": "before_send",
  "target_profile": "coding-default",
  "payload": {
    "schema": "powercontext.model-json-payload.v1",
    "headers": {"content-type": "application/json"},
    "body": "<complete final provider request JSON>"
  }
}
```

An allowed result keeps `schema`, `phase`, `decision`, `reason_codes`, `coverage`, and `policy_version`, and drops
`valid_until`, `correlate_until`, `binding`, `target_endpoint`, and `target_protocol`.

```json
{
  "schema": "powercontext.context-check.v1",
  "phase": "before_send",
  "decision": "allow",
  "reason_codes": [],
  "coverage": {"profile": "text-and-tools.v1", "complete": true},
  "policy_version": "privacy.v1"
}
```

The input scan is the existing whole-payload inspection, unchanged in algorithm: it scans the actual bytes under current
policy. It no longer locates injected blocks, verifies their provenance, or validates a binding.

### Check phase: before release

`POST /v1/context/check` with `phase: "before_release"` keeps `scope_id`, `target_profile`, `payload`, `completion`,
and optional `upstream_payload`, and drops `request_binding`.

```json
{
  "scope_id": "project:powercontext",
  "phase": "before_release",
  "target_profile": "coding-default",
  "payload": {
    "schema": "powercontext.model-json-payload.v1",
    "headers": {"content-type": "application/json"},
    "body": "<complete raw provider response JSON>"
  },
  "completion": "complete",
  "upstream_payload": {"content_type": "application/json", "body": "<raw upstream body>"}
}
```

The release scan is the existing raw-output inspection. It evaluates the response bytes under current policy and, when
enforcing, runs the existing upstream carrier check. It no longer correlates the response to the sent request and no
longer revalidates any retained context proof.

## Gateway executor

- The replay cache retains a recalled block keyed by conversation anchor and reuses it for the tool continuations of
  that turn. It stores the block text only and drops the `binding` field; retention is bounded by entry count, anchors
  per conversation, and a five-minute local cache window, none of which is an authorization constraint or a credential
  expiry.
- The admission record drops `binding` and `valid_until`. The unrelated monotonic request deadline remains the bound on
  local work and is not an authorization constraint.
- The release path drops the carried `request_binding`. Release is an independent scan of the response bytes.
- Under `disabled` the Gateway skips both check phases entirely. Under `shadow`, `advisory`, and `enforcing` it runs
  both stateless phases, and only `enforcing` blocks or withholds.
- The `context-refresh-required` code, its HTTP 409 "retryable" classification, and the associated refresh-and-reprepare
  branch are removed. A withheld result is no longer described as retryable-by-refresh.

## Removed surfaces

- The reuse envelope `prepared-context-with-reuse.v1` and the `include_reuse` option.
- Reuse-proof issuance and revalidation, including the dependency snapshot comparison and the explanation machinery in
  `context_reuse.py`.
- The `BindingCodec` issue and open of the `context-check` and `context-reuse` envelopes in `context_check.py`,
  `context_reuse.py`, and their wiring.
- The `prepared_contexts` check input with `PreparedContextLocation` / `ModelJsonTextLocation`, and the requirement
  that every injected marker be covered by a binding. The
  `BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1` marker remains a rendering convention only.
- `request_binding`, `prepared_bindings`, `valid_until`, `correlate_until`, and the check-result `binding`.
- The Gateway DTO and executor fields that carried the binding, the admission deadline derived from it, and the release
  correlation.
- The capability fields `reuse_versions` and `reuse_families`, and the binding-related limits `binding_bytes`,
  `prepared_contexts`, `dependencies`, `send_seconds`, and `correlate_seconds`.
- The privileged `X-PowerContext-Resolve-Target` request header and the branch that disclosed `target_endpoint` and
  `target_protocol`.
- The unwired `pc_gateway_core::replay_epoch` correlation module, its example, its contract test, and the
  corresponding `gateway/README.md` section.
- The `pc_gateway_types::time` RFC3339 parser, which existed only to read the removed `valid_until` and
  `correlate_until` values.

## Invariants preserved and changed

| Concern | Result |
| --- | --- |
| Two-phase gating: a block sends zero bytes and a withhold releases nothing | Preserved |
| Policy lives in Core; the Gateway only executes a verdict | Preserved |
| Deterministic-failure-only retry; no automatic resend after uncertainty | Preserved |
| Upstream credentials remain server-side only | Preserved |
| Release phase must carry the send phase's binding | Removed |
| Recalled context must be revalidated for freshness at release | Removed |
| Injected context must be provenance-verified against a binding | Removed |

The prevailing invariant "the release call must carry the binding the send phase returned" is replaced by: each check
phase is a stateless scan of the bytes it guards, and the release phase does not cite the send phase.

# Drawbacks

- A long or active tool loop can keep answering on context whose underlying evidence changed mid-loop. This is the same
  behavior as a stale tool result and is accepted as a snapshot semantics, not forgotten, not a regression.
- Core no longer distinguishes a recalled block from host-authored text, and no longer verifies that a
  `historical-data` block was Core-assembled. The caller is trusted, and all bytes are scanned regardless of origin.
- `disabled` is a first-class tier with no interception. A deployment that selects it accepts that nothing is blocked
  or withheld at the model boundary.
- The reuse envelope and several check fields have shipped and are removed, which is a breaking contract change:
  request-side legacy fields are accepted and ignored during a deprecation window, while response-side fields are
  removed outright.

# Rationale and alternatives

This design removes the stateful credential rather than layering more behavior onto it, which is the only change that
eliminates the expiry race at its root.

Considered and rejected:

- **Reserve lifetime before handoff.** Refuse to send when the reuse proof has too little remaining time, and
  re-prepare. This is a heuristic with no defined recovery contract, and it can change the injected bytes mid-loop.
- **Reauthorize the completed result without a time-to-live.** Keep the credential but exempt its expiry at release.
  This preserves a freshness property that this RFC argues does not exist, and keeps the credential surface.
- **Add an explicit re-authorization protocol.** More round trips and a new host recovery contract for a non-property.

Not doing this leaves #3047 open, and every subsequent fix continues to accumulate against a credential whose two jobs
are unnecessary.

# Prior art

RFC 2086 introduced the reuse proof and the correlated check that this RFC retires. RFC 2199 defines the Gateway that
consumes both phases. RFC 1435 proposed explainable reuse receipts. The snapshot mental model is the existing and
accepted behavior of tool results, which are read once and reused without revalidation.

# Decisions

- **Breaking version and boundary.** The removal is a breaking contract change. The request-side legacy fields
  `include_reuse`, `prepared_contexts`, and `request_binding` are accepted and ignored during a deprecation window.
  The response-side surfaces — the reuse envelope, `binding`, `valid_until`, `correlate_until`, `target_endpoint`,
  `target_protocol` — and the capability fields `reuse_versions` / `reuse_families` with the binding-related limits
  are removed outright, so an old client that depends on them fails closed instead of silently misbehaving.
- **Replay-epoch scope.** The unwired replay-epoch correlation module is in scope for this RFC and is removed with
  its example, contract test, and `gateway/README.md` section. The related replay/session lifecycle work stays out of
  scope as future work.

# Future possibilities

If freshness or provenance ever becomes a genuine, narrowly-justified requirement, reintroduce only the minimal
mechanism for that requirement, as an explicit opt-in, rather than a universal credential. Streaming release and more
carriers remain independent future work and are unaffected by this change.
