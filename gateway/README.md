# PowerContext Rust Gateway

The optional Rust Gateway adds PowerContext recall and conversation capture to OpenAI-compatible model traffic. PowerContext Core decides whether a request may be sent and whether its response may be released. See [RFC 2199](../docs/en/rfcs/2199-powercontext-gateway.md) for the design.

The Gateway is a stable optional component in PowerContext 1.6.0. Its opt-in prefix extraction can reduce uncached input cost for memory generation by reusing the Agent conversation cache. Actual savings depend on provider cache hits and the size of the retained prefix; see the [release notes](../release/notes/powercontext-v1.6.0.md) for configuration and compatibility.

## Model traffic

The Gateway serves `/gateway/v1/chat/completions` and `/gateway/v1/responses`. Core checks the final request before each send. With protection `disabled`, a non-enforcing Core can grant `early_release: true` for that send. For `stream: true`, the Gateway can then forward native HTTP 200 SSE as it arrives. API-key Chat Completions supports early delivery even with older Core versions. When Core advertises `context_protection.limits.gateway_managed_response=true`, this also covers native Chat from Copilot, Grok, Qwen and Kimi, and native Responses with an API key or a Codex, Kimi or Copilot subscription.

When startup discovery confirms a non-enforcing Core with `gateway_managed_response=true`, the Gateway sends `X-PowerContext-Gateway-Finalization: true` on `before_send`. Only a `disabled` Core can allow the attempt with both `early_release: true` and `gateway_finalization: true`. The Gateway then skips `before_release` for streamed and buffered replies. It uses the final response for optional turn capture. Every retry needs a fresh grant. Without this delegation, the Gateway still submits the complete reply to `before_release`.

