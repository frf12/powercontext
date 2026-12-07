---
title: Learning Experience, Skill, and Tool artifacts from correct execution traces
description: Explicitly import correct traces and use the existing Supervisor to produce, evolve, and retrieve reusable methods and executable tools.
---

- Proposal Name: `trace_learning_and_reusable_tools`
- Start Date: 2026-09-28
- RFC PR: Not yet created

# Summary

This RFC proposes explicit import of complete, correct Agent execution traces into PowerContext. The existing
`ArtifactProcessingSupervisor` drives background learning to produce or revise three complementary artifact families:
Experience captures reusable judgments, Skill describes a method and may reference tools, and a new Tool family stores
executable programs with parameter contracts. Subsequent tasks retrieve relevant artifacts through full-text and vector
fusion. The host adds method text to context and registers Tools for model invocation against current data in its own
execution environment. The goal is fewer repeated reasoning steps while preserving correctness, rather than reusing old answers.

The initial scope is an SQL analytics host with read-only, single-statement parameterized SQL. Learning runs, candidate repair,
consolidation, and retrieval reuse existing Scope, Artifact Revision, lineage, persistence, and scheduling mechanisms.
Only explicit imports trigger learning; ordinary queries and retrieval do not. General Python, HTTP, and MCP executors
and arbitrary tool orchestration are outside this initial scope.

A reference implementation has been exercised with a real host but is not yet an upstream public contract. This RFC
distinguishes the target contract, reference behavior, and known gaps. Acceptance does not establish that every generated
tool generalizes correctly.

## Relationship to current PowerContext

The integration baseline is upstream `master` on 2026-12-07 (`68b0ededcf5f6d82095ba59f35eef06d88057bc6`).
It already provides Experience/Skill generation, Skill packages and retrieval, per-Scope opt-in automatic approval,
unified Artifact storage, and the Supervisor. The additions are explicit learning from correct traces, an independent
Tool family, parameterization and review, and a joint consumption protocol for the three artifact families.
The 2026-09-27 experiment documents the reference implementation's effects and limitations; it does not validate an
implementation on the current mainline.

This proposal extends the explicit trace-learning paths in
[Candidate Review](0050_artifact_candidate_review_inbox.md),
[Experience and Skill](0051_experience_skill_artifact_families.md), and
[Skill Package Lifecycle](1351_standard_skill_package_lifecycle.md), and the optional learned context in
[PreparedContext](1489_prepared_context_text_assembly.md). It continues to reuse
[Source and Artifact API](1437_source_artifact_rest_api.md), [Topic Memory](1417_topic_memory.md),
[Artifact Processing Supervisor](1515_artifact_processing_supervisor.md), and
[Artifact Family Registration](1549_artifact_family_unification.md). Historical RFCs describe design intent;
current source and public APIs define released behavior. This PR proposes documentation only.

# Motivation

Even after solving a similar task, an Agent may repeat schema inspection, identifier discovery, algorithm design, SQL
construction, and result checking. Saving the final answer does not accommodate changed parameters or production data.
Textual experience can reduce exploration but still leaves some computation design to the model.

Knowledge from a successful execution should be retained according to its use:

| Artifact | Question it answers | Example |
|---|---|---|
| Experience | Which judgments and constraints should be reused? | A monthly fact table requires different aggregation for a single-month value and a multi-month total. |
| Skill | How should this class of problem be solved? | Identify two customers and periods, query consumption, and compare; inspect only inputs that remain unknown. |
| Tool | Which successful computation can be invoked directly? | `customer_consumption_total(customer_id, start_period, end_period)` |

These are not a mandatory serial production chain. A trace can yield several artifacts or only one family. A Skill can
reference multiple Tools or use only existing host capabilities. A Tool can be retrieved without first selecting a Skill.
Tools do not contain `SKILL.md`; Skills continue to follow the standard package contract with `SKILL.md` as the entrypoint.

When a suitable Tool implements the complete computation, a similar task may need one model request to choose the Tool
and another to produce the final answer. Complex tasks may still need a Skill, multiple Tools, or native host capabilities.
Two requests is a measurable outcome target, not an API guarantee for arbitrary tasks.

# Guide-level explanation

## Explicit selection of teaching traces

The user selects a complete execution whose answer has been confirmed correct. The host submits the question, final
answer, and real tool-call names, arguments, results, and identities to the target Scope. Failed intermediate attempts
may remain in the trace; the importer is responsible for confirming final correctness.

