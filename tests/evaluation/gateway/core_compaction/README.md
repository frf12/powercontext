# Core-managed compaction for inline model requests

Experiment for [PowerContext #3350](https://github.com/oceanbase/powercontext/pull/3350). The question is whether a client can keep sending its original history while Core compacts the model input and remembers which prefix the summary replaces.

**Result.** The prototype did this in three live Codex sessions. On the same synthetic incident task it used 47.1% fewer uncached input tokens than host-assisted Codex replay. Most of the difference was in the summary calls. Answer quality varied substantially between repetitions. These observations justify a larger comparison before choosing a default.

## Matched workload

We reran NeverENG's corrected [#3535 runner](https://github.com/oceanbase/powercontext/pull/3535/commits/607be19d4e919693293967da9f091aebf3cc3408) and [#3536 adapter](https://github.com/oceanbase/powercontext/pull/3536/commits/084185a42f5653f421d2911a2c8115efded31c95) on [#3509 at c67e0fe6c](https://github.com/oceanbase/powercontext/commit/c67e0fe6cf306798e2d32566ddbc0af80ef6e811). The [first experiment commit](https://github.com/frf12/powercontext/commit/d9113100ecb083dc615d19abf20770bff2d3c435) contains the six original Python files. The three reference arms ran from those sources, calling the runner's `run` with an isolated temporary directory. The extended runner adds the Core arm.

All four arms used real Codex CLI 0.147.0 app-server, GPT-6 Luna (`gpt-6-luna`), the same Rust Gateway build, local Core, the [same prompts and CSV tool](compaction_workload.py), a nominal 14,800-token trigger and 1,024-token output setting. Each arm ran three separate 18-turn sessions with a fresh cache key. Each session had three summaries. Runs overlapped and were staggered, with uncontrolled provider placement. Counts include summary requests and tool continuations. Cache share is the sum of provider-reported cached input divided by total input.

| Arm | Per-session exact /18 | Exact /54 | First ticket /9 | Follow-ups /45 | Input | Cached | Uncached | Output | Cache share |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Current Recall only | 11, 12, 6 | 29 | 9 | 20 | 776,862 | 501,767 | 275,095 | 1,417 | 64.59% |
| Replay + native Codex | 11, 3, 13 | 27 | 9 | 18 | 822,778 | 616,740 | 206,038 | 1,625 | 74.96% |
| OpenViking | 12, 13, 7 | 32 | 6 | 26 | 783,962 | 668,719 | 115,243 | 3,884 | 85.30% |
| Core prototype | 9, 12, 11 | 32 | 9 | 23 | 767,734 | 658,670 | 109,064 | 2,553 | 85.79% |

| Arm | Uncached summary input | Other uncached input | Summary cache share | First request after summary | Second request |
| --- | ---: | ---: | ---: | ---: | ---: |
| Current Recall only | 90,360 | 184,735 | 18.95% | 79.78% | 85.32% |
| Replay + native Codex | 92,678 | 113,360 | 18.56% | 79.59% | 98.20% |
| OpenViking | 40,863 | 74,380 | 72.63% | 81.29% | 96.70% |
| Core prototype | 1,584 | 107,480 | 98.88% | 74.66% | 98.44% |

There were nine observations per recovery position per arm. The first ordinary request after a cut can be a tool continuation. Core saved 96,974 uncached tokens relative to native replay. Summary calls accounted for 91,094 of those tokens (93.9%). Other calls saved 5,880. Core also generated 928 more output tokens. Against OpenViking, Core used **33,100 more** uncached input tokens outside summaries. A cache ratio alone cannot determine cost or quality.

Each CSV supplies one failure to identify and five follow-up questions. They are correlated within a session. Answers use case-insensitive exact match after trimming. The seeded memory is about port 8123. None of the CSV questions requires that port. These runs measure tool-history retention and cache behavior. They do not reproduce a six-repository programming benchmark or establish a ranking on coding tasks. The scripts buffer responses, so they cannot establish first-token latency. There are no billing claims.

## Who does the work

- **Current** lets Codex compact and supplies only current Recall. **Native** uses #3509's host controller and native Codex compaction events. The controller supplies bounded notes and checks adoption.
- **Managed** uses [OpenViking a5b735a](https://github.com/volcengine/OpenViking/tree/a5b735a42162cab72f94c22707ffca692018f30f/openviking_gateway) and its real SQLite summary path with the author's controlled search fixture. It estimates the threshold using its own logic. Its second and third cuts came one user turn earlier than the other arms.
- **Core** uses the [test relay](live_compaction.py) as an ingress adapter. It hands each full inline request to a [private route in the spawned Core process](core_server.py). Core calls prepare for new user input, assembles Recall, estimates the rendered request, chooses the completed prefix and asks the same model for a summary through the gated Rust transport. The adapter forwards the resulting input. Codex keeps sending the original history. The test driver observes Codex events for measurement. Core uses no client compaction event, explicit adoption RPC or per-turn answer key. Both managed arms raise Codex's own trigger to 110,000. The production Gateway is unchanged.
- The [projection](core_projection.py) stores first-seen notes and summary mappings in a separate SQLite file. Keys include scope, conversation, model, instructions, tools and the ordered inline prefix. A match replaces only the covered history. The latest user request and its tool exchange remain intact. Historical notes appear in the summary input, then leave active replay with the covered messages. Current notes stay in the suffix. A summary is derived context and never written as a new memory. Across 63 ordinary Core requests, 54 reused a prior mapping, including requests that advanced it.
- The Core arm estimates canonical JSON with `o200k_base` before transport decoration. It defers a soft cut during a tool exchange and checks the hard budget on every projection and summary call. The 220,000 setting in this accelerated trial follows the reference test profile. This estimator differs from provider accounting. The trusted fixture renders the seeded fact as untrusted historical data, without the native arm's 240-character excerpt. It disables a second injection on the final transport, just like the managed arm. Production byte-exact prepared-context binding and adoption semantics remain open engineering work. Prompt wording, Recall rendering, cut points, tool attempts and prefix reuse all differ. These differences prevent us from isolating the effect of moving code to Core.

## Separate 128,000-token probe

[Code](probe.py) and [observations](probe.json). One controlled live-model case uses the same projection in-process with an independent SQLite file, the real Gateway and Core checks, synthetic notes, a padded inline transcript and no Codex compaction callback. The configured projection budget is 128,000 with 1,024 reserved for output. We never sent the over-budget request to the provider.

1. A random migration ticket appears only at the end of a long historical note. The initial model response did not expose the ticket in the client history.
2. Estimated client input was 99,914. Historical and fresh notes raised it to 131,404. The summary request included the old ticket and excluded the new question and note.
3. Estimated projected input was 30,299. The old raw note retired and the fresh note appeared once. The real model retained the ticket in its summary and answered exactly. Provider-reported input was 1,508 for the initial call, 101,410 for the summary and 30,239 for the answer.
4. Reopening the database and projecting the identical full history produced the same input without a second summary. The replay check did not make a second answer call.

This is one positive case with repetitive padding. The note sizes were controlled directly, so it does not show that default retrieval returns 30K, that the provider itself enforces 128K, or that all long memories survive. The projection rejects requests if the latest turn or the summary request alone cannot fit. The prototype assumes one trusted synthetic conversation per process and one writer. It does not test multiple machines, simultaneous writers, a production storage backend, access revocation, acknowledgement loss or client-edited histories. The SQLite file is disposable and contains synthetic content only.

## Trial inclusion and verification

[12 scored traces](traces) contain events and counters without request or response bodies. [Summary](summary.json) covers 296 provider calls. Two earlier development attempts are separate. [One](diagnostics/initial-envelope.jsonl) returned HTTP 400 on the first dispatch with a complete prepared envelope and no usage record. [The pilot](diagnostics/core-pilot.jsonl) made six summaries including mid-tool cuts, scored 15/18 and used 47,729 uncached input tokens. Its first cut reduced the estimate by only 45 tokens. We switched to deferring soft cuts during tool continuations before starting the three final Core sessions, numbered 2–4. All final sessions are included. The long probe is also separate.

To recompute from the repository root with Python 3.11 or later, run the following commands. No model access is required.

```bash
D="$PWD/tests/evaluation/gateway/core_compaction"
python "$D/report.py" | cmp - "$D/summary.json"
PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 python -m pytest -c /dev/null --noconftest -q "$D"
```

We ran 23 offline tests including eight behavior cases plus checks for deferred tool cuts and empty summaries, and the 13 reference tests. The behavior cases use synthetic budgets and stub summaries. The four-arm table and separate probe use live model calls.

### Repeating live trials

Use an isolated checkout of this branch, Rust 1.95.0, Python 3.13, Codex CLI 0.147.0 on PATH and a separate clean OpenViking checkout at the revision above. Only use synthetic inputs and an authorized Codex subscription with access to the model. These opt-in commands consume quota. Set `OV` to that checkout's absolute path. The following commands assume Bash and an empty output directory.

```bash
set -euo pipefail
D="$PWD/tests/evaluation/gateway/core_compaction"
uv sync --frozen --no-dev --extra server --extra cli
uv pip install pytest==9.2.0 aiohttp==3.14.5 async-timeout==5.0.1 json-repair==0.64.11 tiktoken==0.13.0
cargo build --locked --manifest-path gateway/Cargo.toml -p pc-gateway-app
export GATEWAY_BINARY="$PWD/gateway/target/debug/pc-gateway"
export OV
export PYTHONPATH="$D:$PWD/src:$PWD:$OV"
export PATH="$PWD/.venv/bin:$PATH"
python -c 'from openviking_arm import preflight; preflight()'
OUT=$(mktemp -d)
for rep in 1 2 3
do
    for arm in current native managed core
    do
        python "$D/live_compaction.py" --live "$arm" > "$OUT/$arm-$rep.jsonl"
        python "$D/compaction_metrics.py" "$OUT/$arm-$rep.jsonl"
    done
done
for arm in current native managed core
do
    python "$D/compaction_metrics.py" "$OUT/$arm"-*.jsonl
done
python "$D/probe.py" --live > "$OUT/probe.json"
```

The example runs sequentially to simplify failure handling. Cache placement and scheduling can change the outcome. Use a short writable temporary directory for the Core Unix socket. The tested Linux build used the system linker with `RUSTFLAGS="-C linker-features=-lld"`. No Gateway source, shipped defaults, API schema or deployment configuration changed.
