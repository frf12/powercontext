# Five-client rerun with historical Recall in native compaction

**Correction for [#3350](https://github.com/oceanbase/powercontext/pull/3350#issuecomment-8128354192).** Our [first adapter](../clients/campaign.py#L224-L271) skipped historical Recall on client-generated summary requests. Its exact-prefix lookup could also drop still-active notes after a partial rewrite. We withdraw the original comparison of memory retention. The old usage measurements still describe those runs.

In the corrected short-conversation test the ticket was present in the model input on **15/15 final questions in each arm**. The model returned it exactly **13/15 times in each arm**. The distinction matters. A model can see a fact and still give an incorrect answer. A separate simulated overflow test exposed a different limitation. Clients cannot rely on successful-response usage to prevent a request that already exceeds the budget.

[Session table](summary.csv) · [62 body-free traces](runs) · [Replay logic](ledger.py) · [Runner](run_covered.py) · [Recompute results](report_covered.py) · [Offline checks](test_covered.py)

## What changed

A real CLI sends three user prompts with no PowerContext plugin or compaction callback. A asks the assistant to remember a migration ticket and answer READY. The random ID appears only in A's first injected note. B adds a log and asks for ACK. C asks for the exact ID. Each pair shares the same prompts and synthetic notes, including the ID, but starts two fresh sessions. The first two replies are checked for premature disclosure.

1. The study adapter now routes **every** request, including native compaction, through the same test-only Core ledger and then the real Rust Gateway. The ledger remembers the exact historical note only after the corresponding model call completes. A pre-send refusal creates no historical snapshot.
2. A native summary receives each stored, active note whose source turn appears in the summarized material. For OpenCode and OpenClaw the transcript is packed into a text field, so the adapter inserts the notes alongside the corresponding turns in that transcript. Other hosts supply separate messages. The model gets each client's own summary instructions. We add no instruction asking it to save a specific ticket.
3. Generating a summary does not retire a note. The ledger waits until the returned summary text appears in a subsequent client request, normalized for whitespace. It then retires just the covered notes. If a client keeps B verbatim when it replaces A, B still replays even though the prefix changed. A summary covering no prior user turn retires nothing.
4. Both arms use this path. In the **Core-enabled** arm, Core can also summarize the closed prefix with its historical notes before an ordinary request goes out. Core reuses a matching cut, keeps the open turn and its notes, and never suppresses a client's native compaction. If the client moved first, both arms can use the same native mechanism.

We used five real CLIs, the same [Gateway build from #3509](https://github.com/oceanbase/powercontext/commit/c67e0fe6cf306798e2d32566ddbc0af80ef6e811), local PowerContext Core with a private experiment route, and GPT-6 Luna over Responses. The pressure fixtures exceed the [8,192-byte prepare setting](https://github.com/oceanbase/powercontext/blob/c67e0fe6cf306798e2d32566ddbc0af80ef6e811/gateway/crates/pc-gateway-core/src/executor.rs#L1700). We disabled the ordinary second injection and protection profile in this isolated test. All successful model calls, including summaries, used the live provider.

## Short prompts and long injected notes

Three paired repetitions per client, 30 sessions. Client profiles declared 65,536 tokens, except Kimi at 128,000. OpenCode used an 8,192 output setting. The upstream model could accept more than the declared test profile. These trials measure client policy after a successful response. The hard-limit trials below use a separate pre-send guard.

| Client | Native summary coverage observed | Exact with client-led compaction | Exact with Core enabled |
| --- | --- | ---: | ---: |
| Codex 0.147.0 | A and B | 3/3 | 2/3 |
| DeepSeek Harness 0.1.5-rc.1 | No native cut on this short transcript | 3/3 | 3/3 |
| OpenCode 1.19.6 | A and B | 3/3 | 3/3 |
| OpenClaw 2026.5.4 | No prior user turn in the summary, both remain active | 3/3 | 2/3 |
| Kimi Code 2.1.1 | A and B | 1/3 | 3/3 |
| **Total** | | **13/15** | **13/15** |

In all nine native summaries that covered A, we verified both the full original note in the outgoing input and the ID in the returned summary. All 15 Core summaries also contained the original note and retained the ID. The four answer misses occurred with the ticket still present at C. In [Kimi repetition 2](runs/kimi-short-client-2.jsonl), the client itself supplied the ID at C, A and B had retired, and only C's new note was inserted. This is evidence of an answer miss after a successful handoff.

| Successful calls across these sessions | Client-led | Core enabled |
| --- | ---: | ---: |
| Calls including summaries and continuations | 64 | 60 |
| Input tokens | 2,689,729 | 2,371,915 |
| Cached input | 1,291,440 | 1,196,760 |
| Cached share | 48.01% | 50.46% |
| Uncached input | 1,398,289 | 1,175,155 |
| Output tokens | 3,664 | 3,504 |

Core used 11.8% less total input in this workload. The clients cut at different times and sometimes generated extra continuations. Provider cache placement was uncontrolled, and sessions overlapped. This small probe cannot establish lower production cost, equivalent reasoning quality, or a general winner.

## About 100K visible history on a 128K profile

The user now supplies two long log segments. The fixture aims for 120K after expansion in the near-limit case and 132K in the over-limit case. Exact provider input varies. We use the same note lengths on retries and across arms. Successful calls have real provider usage. For the over-limit case only, the adapter returns **simulated HTTP 400, context_length_exceeded**, before sending a request whose canonical JSON estimate plus a 1,024-token allowance exceeds 128,000.

| Client | Near-limit client behavior | Over-limit client-led outcome | B input with Core enabled | Core-enabled outcome |
| --- | --- | --- | ---: | --- |
| Codex | Summarized A and B | Stopped at the refusal | 79,878 | Exact |
| DSH | Summarized A, kept B | Retried at 76,039 after summarizing A, exact | 76,016 | Exact |
| OpenCode | No native cut | Repeatedly over budget after summarizing A, stopped at the harness limit | 76,633 | Exact |
| OpenClaw | Kept both original turns | CLI error after refusal | 74,138 | Exact |
| Kimi | Summarized A before B | Already under budget, exact | 77,347 | Exact via client summary |

- **Near limit.** Both arms returned the ID exactly in 5/5 sessions. [DSH](runs/dsh-near-client-1.jsonl) received one 502 at B and the client retried successfully. No provider usage was available for that failed attempt. The retry came from the client.
- **Over limit.** Client-led sessions completed with the ID in 2/5 cases. Only four reached the guard, and only DSH recovered among those four. With Core enabled, all five finished. Four used Core summaries. [Kimi](runs/kimi-hard-core-1.jsonl) had already summarized A before B, so the fifth success cannot be attributed to Core.
- **OpenCode retry boundary.** The [first summary](runs/opencode-hard-client-1.jsonl) kept the ticket and retired A. The next client request was still an estimated 130,274 tokens after B's note was added. The runner recorded ten refusals and ten successful summary calls before its 22-record safety cap stopped further calls. Later summaries received no new raw A. The result is bounded by the harness, and does not predict an unbounded loop or a particular provider's behavior.
- **Partial coverage.** In the [OpenClaw control](runs/openclaw-near-client-1.jsonl), the 279-token summary input contained neither original user turn, so C replayed A and B. In the [paired tail variant](runs/openclaw-tail-client-1.jsonl) we moved 2,000 filler tokens from A to B with the same total visible load. The native summary received A's note, retained the ticket, and the client returned that summary. C then received only B and C as raw notes. Both arms answered correctly.

## Provider settings without a window override

The `direct` runs use custom provider configuration, a loopback model address and a dummy local key. We leave the client limit unset except for Kimi, which requires one and uses 64K here. The input load is host-specific. The two arms within a row receive the same synthetic notes.

| Client | B input with client-led compaction | Native action | B input with Core enabled | Exact at C, client / Core enabled |
| --- | ---: | --- | ---: | --- |
| Codex | 250,912 | Summarized A and B | 135,838 | Yes / Yes |
| DSH | 230,981 | No cut | 116,012 | Yes / Yes |
| OpenCode | 62,851 | No cut without a declared limit | 38,928 | No / Yes |
| OpenClaw | 185,970 | Summarized A, kept B | 71,113 | No / Yes |
| Kimi | 52,740 | Two native summaries in both arms | 52,768 | No / Yes |

All ten final requests contained the ID. In Kimi's second native summary the only new raw historical note was B. The first summary already carried the ID from A. Kimi took the same native path in both arms and returned different final answers. The 2/5 and 5/5 exact answers here illustrate the limitations of a single probe per cell. They do not measure whether the ID reached the model.

## Evidence and boundaries

Across all profiles we saw 253 successful calls including **41 native summary calls** and **28 Core summary calls**. Of the native calls, 11 received raw A and B, 11 received only raw A, 2 received only B, and 17 had no matching active historical note. Every one of the 22 native summaries covering A contained the ID. Each was observed in a subsequent request along with the ID, with A retired. All 28 Core summaries also received and retained the ID.

Of 62 sessions, 59 reached C. All 59 contained the ticket in the rendered input. It came from an adopted native summary in 21, a reused Core summary in 28 and active raw replay in 10. The model answered 52 exactly. Three sessions stopped before C under the simulated guard. We found no early ticket disclosure in A or B answers. All 180 comparable user-turn input and cache measurements matched the host records.

- The [Core ledger](ledger.py) uses an independent, single-writer SQLite store for this experiment. It recognizes synthetic turn markers, known host request shapes and the reappearance of a generated summary. This gives a controlled test of the replay rule. Arbitrary production conversations have no such reliable test markers. Host rewrites, truncation and adoption need independent validation. No production source changed.
- Each [trace](runs) records turn IDs, scope of replay, adoption, token counts and booleans. No private prompt, content, ticket, key or session ID is published. The columns `raw` and `eligible` refer to full original note text present in the render and its eligible historical turns, respectively. In the CSV, A/B/C label turns 1/2/3, a dash means no raw note and a slash separates multiple calls. `C_model_has_id` measures the prepared model input. `C_exact` checks the final text after trimming whitespace. A blank C means there was no probe. Failed attempts are separate from successful model usage.
- The test harness buffers streaming responses. Request estimates use o200k_base over canonical JSON and can differ from provider accounting. The normal provider settings do not force a real 128K hard limit. The explicit 400 guard tests one deterministic refusal shape only. No conclusion about timeout retries, general reasoning, real workloads or distributed failover follows.
- The Kimi runner adds trailing user-role reminders. An initial Core trial treated those as an open tool turn and skipped the requested soft cut. We corrected the boundary, kept the reminders in the forwarded tail and reran all three affected Kimi short Core sessions. The table uses those corrected runs only. The other profiles with native Kimi compaction had already replaced A before B.
- The [native clients](../clients) and [Core summarizer](../core_projection.py) use their own prompts, triggers and cut points. Native summaries sometimes cover two turns while Core summarizes just A. The two arms share replay rules, inputs and the same random ID per pair. An equal score here is not a statistical equivalence test.

## Reproduce

For the archived evidence, use Python 3.13 and pytest from the repository root.

```bash
D="$PWD/tests/evaluation/gateway/core_compaction/covered"
export PYTHONPATH="$D:$D/../clients:$D/..:$PWD/src:$PWD"
python "$D/report_covered.py" | cmp - "$D/summary.csv"
PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 python -m pytest -c /dev/null --noconftest -q "$D"
```

For a live experiment, follow the [Gateway and Python setup](../README.md) and [CLI installation](../clients/README.md) first. Use the above PYTHONPATH after installation, the same pinned CLIs, an authorized local subscription on the Gateway host and a disposable workspace. No OpenViking dependency is needed. Live calls consume quota. Set one fresh seed per campaign and keep it constant for each pair. Start with one client and one profile if quota is limited.

```bash
set -euo pipefail
export STUDY_PAIR_SEED="$(python -c 'import secrets; print(secrets.token_hex(24))')"
out=$(mktemp -d)
for client in codex dsh opencode openclaw kimi
do
    modes=short-client-1,short-core-1,short-core-2,short-client-2,short-client-3,short-core-3
    modes="$modes,near-client-1,near-core-1,hard-client-1,hard-core-1,direct-client-1,direct-core-1"
    if [ "$client" = openclaw ]; then
        modes="$modes,tail-client-1,tail-core-1"
    fi
    python "$D/run_covered.py" --live "$client" "$modes" "$out"
done
python "$D/report_covered.py" "$out"
```

Execution can be split into jobs with disjoint output filenames. The recorded runs used overlapping jobs. The runner refuses to replace existing files. Live model outputs, cache placement and latencies vary.