“Complete and correct” is a precondition of this learning entrypoint, not a claim that PowerContext can prove arbitrary
answers correct. The server checks structure, size, identities, and referenced execution evidence. Question-and-answer
pairs alone are unsuitable for this entrypoint. It does not invent missing results or automatically rerun the user's
environment to reconstruct a trace.

Import returns a LearningRun while processing continues in the background. Users can inspect each candidate's publication,
deferral, or rejection and the stage responsible. Published outputs have exact ArtifactRefs. Later imports can add knowledge
or revise the same capability while preserving earlier revisions.

## Use in a new task

For a task that totals a customer's consumption over a range of months, a generated SQL Tool may retain:

```sql
SELECT ROUND(SUM(Consumption), 6) AS total_consumption
FROM yearmonth
WHERE CustomerID = ? AND Date BETWEEN ? AND ?;
```

Its contract describes the customer ID, `YYYYMM` month encoding, inclusive period boundaries, result columns, and NULL
semantics when no rows match. The host binds model-supplied arguments and executes against live data. Teaching values
support provenance checks; they are not cached production answers.

Callers can enable any subset of `experience`, `skill`, and `tool`. A tool-oriented task may enable only Tool; a task needing
procedural guidance may enable all three. When Tool is disabled, a Skill that requires learned Tools is not returned as an
available method. These controls belong in server functions and APIs and do not require a new user interface.

If initial retrieval finds no suitable Tool, the host can also expose independent tool search to the Agent. Search returns
contracts that the host then registers and executes; PowerContext search itself does not execute them. With no suitable
artifacts, the Agent continues using its existing capabilities.

## Platform and host boundary

```text
User selects a correct trace
  -> Host imports it into a Scope
  -> PowerContext LearningRun / existing Supervisor
  -> Candidate generation, review, validation, and consolidation
  -> Artifact revision + retrieval indexes published

New task -> PowerContext prepare / tools search
         -> Experience/Skill text + Tool contracts
         -> Host registration -> Model selection -> Host data access execution -> Model answer
```

PowerContext manages evidence, artifacts, learning, and retrieval. The host manages model sessions, data-source credentials,
execution authorization, parameter binding, and result delivery. Publishing or retrieving a Tool does not grant PowerContext
database execution access or introduce a general code sandbox.

# Reference-level explanation

## 1. Relationship to existing review contracts

