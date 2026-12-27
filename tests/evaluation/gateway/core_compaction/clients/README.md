> **Correction.** The historical Recall comparison in this report is withdrawn. Our first adapter skipped replay on native compaction requests and could lose still-active notes after a partial rewrite. See the [corrected matched comparison](../covered/README.md). The original traces remain available for audit.

# Do five clients notice Gateway-injected context?

**All five clients recorded the model's actual input and cache counts after a successful response.** A client that receives an error on the first over-budget request has no such measurement for that attempt. A client that compacts successfully may still lose a fact that only the Gateway supplied.

This is a live follow-up to [the CSV investigation](https://github.com/oceanbase/powercontext/pull/3350#issuecomment-8127842917) for [#3350](https://github.com/oceanbase/powercontext/pull/3350). We used the same [#3509 Gateway revision](https://github.com/oceanbase/powercontext/commit/c67e0fe6cf306798e2d32566ddbc0af80ef6e811) and [experimental Core projection](../core_projection.py). The design PR has no runnable implementation of its own.

[66 session rows](summary.csv) · [Body-free traces](results) · [Three additional checks](repeat) · [Runner](campaign.py) · [Offline checks](test_evidence.py)

## Connecting each client

All runs used the real CLIs, a fresh home per session, OpenAI Responses, the Rust Gateway, local Core and GPT-6 Luna. We configured the model route, provider format and local test key. No PowerContext plugin, client hook, forced compact command or fabricated usage was used. Each test had up to three prompts in one session. CLI usage comes from native events or session records, which can differ from the number shown in a UI.

| Client | Usage and compaction evidence | Matched main responses | Injections in stock A/B/C | Client compaction in default pressure run |
| --- | --- | ---: | --- | --- |
| [Codex 0.147.0](host_codex.py) | app-server last usage and context compaction items | 38/38 | yes / yes / yes | No at 66,281 |
| [DSH 0.1.5-rc.1](host_dsh.py) | ACP session log, assistant usage and compaction end | 40/40 | no / yes / yes | No at 59,982 |
| [OpenCode 1.19.6](host_opencode.py) | CLI session database, original assistant message and completed summary | 34/34 | yes / yes / yes | No at 62,854 |
| [OpenClaw 2026.5.4](host_openclaw.py) | local agent JSON usage and compaction count | 38/38 | yes / yes / yes | No at 60,374 |
| [Kimi Code 2.1.1](host_kimi.py) | turn usage and applied compactions in the wire log | 36/36 | yes / no / no | Yes before B and C, also in stock |

- **Stock** used the ordinary Gateway injection path after storing one synthetic fact with Core. Each positive injection added 612 bytes according to Gateway metrics. The pinned [prepare call](https://github.com/oceanbase/powercontext/blob/c67e0fe6cf306798e2d32566ddbc0af80ef6e811/gateway/crates/pc-gateway-core/src/executor.rs#L1700) requests at most 8,192 bytes. We observed real injection in every client, with gaps on individual requests.
- **Default pressure** used the same provider settings with synthetic long replay. The host context limit was left unset except for Kimi, which needs an explicit custom model size. We used 64,000 there. DSH used the Responses strict tool format. OpenCode used a custom provider without a model limit. Its [overflow check](https://github.com/anomalyco/opencode/blob/f4e363c8295fa90a03dddc451882fffe8fbce357/packages/opencode/src/session/overflow.ts#L8-L33) depends on declared model metadata. Kimi's [remaining-space rule](https://github.com/MoonshotAI/kimi-code/blob/a00639d0654d2c91c6f0c1388267b62ad51f8b9c/packages/agent-core-v2/src/agent/fullCompaction/strategy.ts#L116-L136) makes a 64K profile particularly sensitive to prompt overhead. A literal URL edit alone cannot configure every custom provider.
- **Higher pressure without setting a client limit** used two visible log messages plus synthetic replay in the three large-window profiles. Codex compacted at 250,888 and OpenClaw at 185,970. DSH did not compact at 228,208. DSH did compact in the 128K case below. The exact thresholds remain unmeasured.
- Across the 66 primary sessions, **186/186** comparable user-turn responses matched on both input including cache and cached input. The denominator excludes requests with no successful model response and auxiliary calls. There were 241 successful model calls including 24 Core summaries. All successful calls, including client-generated summaries and continuations, contribute to the cost columns. Each cell is one session. No rate or significance estimate follows from these counts.

## A short visible conversation with long replay

A asks the agent to retain a migration ticket and say READY. A random ticket appears only in a synthetic historical note. B adds a log and asks for ACK. C asks for that exact ticket. The user prompts are identical in the small and long replay cases. Both arms use the same first-seen snapshot logic. Only the Core arm can replace the older prefix with a summary before forwarding B.

We declared client windows of 65,536 and 128,000 for Kimi. OpenCode's controlled profile also sets an 8,192 output limit. These settings exercise the clients' built-in policies. The live provider accepted the successful calls, including Codex's 66,307 tokens. The test window does not limit the actual provider.

| Client | B input with short notes | B input with long replay | Native compaction | C exact | B input with Core | C exact with Core |
| --- | ---: | ---: | --- | --- | ---: | --- |
| Codex | 13,049 | 66,307 | At C | No | 42,236 | Yes |
| DSH | 5,653 | 59,800 | None | Yes | 35,850 | Yes |
| OpenCode | 5,019 | 62,851 | At B | No | 38,955 | Yes |
| OpenClaw | 16,137 | 60,378 | At B | No | 36,479 | Yes |
| Kimi Code | 17,382 | 86,115 | At C | No | 49,930 | Yes |

No short-note control compacted. The four clients that compacted in the long arm sent auxiliary requests without the ticket. The test relay passes these requests through unchanged. Their rewritten histories no longer matched the original snapshot prefix, so C also lacked the ticket. DSH kept the prefix. A design that recognizes native summary requests and restores the exact notes for the covered turns deserves a separate test. This result cannot establish a universal inability to preserve memory.

In the Core arm, all five summary requests included the ticket, all five summaries retained it and C reused the stored summary. No client had the ticket in its outgoing history. The covered raw note left active replay. The latest turn retained its own note. Each summary took 4.18–9.15 seconds on this path. Both arms made 20 model calls in total. Client-led and Core-led input totals were 664,850 and 781,514, including 261,441 and 384,272 cached. Output totals were 903 and 1,424. These observations support a continuity comparison. They do not establish cost savings or general task quality.

## A 128,000-token profile with about 100K visible history

Here the user supplies two long log segments. The short-note control shows the input the model really received at B. The near-limit run targets an expanded 120K estimate. The over-limit pair targets 132K at B. We compare a **synthetic pre-send HTTP 400** with the Core prototype using the same target. Counts below are real successful model inputs. The rejected request never went to the provider.

| Client | Short notes at B | Near limit at B | Native action near limit | Over-limit path without Core | B after Core | C exact with Core |
| --- | ---: | ---: | --- | --- | ---: | --- |
| Codex | 100,051 | 122,908 | Compacted at C | Failed at B, no retry | 79,856 | Yes |
| DSH | 99,963 | 116,741 | Compacted at C | Compacted and retried B at 119,995, missed ticket at C | 73,481 | Yes, also in clean repeat |
| OpenCode | 99,820 | 117,346 | No compaction | Compacted and got ACK at 117,766, CLI still reported error so C was not run | 76,576 | Yes |
| OpenClaw | 99,828 | 116,976 | Compacted at B | CLI error at B, no retry observed | 74,132 | Yes |
| Kimi Code | 58,069 after compaction | 107,056 after compaction | Already compacted before B, even in control | No 400 reached the client. B arrived with a rewritten prefix | 78,231 | No |

For example, in [Codex's rejected run](results/codex-fail128.jsonl) the second request crossed the test budget only after expansion. There was no response usage to warn the client. In the [Core arm](results/codex-core128.jsonl), Core summarized the closed prefix with the historical note before sending B. The client received 79,856 input tokens for B and the model identified the ticket on C.

[Kimi is the counterexample](results/kimi-core128.jsonl). Its own summary request was already about 100K before the second ordinary request arrived. That summary did not see the historical note. By B the saved prefix no longer matched. Core could reduce the new request but could not recover the missing ticket from the rewritten transcript. A server budget check alone cannot resolve this handoff.

### Recovery and measurement limits

- We simulated a deterministic no-send refusal with HTTP 400 and `context_length_exceeded` when the estimated rendered request plus 1,024 exceeded the test budget. The error shape is a fixture. Provider failures, timeouts and indeterminate sends were outside scope. No model request was replayed by the relay after a handoff failure.
- In the separate short-visible `overflow` case all five actually received the 400. Codex and OpenClaw stopped. DSH attempted compaction and ended with an ACP error. OpenCode got an ACK after compaction but also reported an error. Kimi continued after compaction and missed the ticket. In `rescue`, all five got through with Core. Kimi performed three server summaries because its supplied messages also contain user-role reminders. This exposes the prototype's simplistic turn boundary.
- In [three traces](repeat) we ran one extra session per affected case because the assistant had volunteered the ticket at A. Both DSH repeats (`core128` and `rescue`) succeeded without a visible ticket. Kimi repeated the early disclosure in `rescue`. Its clean evidence comes from the short-visible `core` arm. We retain all original results. DSH also missed the ticket in two small-note controls while it was present, illustrating why exact recall alone is a noisy measure.
- A practical implementation should budget the fully rendered request before each send, including tools and an appropriate output allowance. If the client has already replaced the prefix, the system needs a way to identify which turns a summary covers. Retire only the notes covered by that summary. For an unmatched rewrite, the current prototype drops the mapping. The test says nothing about general reasoning quality, production concurrency, distributed failover or all transport protocols.

## Method and reproduction

The loopback study adapter buffers Responses streams and forwards the original usage. Gateway stock injection is on for `stock`. For all other modes the adapter asks [Core over a private test route](study_core.py) to render synthetic notes and sends the result through the same Rust transport with automatic injection off. Core stores exact-prefix snapshots and derived cuts separately in an isolated SQLite database. Summaries use real model calls through the Gateway. The adapter uses controlled turn markers and the host's request shape to separate main turns from auxiliary work. Production traffic lacks those test markers. The study uses a disabled protection profile and explicit test budgets. Production admission and streaming latency were not measured.

- `stock`, `default`, `default-core` use ordinary provider settings. `native` and `native-core` increase load on the three large-window profiles. `light`, `client`, `core`, `overflow` and `rescue` use short user prompts and declared windows. `small128`, `near128`, `fail128` and `core128` use long user prompts and 128,000. Synthetic filler generates pressure, with one random fact as the comprehension check.
- `client_est`, `before`, `after` use o200k_base on canonical JSON. They are estimates. `input` and `cached` on model events come from completed provider responses. Client counters are read independently and normalized to include cache hits. `stage=0` denotes auxiliary traffic. `compact_hint` is a text heuristic only. Compaction in the tables comes from client records. `counters_delta` lists prepared, failed, injected and bytes in that order. The traces exclude message bodies, ticket values, secrets and session IDs.
- The 66 primary runs comprise 12 cases for each of five hosts plus two larger-window cases for three hosts. Each uses a fresh random ID. Trials overlap, caches are uncontrolled and model output varies. The report includes all completed comparison cells and the three separate repeats. Setup checks and discarded instrumentation trials are excluded.

### Offline

Run from this checkout's root with Python 3.13 and pytest.

```bash
D="$PWD/tests/evaluation/gateway/core_compaction/clients"
python "$D/tabulate_runs.py" | cmp - "$D/summary.csv"
PYTHONPATH="$D" PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 python -m pytest -c /dev/null --noconftest -q "$D"
```

### Opt-in live run

Use a disposable Linux environment with the Rust Gateway and Python dependencies from the [parent instructions](../README.md), a signed-in supported Codex subscription with access to the test model, Node, npm and zstd. This study does not use OpenViking. Keep the subscription on the Gateway host. Each agent receives only a dummy loopback key. The live suites consume substantial quota. The published runs used DSH CLI 0.1.5-rc.1 with its 0.1.5-rc.2 compaction, token, ACP and provider components, and OpenClaw 2026.5.4 with pi-coding-agent 0.73.0. Transitive package resolution may change.

```bash
set -euo pipefail
D="$PWD/tests/evaluation/gateway/core_compaction/clients"
export PYTHONPATH="$D:$D/..:$PWD/src:$PWD"
export GATEWAY_BINARY="$PWD/gateway/target/debug/pc-gateway"
export PC_STUDY_AGENTS="$(mktemp -d)"
npm install --prefix "$PC_STUDY_AGENTS/codex" @openai/codex@0.147.0
npm install --prefix "$PC_STUDY_AGENTS/kimi" @moonshot-ai/kimi-code@2.1.1 node@22.22.0
npm install --prefix "$PC_STUDY_AGENTS/opencode" opencode-ai@1.19.6
npm install --prefix "$PC_STUDY_AGENTS/dsh" @deepseek-ai/dsh@0.1.5-rc.1
npm install --prefix "$PC_STUDY_AGENTS/openclaw" openclaw@2026.5.4
export PATH="$PWD/.venv/bin:$PC_STUDY_AGENTS/dsh/node_modules/.bin:$PC_STUDY_AGENTS/openclaw/node_modules/.bin:$PATH"
out=$(mktemp -d)
for host in codex dsh opencode openclaw kimi
do
    modes=stock,default,default-core,light,client,core,overflow,rescue,small128,near128,fail128,core128
    case "$host" in
        codex|dsh|openclaw) modes="$modes,native,native-core" ;;
    esac
    python "$D/campaign.py" --live "$host" "$modes" "$out"
done
python "$D/tabulate_runs.py" "$out"
```

The mode list can be split across processes using different output filenames. The runner refuses to overwrite existing traces. For an initial smoke test run just `stock` for one client. Use a separate empty output directory for repeats.