Non-streaming requests, JSON fallback, provider errors and conversions such as Grok tool-name restoration wait for the complete reply. For a streaming Responses client, the Gateway replays an approved JSON reply as SSE. Upstream error statuses are preserved. See [streamed replies](../docs/en/docs/operate/deploy-server.md#streamed-replies).

Requests with uncertain delivery are not automatically resent. When Core is unreachable, the default is to pause model traffic. `PC_GATEWAY_DEGRADE=passthrough` allows marked passthrough only in deployments where Core protection permits it.

The default upstream uses the same API format as the client. [Subscription adapters](SUBSCRIPTIONS.md) provide channel-specific conversions. The Gateway does not serve the Anthropic Messages API.

For eligible Codex subscription streams the Gateway accepts full HTTP requests, keeps a WebSocket to the provider and returns SSE. Core checks the complete rendered history on each send. Only a matching continuation on the same connection can replace that history with a response ID and the new input items. Set `PC_GATEWAY_CODEX_WEBSOCKET=off` to use HTTP upstream. See [Codex continuations](SUBSCRIPTIONS.md#codex-continuations).

Blocked calls return HTTP 403. Withheld calls return HTTP 400 unless the executor marks them retryable, in which case they return HTTP 409. Currently, only a nonempty reason list containing exclusively `context-refresh-required` is retryable. Admission expiry also returns HTTP 409. A retry after upstream generation may spend provider quota again.
A Core check rejection with HTTP 400 or 422, its error envelope and a request-level reason code returns HTTP 400 with `{"decision":"gate_rejected","code":...,"reason_codes":[...]}` and is not retryable. Authentication failures (401/403), timeouts (408), throttling (429), conflicts (409), capacity rejections (413), a rejected body that stalls past 2 seconds or exceeds 8 KiB (status-only), 5xx, an unreachable Core and a malformed verdict stay on the retryable HTTP 503 `gate_paused` path.

## Observability

Scrape OpenMetrics at `/gateway/metrics` or at `/metrics` in standalone mode. Set `PC_GATEWAY_OTLP=on`
and configure the OTLP/HTTP endpoint to export sampled model-call traces. The reference Compose stack
includes a Gateway scrape job and Grafana dashboard when configured with a Model Gateway target.
See the [reference stack setup](../docs/en/docs/operate/reference-observability-stack.md#observe-an-existing-model-gateway).

## Memory

In a combined UDS deployment, recall injection is enabled by default for requests with a conversation ID. The Gateway prepares context once per new user message and reuses it for tool continuations in that turn. Core verifies the injected text and its binding. Empty or failed preparation leaves the request uninjected.

Use `X-PowerContext-Conversation-ID` to identify a conversation. The Gateway also recognizes client session headers from OpenCode, Codex and translated Claude Code traffic. A host that sends non-conversation model requests, such as a compaction or branch summary, can mark one with `X-PowerContext-Turn: internal`; the gateway then skips preparation, injection, replay, steering and capture for that request while still running the before-send check, and does not forward the header upstream. Only a single, case-insensitive `internal` is accepted; an empty, repeated or other value is rejected with `400 invalid_turn_header`. Without a valid header, eligible full-history requests get a process-local identity for preparation replay from their opening messages. See [context injection settings](../docs/en/docs/operate/deploy-server.md#gateway-context-injection) for header precedence and fallback behavior. Standalone deployments require `PC_GATEWAY_INJECTION=on` to enable injection.

The Gateway classifies each request tail as `user_turn`, `tool_continuation`, `assistant_only` or `empty`, and records it in call evidence and debug logs. Responses items are classified by their own role and type rather than the verbatim carrier. Every kind other than `user_turn` reuses the turn's prepared block when a replay entry exists and otherwise skips preparation and replay.

Send `X-PowerContext-Scope-ID` on Chat or Responses requests to select the Scope for recall, Core checks and capture. Requests without the header use `PC_GATEWAY_DEFAULT_SCOPE`. Core applies its access rules using the Gateway's Core credentials. See [request Scope settings](../docs/en/docs/operate/deploy-server.md#gateway-request-scope).

Set `PC_GATEWAY_SEDIMENT=on` to capture completed user turns as Sources for later extraction. Capture excludes injected context and provider reasoning ciphertext. Tool continuations remain open until the final response. Long turns are split into Sources, and Core stores all parts in one batch. With a trusted conversation ID, captures share a turn digest and include a digest of the ordered normalized Source parts in their Source IDs. Distinct terminal records are stored independently; identical normalized parts are idempotent even when provider response IDs or usage change. Existing Sources remain unchanged, and a repeated capture under the former turn-only ID creates a new Source. Capture requires a Core that supports batch capture. Capture failure does not prevent response delivery. Blocked and degraded turns are not captured.

For Chat Completions, capture requires a terminal finish reason for the primary choice. A tool call keeps the turn open. The streaming client receives the original events.

For supported upstreams, prefix extraction is enabled by default. Set `PC_GATEWAY_PREFIX_EXTRACTION=off` to disable it. Prefix reuse requires an authorized, captured turn with a trusted conversation ID. Chat also requires one nonempty assistant text choice ending in `stop`. A live Chat reply assembled into final JSON can qualify under the same conditions. With a subscription this applies to `codex` only, on a Core confirmed as non-enforcing; the extraction requests use the subscription account. Traffic of the other subscriptions uses normal extraction. Capture remains opt-in. Core also needs its gateway callback URL and generation model configured. With that URL configured, the Server defaults to `one_pass` unless a processing mode was explicitly supplied; `POWERCONTEXT_SERVER_RUNTIME_ATOMIC_MEMORY_PROCESSING_MODE=per_candidate` retains the previous mode. Both processing modes can reuse an eligible agent prefix when estimated cheaper, with normal extraction as the fallback. See [prefix extraction settings](../docs/en/docs/operate/deploy-server.md#memory-extraction-over-the-cached-prefix).

Set `PC_GATEWAY_CONTEXT_DISAMBIGUATION=on` to enable one gated auxiliary model call before context preparation on eligible new user turns. It can skip recall or supply a self-contained query from the request history. The option defaults to off and applies to API upstreams on both model routes. See [follow-up recall settings](../docs/en/docs/operate/deploy-server.md#gateway-recall-for-follow-up-requests).

## Steering

Chat and Responses requests include the [built-in cost guidance](crates/pc-gateway-app/src/default_steering.txt) by default, except requests marked `X-PowerContext-Turn: internal`. Set `PC_GATEWAY_STEERING_FILE` to replace it, or `PC_GATEWAY_STEERING=off` to disable steering even when a file is configured. On Chat, the gateway appends guidance to the first system message or inserts a system message before the first user message. Both `PC_GATEWAY_STEERING` and `PC_GATEWAY_PREFIX_EXTRACTION` accept only `on` or `off` when set. See [instruction settings](../docs/en/docs/operate/deploy-server.md#gateway-instruction).

### Replay epoch correlation module

`pc_gateway_core::replay_epoch` provides a bounded, memory-only replay epoch correlation store supporting establishment,
continuation, recovery, and closure. It is not wired into production model ingress or the Executor; recovery restores
correlation only, not an answer or permission to regenerate a model response.
Closed or expired records remain charged against entry and byte limits until explicit cleanup. The store owner must
drive `cleanup`; the module starts no background task, and `establish` does not reclaim records implicitly.

Run the no-model host simulation:

```bash
cargo run --locked --manifest-path gateway/Cargo.toml -p pc-gateway-core --example replay_epoch_host
```

## Run

Download the matching native archive from the [PowerContext Release](https://github.com/oceanbase/powercontext/releases) and verify its SHA256 before installation. Linux (glibc 2.28+) and macOS 15+ archives cover x86_64 and arm64; macOS archives are unsigned and not notarized. Core and provider CLI requirements apply separately from the Gateway's platform baseline. See [Install the Gateway](../docs/en/docs/operate/install-gateway.md) / [安装 Gateway](../docs/zh/docs/operate/install-gateway.md) for commands, Core configuration, compatibility checks and upgrade steps. `pc-gateway --version` reports release version, source commit and target without connecting to Core. Python packages do not include this executable.

If the selected Release has no Gateway archive, build from its source tag. From the repository root:

```bash
cargo build --locked --manifest-path gateway/Cargo.toml --release
```

For a combined deployment, start Core on a private Unix socket and configure an approved upstream profile and an accessible Scope:

```bash
PC_GATEWAY_CORE_UDS=/path/to/core.sock \
PC_GATEWAY_CORE_TOKEN="$POWERCONTEXT_DEPLOYMENT_TOKEN" \
PC_GATEWAY_UPSTREAM_PROFILE=approved-provider \
PC_GATEWAY_DEFAULT_SCOPE=your-scope \
PC_GATEWAY_UPSTREAM_URL_CHAT=https://provider.example/v1/chat/completions \
PC_GATEWAY_UPSTREAM_API_KEY_CHAT="$PROVIDER_API_KEY" \
./gateway/target/release/pc-gateway
```

The Rust process owns the public listener and forwards other routes to Core over UDS. For a standalone Gateway, set `PC_GATEWAY_CORE_BASE` to the Core HTTP URL instead; standalone mode does not reverse-proxy Core routes.

`PC_GATEWAY_API_KEY` authenticates the two model routes and is required on a non-loopback listener. Forwarded Core API, MCP and Dashboard requests retain the client's credentials. `PC_GATEWAY_CORE_TOKEN` authenticates Gateway-initiated Core calls. See [deployment authentication](../docs/en/docs/operate/deploy-server.md#gateway-authentication-boundaries) before exposing the service.

Request size, response buffering and concurrency have separate limits. With inference protection `disabled` (the default), Core advertises `context_protection.limits.gateway_managed_input=true` and delegates model request size limits to the gateway. The gateway defaults to one sixteenth of system memory, bounded between 512 MiB and 2 GiB. Set `PC_GATEWAY_MAX_BODY_BYTES` in decimal bytes to override it. Concurrent requests of at least 1 MiB also share a byte budget. Other protection modes retain a 1 MiB input ceiling. With an older Core the gateway also respects its advertised limit. Response handling is independent of the input limit.

When Core delegates response handling and grants early release for the send, the Gateway imposes no total response byte limit. For Responses SSE and live Chat, it assembles the final JSON for optional capture and any required release check without keeping a copy of the whole event stream. Memory use can grow with the size of the assembled reply or a buffered response. Usage accounting reads SSE events independently and switches to incremental JSON decoding for individual events over 32 MiB. Reported input, output and cached input remain available even if capture fails. Unavailable counts stay unknown. Without response delegation or permission, the 1 MiB response buffer limit remains.

In `disabled` mode Core applies no HTTP body limit to `POST /v1/context/check`, even with an explicit Server limit. Restrict Core access to trusted clients or place it behind the gateway. See [byte capacity](../docs/en/docs/operate/deploy-server.md#gateway-byte-capacity) for limits and failure statuses. Operational JSONL omits request and response bodies; its configuration is in [Gateway evidence](../docs/en/docs/operate/gateway-evidence.md).

## Target binding and compatibility

Default `PC_GATEWAY_TARGET_BINDING=compatible` preserves existing URL/profile configuration and permitted memory-free degradation, with a startup warning that sends are not Core-bound. Core upgrades never automatically migrate the mode. Opt in with `PC_GATEWAY_TARGET_BINDING=required`: startup requires target capability and an enforced service identity; every send and retry needs Core's endpoint and matching protocol, with no local URL fallback or degraded sends. Configure separate Chat/Responses profiles when their protocols differ. Claude CLI supports only compatible, non-enforcing deployments.

Model HTTP traffic retains environment proxy support; `PC_GATEWAY_UPSTREAM_PROXY=direct` disables it, or a proxy URL names a trusted hop. Proxy configuration and unauthenticated loopback model access produce fixed startup warnings without exposing configuration values. Explicitly empty API keys and invalid binding/proxy settings fail before listening. These are operational warnings, not per-call binding evidence. See [optional target binding](../docs/en/docs/operate/install-gateway.md#optional-core-target-binding) for role requirements, migration and proxy trust limits.

## OAuth subscriptions

`PC_GATEWAY_SUBSCRIPTION` selects `codex`, `copilot`, `grok`, `qwen`, `kimi`, `gemini` or `claude`. HTTP channels require an explicit credential path in `PC_GATEWAY_SUBSCRIPTION_CREDENTIALS`. Copilot, Qwen and Kimi also support `pc-gateway login <provider> <new-file>`.

See [OAuth subscriptions](SUBSCRIPTIONS.md) for login steps, credential renewal, supported routes and protection limits. Gemini disables context injection. Claude CLI requires a confirmed non-enforcing Core deployment. Codex can be withheld when Core requires an output token cap its endpoint cannot enforce.

## Layout

| Crate | Responsibility |
| --- | --- |
| `pc-gateway-app` | Listener, ingress, reverse proxy and middleware |
| `pc-gateway-core` | Execution and Core check, prepare, capture and capability calls |
| `pc-gateway-auth` | Provider authentication and credential storage |
| `pc-gateway-types` | Core contract DTOs |
| `pc-gateway-protocol` | Request rendering, provider conversions and SSE framing |
| `pc-gateway-transport` | HTTP and CLI execution, buffering and bounded retry |
| `pc-gateway-evidence` | Call, attempt, usage and delivery records |
| `pc-gateway-embedded` | Placeholder for an embedded executor |

## Tests

Run controlled tests from the repository root:

```bash
cargo test --locked --manifest-path gateway/Cargo.toml --workspace -- --skip live_
```

These tests use local HTTP peers, synthetic credentials and subprocess fixtures. They cover admission, release, protocol conversion, credential rotation and cancellation. [OAuth fixtures](../tests/fixtures/oauth/README.md) and [protocol fixture notes](crates/pc-gateway-app/tests/fixtures/republic/README.md) record their sources and scope.

For live subscription acceptance, run from the repository root with an existing Codex CLI login and GitHub CLI authentication:

```bash
cargo build --locked --manifest-path gateway/Cargo.toml -p pc-gateway-app
uv run python tests/e2e/oauth_subscription_acceptance.py
```

The harness uses GPT-6 Luna for Codex and Claude Haiku 5.5 for Copilot Chat, spending subscription usage without starting a login flow. It creates disposable authenticated Core and Gateway processes, temporary SQLite storage and a private UDS. Checks cover native generation and artifact readback, recall injection, conversation capture, API authentication and generation through the Gateway with automatic recall and capture disabled. Inference protection is disabled for native subscription adapters. Select one channel with `--channel codex` or `--channel copilot`; results are written to `.powercontext/oauth-live/report.json`. Use `--routes-only` to check JSON and SSE consumption through the OpenAI SDK for supported Chat and Responses routes; results are written to `.powercontext/oauth-live/routes-report.json`.

The four `live_context_check` tests require a separate Core configured with enforcing protection and a `coding` profile. Their current helper targets `127.0.0.1:8000` without a Bearer token; use an isolated test deployment rather than an authenticated personal service.

`make gateway-tck`, run from the repository root, checks pinned upstream SDKs and Open Responses behavior against a direct baseline and the Gateway. Its prerequisites and coverage are in the [TCK README](tck/README.md). Controlled tests do not establish live provider, account or CLI compatibility.

## Execution deadline and cancellation

The HTTP Gateway starts a 180-second local budget before reading a model request. Intake, parsing, preparation, admission, release checks, capture and local delivery share this budget. Re-admission and retries keep the remaining time. A separately timed model exchange pauses the local clock. Continuous model output has no fixed total duration.

- Each upstream HTTP attempt has 10 minutes to send the request and receive response headers. The body may be idle for 30 minutes. Each nonempty chunk restarts that timer. A blocked write to the live forwarding queue can wait up to 180 seconds.
- A Codex WebSocket upgrade has up to 30 seconds within the same initial wait budget. If the first body-free GET fails before receiving headers or reaches 15 seconds, the Gateway tries one fresh upgrade. A provider refusal ends the upgrade immediately. No request with model input is repeated on this path. The first model event starts the normal stream inactivity rules. Ping and routing frames do not count as model progress. A terminal response ends the exchange and can leave the connection available for the next request.
- Claude CLI print mode allows 10 minutes for the first stdout bytes and 30 minutes of inactivity between subsequent reads.
- Core RPCs retain their own deadlines. Startup capability discovery has a 10-second limit. Gateway finalization has no response correlation deadline. For clients using `before_release`, Core allows five minutes from send approval for correlation. Older Core versions apply their own deadlines. The send permit still lasts at most 60 seconds, and prepared context is reusable for up to five minutes.

Rust callers that supply `RequestControl::new(deadline, request_id)` retain a fixed absolute deadline across all stages, including generation. They retain its `lifecycle()`, `cancellation()`, and `observation()` handles, and pass the one-shot control to `Executor::run`. `cancel()` stops pending local execution; `cancel_with(LifecycleStopReason::GatewayShutdown)` also supports the service owner's shutdown cause. `ManagedOutcome::Stopped { reason, model_send }` agrees with the retained execution snapshot. Cancellation intent alone does not rewrite completed terminals. A known interrupted execution has `ExecutionTerminal::Stopped(reason)`; dropping unknown unfinished execution still records `Abandoned`. Before Executor startup, lifecycle interruption retains `NotStarted`.

Ingress attaches the same `RequestLifecycle`, `RequestCancellation`, and `ExecutionObservation` to response extensions for the next local owner. The Executor and ingress own their futures inline and create no request cleanup tasks. Embedding owners that spawn tasks must cancel and join them themselves. The app explicitly drives Hyper HTTP/1 connection futures. Model responses declare `Connection: close`; normal completion of that connection records local completion. The remaining local budget bounds pending writes after the model exchange. Expiration can truncate output, and error JSON is best effort. Framework-observed client disconnects stop local work with `request_cancelled`. The timeout for the current stage bounds unobserved network loss. Neither observation establishes client receipt, provider billing cancellation, or remote rollback.

The model concurrency permit transfers to the connection owner before ingress starts and is released after Hyper's connection, inline request work, body, and pending write buffers end. Body EOF/drop and response extensions do not establish connection completion. `ExecutionSnapshot::local_delivery` distinguishes `NotStarted`, `InProgress`, `Completed`, and `Interrupted(reason)`; delivery interruption preserves completed execution terminals and model-send facts. Retaining an observation does not retain the permit or payload. Fallback retains its independent quota, body lifetime, authentication, and keep-alive behavior, without the model deadline or forced connection closure. UDS Core connections retain their idle pool. HTTP Core/provider requests use fresh HTTP/1 connections to prevent hidden stale-connection resends. Service-level bounded drain and process exit follow the shutdown policy below.

When an HTTP error can still be returned, deadline expiration maps to 504 and shutdown to 503. An explicit in-process cancellation uses 503 if a response channel remains available; there is no cancellation endpoint or nonstandard cancellation status. The lifecycle JSON contains independent `decision` and `model_send` fields, registered in `openapi/powercontext.yaml`. Stopping preserves possible sending and complete response facts; it does not establish zero cost, remote rollback, safe resend, release authorization, or delivery.

## Retry and Core RPC recovery

The production Executor is the only model retry owner. Each provably unsent attempt may retry up to the configured attempt limit, obtains a new before-send admission, and validates its binding and validity. The remaining local budget and cancellation apply throughout. `Executor::close_model_admission()` permanently closes new attempts, including retries and degraded sends; handed-off calls can still finish within their original lifecycle. `Executor::model_admission()` exposes a one-way atomic closure handle for signal handlers; `close_model_admission()` also synchronizes with committed transport handoffs before the service inspects sending facts. A timeout, partial response, or disconnect after request handoff retains possibly-sent facts and never triggers an automatic resend or fallback. The transport no longer exports `BoundedRetry` or `RetryOutcome`; embedding callers that used them must route model retries through the Executor.

Both Core clients allow at most one eligible transport retry. Check and capabilities are read-only. Capture serializes once and replays the same Scope, content Source identity, body, and full metadata; an existing equal capture returns its original journal position, while changed content or metadata remains conflicting. Prepare reconnects only on proof that zero request bytes were handed off. Missing response headers, EOF, and timeouts do not prove non-execution. Authentication failures, explicit rejections, malformed responses, and capture conflicts are not retried.

HTTP Core operations have one 10-second local budget and UDS operations one 30-second local budget, including connection acquisition, writes, both attempts, response bodies and trailers. Managed calls may stop earlier under their shared deadline/cancellation; startup capabilities keeps its independent 10-second bound. The UDS pool bounds idle connections, not active concurrency, and has no capacity-wait queue. Reqwest automatic retries and redirects are disabled. HTTP Core/provider clients use fresh HTTP/1 connections, also preventing hyper's implicit stale-pool replay; this increases connection and TLS setup cost. UDS retains operation-aware keep-alive reuse.

`cargo test --locked --manifest-path gateway/Cargo.toml --workspace` requires an installed project Python at `.venv/bin/python` (override with `PC_TEST_PYTHON`) for mandatory real-Core UDS recovery acceptance. Core startup failure fails that test. The older optional TCP binding tests still use their separate port-8000 availability check.

## Staged process shutdown

On Unix, SIGTERM or Ctrl-C closes model-attempt admission directly in the signal handler. The first handler invocation records a monotonic timestamp; repeated signals never restart the budget. Before listening, the app installs the handlers and starts a native watchdog thread independent of Tokio. The listener then closes and existing HTTP/1 connections enter graceful shutdown. Established or buffered requests cannot bypass closed model admission. Calls still in intake, prepare, admission, or retry admission stop with `gateway_shutdown` when no model request is outstanding.

For calls already handed off, shutdown makes the remaining local budget a fixed deadline, including any time still spent waiting for the provider. They may finish within that deadline and the common drain deadline 25 seconds after the first signal. Normally drained calls retain their business result without a shutdown stop reason. Explicit cancellation and observable disconnect still stop work. A transport attempt subsequently proved unsent cannot retry. Fallback keeps its Core authentication, independent quota, and long connections during normal service; its connections share shutdown deadlines, including long MCP SSE streams.

At drain expiry, the service ends remaining connections, cancels managed tasks, and joins their actual owners. Hyper, inline request/body work, and pending output are destroyed before connection-held permits and controls are released. Owner joins and Tokio runtime destruction must finish before the same signal's 30-second total exit deadline. The watchdog remains armed after the owner set empties. If cleanup cannot finish, it invokes Unix `_exit(1)` without further logging, destructors, atexit hooks, or joins. This covers non-yielding request work and already-running `spawn_blocking` tasks; Tokio cannot preempt them. As with any process deadline, OS scheduling has a finite measurement tolerance.

Abnormal process exit is not proof of per-request cleanup, provider rollback, or client receipt. Known or uncertain remote operations retain their meaning. This executable does not start a Python supervisor, close the Python Core database, or implement restart generations. The RFC 2199 parent must own those responsibilities and confirm the old Rust PID has exited before restart. The Rust embedding API still leaves service signals and process lifetime to its host.