RFCs 0050, 0051, and 1351 establish the managed-candidate review boundary. Current Runtime already supports per-Scope opt-in
Experience/Skill automatic approval: Experience covers explicit generation and scheduled incubation, while Skill covers
candidates generated from approved Experience. Imports, replacements, and Skills generated directly from Sources still
require explicit approval. Automatic approval reuses existing checks and records `auto_approved_by`; it grants no host
execution authority. See [per-Scope automatic approval](../docs/operate/configuration.md#automatic-approval-by-scope).

This RFC extends the learning source and its eligibility: **deployment must explicitly enable correct-trace learning and
automatic publication for the target Scope, and an authorized caller must import the traces, before Runtime can publish
candidates that pass validation.** Existing E/S automatic-approval settings alone do not enable trace learning. Basic Artifact
Create/Replace, package import, existing domain generation, and publication-target management retain their current authorization.

Upstream implementation reuses existing candidate-approval checks and automatic-approval identity records; it neither bypasses
them nor fabricates human approval. LearningRun additionally retains candidates, validation, and model-review evidence. Runtime
rechecks approval identity, evidence-read permissions, target revision, and publication conditions at write time. If approval
authority cannot be confirmed, results remain pending review or deferred; successful import alone does not authorize publication.
The model proposes content and dispositions, not final Artifact identities, Scope permissions, or host execution policy.
The reference implementation's separate learning outcomes must be adapted to this existing contract.

Independent Tool review provides quality feedback and is distinct from Review Inbox authorization. The generator may accept,
partially accept, or reject each finding and request review closure. That decision is recorded separately as
`generator_self_pass`, never as `reviewer_pass`. Deterministic validation failures always block publication. Authorized
automatic learning avoids per-candidate user confirmation without claiming that model review proves semantic correctness.

## 2. Data model and persistence

| Object | Authoritative content and lifecycle |
|---|---|
| Imported trace | Bounded, immutable Source evidence, including real trace/call IDs, arguments, and results |
| LearningRun | Idempotent request, configuration identity, candidate inventory, messages, budgets, usage, checkpoints, and per-candidate outcomes |
| Experience | Existing situation/action/outcome/lesson content and immutable revisions |
| Skill | Existing standard package, extended with exact learned Tool revision dependencies |
| Tool | Name, description, input/output JSON Schema, and executable implementation |
| Retrieval projections | Rebuildable text and vector indexes, not a second content authority |

E/S/T content shares `pc_artifacts` and `pc_artifact_heads`; provenance reuses Source/Artifact lineage, and Skill packages
reuse package storage. A new `pc_trace_learning_runs` table persists the business process rather than introducing a new
artifact table for each candidate. Vector retrieval requires derived `pc_artifact_vector_entries` and backend indexes.
A shared artifact table does not imply embedding all runtime state and vectors in a single content field.

Tool joins the generic Artifact identity and read contract through the Family registry extension mechanism. Candidates
have no retrievable ArtifactRef; only published revisions enter the read and execution path.

A SQL Tool implementation contains:

```json
{
  "kind": "parameterized_sql",
  "sql": "SELECT SUM(Consumption) AS total_consumption FROM yearmonth WHERE CustomerID = ?",
  "parameter_order": ["customer_id"],
  "dialect": "mysql",
  "database_name": "analytics"
}
```

All parameters are required scalar values and may be bound repeatedly in `parameter_order`. Parameters cannot change
identifiers or SQL structure, and the executor does not automatically apply JSON Schema defaults. Input and output schemas
must be self-contained, with no external schema references. The initial output contract uses the SQL host's `columns`, `rows`,
and `truncated` envelope. This is an explicit host limitation, not a claim of a general execution protocol.

## 3. Admission, scheduling, and recovery

Import idempotency is scoped to Scope, initiating principal, and `idempotency_key`. The same key and content reuse the Run;
different content with the same key conflicts. A batch accepts at most 32 traces, each with at most 256 tool calls, and at
most 4 MiB of serialized request content. Tool examples refer to actual calls by `trace_id/call_id/query_index`, without
inventing identities for reconstructed subcalls.

`tool.trace-learning.v1` is a processing binding of the existing Supervisor. The Supervisor supplies dispatch, worker
lifecycle, budget isolation, Lease, and fencing. LearningRun stores processor business state; it is not another scheduler
or a duplicate Job system. Work for the same scheduling key remains single-flight; different Scopes may run concurrently
under Supervisor policy. Parallel learning across traces in one Scope is not guaranteed, and manually merging multiple
SQLite shards is not part of the product protocol. This binding registers the proposed Tool-family processor rather than
adding a second binding for Experience or Skill. The Supervisor schedules work; the learning processor selects traces,
calls models, and advances candidates, while the owning services retain approval and Artifact-write responsibilities.

Run states are `queued/running/succeeded/failed`. Candidates independently pass through generation, review, repair, and
publication, ending as `published/rejected/deferred`. A `succeeded` Run may include deferred candidates; callers must inspect
`candidate_outcomes`. Failure of one candidate does not undo other published artifacts.

Workers recover from persisted candidates and messages and skip published candidates. Model usage is reserved durably
before a request; a lost response conservatively retains its reservation rather than becoming a free retry. Checkpoints
carry prompt and configuration identities, so upgrades cannot silently reinterpret old conversations as a new protocol.
Explicit resume can continue recoverable candidates in a terminal Run, retaining evidence, usage, and audit records without
rediscovering the entire inventory.

## 4. Candidate discovery, consolidation, and production

Before learning, full-text and vector retrieval find relevant active artifacts in the same Scope, readable by the caller
and compatible with the host profile. The model proposes a bounded candidate inventory covering complete computations,
reusable substeps, business judgments, and methods. Tool candidates receive initial generation opportunities before
Experience/Skill; additional repairs rotate across candidates so one candidate cannot consume the entire budget.

A Skill should describe a method supported by the actual execution. Loaded host guides, schema descriptions, and tool
documentation are background evidence, not automatically a newly learned general Skill. Its description states the problem
it solves and necessary conditions. Concrete table names, tool dependencies, and procedures belong in the body or dependency
structure. Similar business entities or parameters alone do not establish that two methods are equivalent.

After generation, the candidate becomes a retrieval query for history in the same Family, including artifacts already
published earlier in this Run. A separate consolidation decision compares objectives, input semantics, computation, and
output contracts. The same capability may revise one ID; different capabilities remain separate. Model similarity judgments
do not authorize replacement: target heads are checked with CAS, and a reuse key cannot silently overwrite unconfirmed
history. This process does not automatically merge two existing historical IDs into one.

A consolidation dispute retains the candidate as `consolidation_disputed` and leaves the existing artifact available.
The initial design does not silently publish a duplicate capability on dispute. This can reduce production in that Run and
requires later recovery or explicit resolution; it is a recorded tradeoff, not successful publication.

## 5. Parameter plans, independent review, and validation

Generation of a new SQL Tool produces a parameterization plan. The model selects one complete successful SQL statement
and classifies each literal as a parameter or a retained constant. Code applies replacements by original text position to
produce placeholders, binding order, and an original-value example while preserving the rest of the SQL. Identical values
in different expressions can have different roles; positions that must vary together share a parameter.

A value used in a teaching question is not necessarily fixed. Top N, time windows, and queried entities are usually variable
inputs. Whether rounding precision, algorithm definitions, or business rules are constants depends on their computational
role. Calling something “fixed” in a description is not evidence by itself.

The independent reviewer sees the Tool name, description, schemas, implementation, implementation literals, and bounded
property-input check results. It does not see the teaching question, reference answer, trace, example answers, or generator
conversation. The description is itself under review. Review focuses on complete invocation guidance, consistent input/output
contracts, and omitted parameterization within the same algorithm. Optional performance refactoring, diagnostic columns,
and hypothetical feature expansion are not mandatory repairs.

The generator repairs using its saved original messages and provides exactly one disposition and reason per current finding.
Review format failures, deterministic-validation repairs, and semantic repairs have separate allowances while sharing the
Run request budget. Format retries do not add functional repair rounds; replacing single quotes cannot fix truncated JSON.

Validation has three layers:

1. **Structure and execution restrictions.** Valid schemas, parameter coverage, placeholder counts, a single read-only SQL
   statement, and allowed host/database bindings.
2. **Recorded-path consistency.** Reconstruct SQL with original example parameters and compare its normalized AST with the
   recorded successful SQL. Check output schemas against available result envelopes and preserve historical examples when
   updating an existing Tool.
3. **Host outcome evaluation.** Independently execute original and changed-parameter tasks to assess answers, steps, and
   latency. This is acceptance work, not automatic execution during ordinary learning.

The second layer establishes only covered recorded paths, not all parameter roles, and does not require changing production
tables to reproduce historical values. `covered_path_verified` and `live_execution_verified` must remain distinct. Ordinary
import result checks are not a strict completeness certification.

The reference implementation lets the generator close review with `self_pass` after responding to all findings, subject to
deterministic validation. An experiment found a same-value literal-role binding error that passed original-value replay.
Upstream implementation acceptance must therefore cover this regression: when review identifies a mismatch between contract
and implementation, show the assembled SQL and the positions affected by each parameter; passing the teaching example is
not evidence that this factual dispute is resolved. Further automatic verification of disputed semantics remains open.
This RFC promises neither a general semantic prover nor mandatory third-party arbitration on every round.

## 6. Publication and dependencies

Each candidate publishes independently. Generation and embedding occur outside database transactions. After content identity
checks, a short transaction writes the Artifact revision/head, lineage, Skill package, text index, configured vector index,
and candidate state together. Indexing is part of publication, not an asynchronous follow-up job after an artifact becomes
visible. Publication failure preserves consistency of the old head and indexes.

Skill `tool_keys` resolve to exact ArtifactRefs of Tools published in the current Run. A Skill is deferred when a dependency
has not published, while independent Experiences and other Tools may publish. After a Tool recovers successfully, Skills
blocked only by that dependency can continue. Dependency redirection caused by consolidation commits with Tool publication;
an incompatible old Tool cannot stand in for the new dependency.

Exact dependencies cannot silently become the latest revision. The initial selector loads only compatible active heads;
a Skill pinned to an older Tool revision is skipped when its dependencies cannot be satisfied. This preserves correctness
at the cost of availability. Historical exact-dependency resolution and validated Skill dependency upgrades are explicit
follow-up work, not capabilities claimed as implemented here.

## 7. Hybrid retrieval and context assembly

Retrieval selects published artifacts in the same Scope and compatible with the host profile, then checks read authorization
before delivery. The reference implementation ranks and selects before authorizing selected artifacts. An unreadable selection
fails the request rather than being skipped and replaced. Skill model filtering also authorizes candidates before model input.
Artifact vectors are indexed on publication; each query computes its query vector without a new query-result cache.
Retrieval text is defined by Family:

| Family | Text used for full-text and vector retrieval |
|---|---|
| Experience | Situation, action, outcome, and lesson |
| Skill | Name and description, excluding workflow body and examples |
| Tool | Name, description, and input/output schemas, excluding SQL literals |

Fusion uses weighted, normalized RRF with ranks starting at 1 and `k=60`:

```text
score = 61 * (fts_weight / (60 + fts_rank)
              + vector_weight / (60 + vector_rank))
             / (fts_weight + vector_weight)
```

A missing channel contributes zero. `min_rrf_score` is an inclusive post-fusion threshold. Low-scoring candidates do not fill
unused slots, and empty results are valid. With weights 1:2, for example, a candidate appearing only at full-text rank 1
scores 1/3. An RRF score is neither cosine similarity nor a relevance probability.

Vector admission and the RRF threshold are separate conditions. With vectors configured, the reference implementation's
default similarity floor is 0.3; setting vector weight to zero does not disable it. If a configured vector request fails,
full-text fallback retains the vector weight in the RRF denominator. With no vector capability configured, full-text-only
scores are normalized without it. These retrieval states must be distinguishable rather than silently inflating scores on failure.

Assembly selects an applicable Skill and its exact dependencies, then allows independently matched Tools into remaining
capacity. Selecting a Skill must not disable independent Tool retrieval. Explicit Skill dependencies need not independently
meet the Tool RRF threshold, but remain subject to authorization, host compatibility, count, and byte limits. Missing
dependencies, name conflicts, or insufficient budget skip the Skill rather than truncating a Tool's parameter contract.

The initial limits are one Skill, two Experiences, and three Tools by default; callers can request one to eight Tools,
including Skill dependencies. These are assembly limits, not guarantees of applicable content. Disabling Experience must
also prevent ordinary context assembly from reintroducing it.

Additional model-based Skill applicability filtering is off by default and opt-in per request. It compares the query with
name/description, not the body. When enabled without an explicit Skill similarity floor, the reference implementation omits
the default 0.3 Skill floor and delegates candidate filtering to the model. An explicit floor and the RRF threshold still
apply. Filter failure withholds Skills while leaving independent E/T available; opting in without a configured model yields
a capability-unavailable error. This switch does not change Memory search and is not a dedicated document-scoring Rerank API.

Hosts should send task intent as the retrieval query. Answer formatting, generic system instructions, and evaluation
contracts can remain in host context without being appended to retrieval input. The reference experiment observed different
results between an original question and the same question with an appended output contract. The initial implementation
does not automatically extract query intent for callers.

## 8. HTTP and SDK contract

These are target API additions and extensions. The reference implementation exercises the corresponding workflows; current
upstream master does not provide these learning fields or endpoints. `host_profile.kind` uses the neutral target value
`sql_host`, without promising wire compatibility with the experimental host identifier. Current `PrepareContextRequest`
and `PreparedContext` forbid undeclared fields. Implementation must first extend `openapi/powercontext.yaml` and generate
SDKs; adding fields only to Runtime responses is insufficient.

| Method and path | Semantics |
|---|---|
| `POST /v1/scopes/{scope_id}/trace-learning` | Idempotent import; 202 while queued/running, 200 for a terminal idempotent result |
| `GET /v1/scopes/{scope_id}/trace-learning/{run_id}` | Run, usage, exact output refs, and candidate outcomes |
| `POST /v1/scopes/{scope_id}/trace-learning/{run_id}/resume` | Explicitly resume selected recoverable candidates with additional bounded budgets |
| `POST /v1/context/prepare` | Optionally return learned text and callable Tools |
| `POST /v1/tools/search` | Search Tools only, returning `{"tools": [...]}` without execution |

An import has top-level `idempotency_key`, `host_profile`, and `traces`. Each trace contains `trace_id`, `question`,
`tool_calls`, `final_answer`, and optional `context`. Each call contains `call_id`, `name`, `arguments`, `result`, and
`succeeded`. Initially, `host_profile.kind` accepts only `sql_host`, with the actual `dialect` and `database_name`.

A complete prepare request:

```json
{
  "scope_id": "analytics",
  "query": "Total consumption for customer 42 from January through March 2026",
  "assembly": {"sections": []},
  "max_bytes": 32768,
  "learned_families": ["experience", "skill", "tool"],
  "host_profile": {"kind": "sql_host", "dialect": "mysql", "database_name": "analytics"},
  "tool_limit": 3,
  "learned_skill_rerank": false,
  "learned_retrieval_options": {"fts_weight": 1, "vector_weight": 2, "min_rrf_score": 0.8}
}
```

The 0.8 threshold illustrates a configuration, not a universal recommendation. Omitted fusion options default to weights
1:1 and RRF threshold zero. `learned_families` accepts any unique subset, including an empty array to disable all three.
When omitted, the experimental compatibility field `learned_tools` applies: false by default, or true to enable all three. `max_bytes` remains
8000 by default, with a range of 512–32768; hosts can raise it without changing the PowerContext default.
`learned_tools` is also a proposed addition, not an existing mainline API field.

Responses retain `powercontext.prepared-context.v1` and add optional `learned_context`: Experiences carry `ref/text`, Skills
carry `ref/instructions/tool_dependencies`, and Tools carry `ref` plus full ToolContent. Ordinary text and learned content
share the request budget. Existing `content_bytes` measures only ordinary content, not the entire response. The new field is
omitted only when `learned_families` is omitted and `learned_tools` is false, preserving existing client behavior. An explicit
empty family array still opts into the extended response shape, with `learned_context` set to null. Existing lifecycle clients
strictly validate the original fields, so only clients supporting the learning extension may explicitly enable it.

Existing `include_receipt` receipts remain available and distinguish learning retrieval, selection, and omission reasons;
operational logs do not contain artifact bodies. Existing `include_reuse` supports only specific contexts with complete
dependencies; the initial scope does not automatically include learned Tools in reuse evidence. Combining the learning
extension with `include_reuse=true` returns an explicit unsupported error rather than ignoring either option or reusing an
old binding. Compatibility tests cover legacy defaults, explicit learning disablement, enabled learning, and this combination.
Any new response discriminator must be reviewed together with generated clients.

Independent Tool search accepts the same `scope_id/query/host_profile/max_bytes/learned_retrieval_options`. Its count field
is `limit`, default 3 and maximum 8. It does not accept E/S selection or Skill-filter options.
Prepare additionally accepts `learned_skill_min_similarity` to override the Skill vector floor within 0–1; this is not the
RRF threshold.

A resume request:

```json
{
  "idempotency_key": "finish-consumption-tool",
  "candidates": [{"family": "tool", "key": "customer_consumption_total"}],
  "additional_model_calls": 16,
  "additional_repair_rounds": 2,
  "timeout_seconds": 1800,
  "use_current_configuration": false
}
```

Only the initiating principal, still authorized to contribute, may resume. Running, published, and nonrecoverable candidates
cannot be resumed. The same resume key does not add budget twice. Configuration changes are rejected by default; explicit
permission to use current configuration retains historical identities and results.

## 9. Host execution and authorization

The SQL host registers Tool names, descriptions, and input schemas with the model. Execution wrappers use SQL and database bindings.
Before execution, they validate arguments, read-only mode, current data source and permissions, database/dialect compatibility,
single-statement read-only SQL, and name conflicts. The existing Data Gateway executes the parameter-bound query. Receipts
retain the exact ref, arguments, SQL template, result, and completeness markers; they are not a complete recording of the
statement ultimately submitted by the database driver.

Answer correctness and successful Tool execution are recorded separately. Execution success establishes that the program
ran, not that the model interpreted its result correctly. If a Tool is incompatible or fails, the host may fall back to native
tools without silently modifying the published program or switching databases.

New Tools returned by active search must be registered dynamically before subsequent model invocation. Independent calls
may be chosen in one model response. Data-dependent calls normally require another decision unless the combined computation
is already encoded in a Tool. No dynamic DAG orchestration API is added in this initial design.

Reads follow Scope permissions; publication rechecks the initiator, sources, and target write permissions. Traces, model
messages, and SQL results may contain business data and follow deployment access and retention policies. Credentials do not
belong in Tools or Skills. Blind review reduces teaching-context bias but does not replace authorization or prompt-injection
defenses. Learned text does not become system authority.

## 10. Budgets and compatibility

Reference default Run budgets follow. Experiments may override them; larger experimental budgets are not product defaults.

| Configuration | Default |
|---|---:|
| Model request limit per Run | 128 |
| Candidate limit per Family | 32 |
| Semantic repairs / deterministic repairs / additional review retries per candidate | 4 / 2 / 1 |
| Output tokens per request / input and messages character budget | 16000 / 400000 |
| Run deadline | 1800 seconds |
| Historical retrieval limit per learning lookup | 30 |
| Queued and running Runs per Scope | 32 |

Format repair attempts are configurable and count toward provider-request budgets. All learning requests, including discovery,
consolidation, review, and repair, share one usage ledger. Learning and online solving costs are reported separately: fewer
online steps do not by themselves establish lower lifecycle cost.

Learning is disabled by default. Reading published artifacts and admitting new learning work should be separately controllable:
a frozen evaluation keeps reads available while disabling new admission. Persistence upgrades follow the current
[database migration process](../docs/operate/database-migrations.md): new managed resources accumulate in the single unpublished
`000` draft, with backend layouts, snapshots, and source registrations updated together. Frozen revisions remain unchanged;
startup does not create tables or backfill indexes. Experimental databases are not released-version upgrade sources and
cannot be stamped as current; any import requires separate validation preserving exact identities and evidence.
Existing Artifact identities, historical revisions, and lineage remain unchanged. Explicit maintenance can backfill missing vectors after
checking content digests; maintenance does not regenerate or rewrite artifacts. Queries compute query vectors normally.

This proposal does not require merging the entire experimental branch into master first. Upstream implementation should
introduce the Tool family, learning processor, atomic index publication, retrieval APIs, and host adapter in dependency order,
regenerating OpenAPI clients. Experimental configuration and checkpoint compatibility require separate validation.

# Evaluation and acceptance

## Reference experiment

The SQL-host experiment on 2026-09-27 imported 22 existing complete, correct teaching traces. The task set contained 23 teaching
replay positions and 23 generalization positions, mostly parameter changes with one paraphrase of an existing question.
This primarily tests reuse of established computations, not transfer to entirely new methods. One teaching position lacked
an eligible trace and remained in the denominator. Generalization questions did not enter learning. Learning used one Scope, one SQLite database,
and the native Supervisor. After freezing the pool, EST and T each ran every question once in independent sessions.

Learning and evaluation used the same DeepSeek service model; retrieval used text-embedding-v4 with 1024 dimensions.
Evaluation used fixed concurrency 6, 900 seconds per task, and at most 20 actual model requests. Learning allowed 2700 seconds
and 192 requests per Run, substantially more than the online budget. Tools executed against MySQL with no manually rewritten
artifact injection, and database digests were unchanged.

| Metric | Historical A: no PC learned artifacts | EST | T |
|---|---:|---:|---:|
| Teaching replay correct / 23 | 21 | 21 | 21 |
| Generalization correct / 23 | 18 | 20 | 20 |
| Total correct / 46 | 39 | 41 | 41 |
| Total model requests, including failed positions | 303 | 133 | 119 |
| Mean model requests across all tasks | 6.59 | 2.89 | 2.59 |
| Median task duration | 66.0 s | 21.0 s | 18.7 s |
| Mean initial PC retrieval duration per task | 0 | 5.09 s | 6.26 s |

Model requests include final answers, retries, and compaction, not just Tool calls. Both EST and T had one incorrect answer,
two timeouts, and two unresolved answer-granularity cases, all retained in the denominator. Across the 38 tasks correct in
A, EST, and T, request totals were 245/97/84; EST used 60.4% fewer than A. Across 41 tasks correct in both EST and T, totals
were 105/90; the numbers correct within at most two requests were 22/37.

Learning produced 94 candidates, 80 candidate publication events, and 14 deferrals, leaving 66 active artifacts: 20E, 14S,
and 32T. Publication events include revisions of the same artifact and are not distinct artifact counts. Learning recorded
308 model calls, approximately 248.4 minutes of summed Run execution time, and a 10.7-minute median. Offline learning cost
must remain visible in the evaluation.

These results are directional evidence with material limitations:

- A is a historical baseline with concurrency 4, a different runtime period, and a different host version. Latency differences
  are not strict causal speedup measurements.
- EST/T share a frozen pool, but disabling Skill also changes dependency-based Tool allocation. Initial Tool sets differ
  on 26/46 tasks, so this is not a text ablation with fixed Tool sets.
- One run per task and group does not establish stability or transfer to other domains.
- Learning included recorded code-phase changes; the traces were not all processed by one source snapshot.
- T returned three Tools for all 46 tasks, but only 37 qualify as complete or equivalent main-tool reuse without a known
  binding defect. Another Tool passed original-value replay while failing changed-parameter generalization.
- The model service, database, and raw business traces are not published with this RFC. These figures are not an independently
  reproducible public leaderboard.

The reference PC implementation is pinned at
[2e0584d5](https://github.com/frf12/powercontext/tree/2e0584d5a4a21715dd27ebb8824e80cb5073331c).
Its [workflow documentation](https://github.com/frf12/powercontext/blob/2e0584d5a4a21715dd27ebb8824e80cb5073331c/docs/en/docs/workflows/learn-from-traces.md)
and tests support implementation review, not independent reproduction of product effectiveness.

## Known gaps and upstream acceptance

| Observed issue | Boundary / acceptance requirement |
|---|---|
| Customer ID and ROUND precision both equal 6; a wrong parameter plan passed original-value replay, and self-pass rejected the reviewer's finding. | Preserve rejection of out-of-scope feedback; add literal-role and changed-parameter regressions and show actual binding positions. Original-value checks do not prove generalization. |
| A customer-classification-at-time Tool was incorrectly associated with an annual-decline Tool and deferred on consolidation dispute. | Do not overwrite incompatible capabilities. Exercise candidate recovery and conflict handling separately and report capabilities that remain unpublished. |
| A complex SQL parameter plan repeatedly produced incomplete JSON. | Retain failures and repair conversations. Validate a shorter output protocol and context; merely adding budget is not a demonstrated fix. |
| The original question found a Tool that a query with an appended answer-format contract did not return. | Compare actual host queries with API tests; separate retrieval intent from formatting and record candidates, not only hit counts. |
| A Skill pins a historical Tool revision while selection loads only active heads. | Currently skip it; retain the availability limitation until historical resolution or validated upgrades exist. |

Upstream implementation should include minimal trace fixtures without private data, covering changed parameters, identical
values in different roles, read-only restrictions, permission changes, duplicate imports, worker recovery, partial publication,
candidate resume, index-failure rollback, empty retrieval, and disabled families. Acceptance should verify production,
retrieval, registration, invocation, execution, and full-answer correctness separately; a successful Run, HTTP 200, or
successful execution is not a substitute. Report generalization separately from replay, retain timeout/request-budget
failures in denominators, and preserve original network-failure records when retrying.

# Drawbacks

Offline learning can consume considerable model time and tokens without guaranteeing a reusable Tool from every correct
trace. Incorrect parameterization or consolidation can propagate one mistake to later tasks; blind review and recorded-path
checks retain semantic blind spots. Multiple families, revisions, and exact dependencies complicate recovery and index
consistency. More retrieved Tools also increase context and model-selection load.

Automatic publication extends existing per-Scope authority to direct trace learning and must be an explicit upstream design decision.
The initial implementation is tied to the SQL host; success with one host does not solve tool distribution and execution
environments for all Agents.

# Rationale and alternatives

- **Generate only Experience/Skill.** Useful for judgments and procedures, but leaves computation construction to the model.
  Preserve those capabilities while adding independently callable Tools.
- **Cache questions and answers.** Exact repeats may be faster, but changed parameters and live data cannot safely reuse the
  result. This design retains the computation instead.
- **Put programs only in Skill packages.** Packages may still contain scripts. A separate Tool Artifact provides an exact
  contract, independent retrieval, and host registration without tying every invocation to a Skill body.
- **Require human approval for every candidate.** Retain that policy on existing management paths; controlled automatic
  learning from explicitly imported correct traces reduces per-candidate confirmation overhead.
- **Require unlimited reviewer satisfaction or arbitration on every round.** These approaches can expand scope and exhaust
  production budgets. Use bounded feedback and auditable closure, while retaining targeted improvements and acceptance
  requirements for known factual disputes.
- **Create a separate learning service and scheduler.** This duplicates budget, recovery, and storage mechanisms. The learning
  processor reuses the Supervisor, and LearningRun persists business checkpoints.

# Prior art

PowerContext's [Experience/Skill RFC](0051_experience_skill_artifact_families.md) defines cross-task evolution of method
knowledge. The [Skill Package RFC](1351_standard_skill_package_lifecycle.md) separates standard packages from host execution
authority. [Topic Memory](1417_topic_memory.md) establishes retrieval-assisted consolidation and index publication, and the
[Supervisor RFC](1515_artifact_processing_supervisor.md) defines the scheduling boundary. This proposal applies those
capabilities to explicitly imported correct traces and adds independently executable Tools, parameterization, and the
online invocation path rather than redefining the underlying infrastructure.

Policies in [Memory Rerank](0080_memory_search_reranking.md) and
[Decision-model Rerank](1745-decision-model-rerank-seam.md) are unchanged. Request-level learned-Skill applicability filtering
is an optional learned-context step, not a replacement for the cross-Family inference port.

# Unresolved questions

1. Does upstream accept extending automatic approval to explicitly imported correct traces, or should deployment policy be
   narrower? This RFC recommends explicit per-Scope opt-in and reuse of existing approval checks, with no request-level bypass of other review paths.
2. What additional evidence should close a factual review finding rejected by the generator? Current deterministic checks
   miss some role-binding errors. Actual implementation and changed-parameter evidence are needed; this is not solved yet.
3. Should exact historical dependencies be resolved on demand, or should validated Skill revisions follow active Tool heads?
   The current guarantee is to skip unsatisfied dependencies rather than silently substitute them. Both improvements require
   further validation.

# Future possibilities

Other parameterized programs and host adapters can extend the design while preserving Artifact contracts and host execution
authority. Complex tasks may compile existing tools into one invocation or introduce explicit data-dependency orchestration,
with separate execution, budget, and failure contracts. Controlled usage feedback and regression checks could propose
successor revisions. Initial continuous learning remains restricted to user-imported correct traces.

These directions are neither prerequisites for accepting this RFC nor capabilities established by the current experiment.
