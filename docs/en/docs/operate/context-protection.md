---
title: Context preparation and stateless privacy checks
description: Prepare context once, then scan the exact final request and response bytes under current authorization.
---

# Context preparation and stateless privacy checks

Prepare context, then scan the exact bytes of each final model request and each complete response before they move. Configure a target and privacy mode using [Inference privacy protection](inference-protection.md). Callers that require complete privacy checks must use enforcing mode. The caller owns model execution and delivery; a check does not execute a model or authorize spending.

Before upgrading a Server with this API, follow the [coordinated SDK/CLI upgrade requirements](../get-started/install-and-run.md#update-or-replace-an-installation). This release removes capability fields and check-result fields that older clients read, so upgrade the Server and its clients together.

## Prepare context

`POST /v1/context/prepare` returns `schema`, `status`, `content`, and `content_bytes`:

```json
{
  "schema": "powercontext.prepared-context.v1",
  "status": "ready",
  "content": "<complete prepared historical context>",
  "content_bytes": 38
}
```

Add `include_code: true` to include code evidence from the Scope's code index. Add `include_receipt: true` to
request a bounded, content-free preparation receipt; the receipt is included in `context.receipt` and does not
change the injected content.

The angle-bracket values and byte count above are documentation examples, not a runtime masking format. Use the
exact returned content. The Python client returns `PreparedContext`; in process, use
`runtime.context.for_scope(scope_id).prepare(request)`. Embedded applications supply their own current
authorization context.

The result is a snapshot. It carries no credential, no time-to-live, and no reuse proof, and Core does not record or
revalidate the dependencies of what it recalled. A caller may keep one prepared block for the tool continuations of a
single turn and inject the same text again; the block changes only at the next preparation. There is no stored prompt
or response cache.

## Check the actual final payload

Call `POST /v1/context/check`, operation `check_context`, at two distinct points:

1. `before_send`: after native provider rendering and cache settings, before writing any model request.
2. `before_release`: after collecting the complete raw response, before exposing content, tool arguments, or errors; the request declares `completion: "complete"`.

Both use root `scope_id`, current authentication/delegation, and current Scope/resource authorization.
`scope.read` does not grant model spending or tool execution. Request fields cannot turn off deployment policy.

Each phase is a stateless, point-in-time privacy scan of the bytes it guards. The release phase does not cite the
send phase: Core issues, carries, and revalidates no credential, binding, deadline, or correlation window, and a
decision about one payload never authorizes another.

The versioned JSON carrier contains the original JSON text, not a reconstructed object:

```json
{
  "scope_id": "<existing Scope>",
  "phase": "before_send",
  "target_profile": "coding",
  "payload": {
    "schema": "powercontext.model-json-payload.v1",
    "headers": {"content-type": "application/json"},
    "body": "{\"model\":\"approved-model\",\"max_tokens\":1024,\"messages\":[{\"role\":\"user\",\"content\":\"Hello\"}]}"
  }
}
```

An injected prepared block is scanned as ordinary request text. `BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1` markers
remain a rendering convention for humans and tools; Core no longer locates injected blocks, verifies their
provenance, or requires a declared byte range.

A check does not redact text or restore placeholders. A gateway must not mask an approved request or restore values
into an approved response and reuse that approval for the changed bytes. A changed payload needs its own check; this
API supplies no placeholder mapping or authorization to reverse a privacy transformation.

When response conversion changes the provider bytes, include the original response in `upstream_payload` on `before_release`. Core inspects the original JSON or Responses SSE as well as the exact final payload; the two bodies share the response byte limit. Upgrade Core before a Gateway that sends this field. Older Core versions reject it and do not authorize release.

Callers requiring complete privacy checks accept only `allow` with `coverage.complete=true`. `block` and `withhold` return HTTP
200 because a decision was made, but neither permits execution: a block sends zero bytes and a withhold releases zero
content. Invalid carriers return 422; authorization failure returns 401/403; an oversized payload returns 413. A request
that passes validation but whose bytes cannot be fully inspected, for example a body that is not valid JSON or repeats a
key, is not a request error: it is an incomplete scan, so enforcing mode returns `withhold` and the other modes return
`allow` with `coverage.complete=false`. If the
required check is unavailable, do not send or release. In `disabled`, `shadow`, and `advisory` modes, Core can return
`allow` after validating authorization, but reports `coverage.complete=false`. Disabled skips privacy inspection;
shadow and advisory observe requests without blocking and do not inspect responses. Enforcing retains request and
response enforcement. Gateway accepts incomplete privacy coverage only when its trusted Core capability discovery
explicitly reports `enforcing=false`; it still requires an allowed decision. Discovery failure does not enable this
behavior. Restart Gateway after changing the Core privacy mode to refresh its startup discovery. The reference
external executor continues to require complete privacy coverage.

The result is a one-time conclusion about the bytes that were submitted, and carries only `schema`, `phase`,
`decision`, `reason_codes`, `coverage`, and `policy_version`. `before_release` submits the complete response carrier
with `completion: "complete"`; Core scans those bytes under current policy and authorization. A decision does not
provide exactly-once execution.

The deprecated request fields `prepared_contexts` on `before_send` and `request_binding` on `before_release`, and the
deprecated prepare option `include_reuse`, are still accepted and ignored so an older caller keeps working. Responses
no longer carry `binding`, `valid_until`, `correlate_until`, `target_endpoint`, or `target_protocol`, and
`POST /v1/context/prepare` no longer returns a reuse envelope; a caller that reads those fields must be updated.

The public carrier currently supports complete JSON. With explicit `allow_streaming=true`, the local protected
transport also supports OpenAI Chat SSE with a single choice and Responses SSE ending in a successful
`response.completed` event. Other streaming profiles are withheld. It buffers and checks the complete stream before
releasing its original bytes, with byte, timeout, and concurrency limits. Do not wrap an SSE
summary in the JSON carrier and call it a complete original response. Strict buffering delays first content.

HTTP over a Unix domain socket and remote HTTP(S) use the same DTOs. UDS does not replace bearer authentication; a
Gateway client key must be distinct from its Core service credential, and one service identity does not provide
per-client Scope authorization. The reference `examples/context_protection/external_executor.py` shows how an
external executor uses these decisions to control one exact JSON request and response, including byte limits,
cancellation, and local deadlines. The execution adapter must preserve the approved bytes, honor its own deadlines,
stop on refusal, propagate cancellation, and account for uncertain/failed sends. No concrete third-party gateway
plugin or Rust gateway is installed by this feature. Core cannot prove which approved request an arbitrary external
executor actually sent. An opaque upstream gateway limits protection to the observed endpoint; it cannot prove hidden
routing, retention, account/region isolation, or internal retries.

## Boundaries and cost

Keeping one prepared block for a turn avoids repeated retrieval and assembly inside that turn; it does not create a
server-side context cache or a provider KV cache. Compare repeated preparation against an existing once-prepared
baseline before claiming task-level savings. The API verifies current authorization and scans the exact payload
bytes, but cannot prove that an external executor actually sent or released the bytes it submitted.

An allowed response is not a guarantee that the model understood its evidence or chose the correct action.
Literal template markers remain ordinary content; the API neither invents missing values nor certifies that they
are executable arguments. The application still validates the proposed action, target, and authorization before
running a tool or persisting a generated fact. Restoring a real path after a model chose the wrong operation
would not make that operation correct.
