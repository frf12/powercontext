---
title: 从正确执行轨迹学习 Experience、Skill 与 Tool
description: 显式导入正确轨迹，通过现有 Supervisor 生成、演化和召回可复用的方法与可执行工具。
---

- Proposal Name: `trace_learning_and_reusable_tools`
- Start Date: 2026-09-28
- RFC PR: 尚未创建

# Summary

本 RFC 提议让用户选择完整、正确的 Agent 执行轨迹，显式导入 PowerContext，由既有
`ArtifactProcessingSupervisor` 驱动后台学习，生成或修订三种互补制品：Experience 保存可复用判断，
Skill 描述解决一类问题的方法并引用工具，新增的 Tool Family 保存带参数契约的可执行程序。
后续任务通过全文与向量融合检索获得相关制品；宿主把方法文本加入上下文，把 Tool 注册为模型可调用的工具，
在自己的执行环境中使用当前数据完成计算。目标是在保持正确性的同时减少重复推理，而不是复用旧答案。

首个实现范围为 SQL 分析宿主和只读、单语句参数化 SQL。LearningRun、候选修复、合并及检索复用既有
Scope、Artifact Revision、lineage、持久化和调度机制。只有显式导入触发学习；普通问答和检索不自动学习。
通用 Python、HTTP、MCP 执行器以及任意工具编排不属于首版。

参考实现已经完成真实宿主实验，但尚未成为上游公开契约。本 RFC 区分目标契约、参考实现和已知缺口；
接受本 RFC 不等于认定所有生成工具已通过泛化验证。

## 与当前 PowerContext 的关系

提案以 2026-12-07 的上游 `master`（`68b0ededcf5f6d82095ba59f35eef06d88057bc6`）为集成基线。
当前已经提供 Experience/Skill 生成、Skill 包与检索、按 Scope 启用的自动审批、统一 Artifact 存储及 Supervisor；
新增部分是正确 trace 的显式学习入口、独立 Tool Family、参数化生成与审查，以及三类制品的联合调用协议。
文中的 2026-09-27 实验用于说明参考实现的效果和局限，不表示已验证最新主干上的实现。

本提案扩展 [Candidate Review](0050_artifact_candidate_review_inbox.md)、
[Experience 与 Skill](0051_experience_skill_artifact_families.md)和
[Skill 包生命周期](1351_standard_skill_package_lifecycle.md)的显式轨迹学习路径，
以及 [PreparedContext](1489_prepared_context_text_assembly.md)的可选学习上下文。
继续复用 [Source 与 Artifact API](1437_source_artifact_rest_api.md)、
[Topic Memory](1417_topic_memory.md)、[Artifact Processing Supervisor](1515_artifact_processing_supervisor.md)
和 [Artifact Family 注册](1549_artifact_family_unification.md)。历史 RFC 描述设计意图；
已发布行为以当前源码及公开 API 为准，本 PR 仅提出方案。

# Motivation

Agent 即使完成过类似任务，仍可能重复描述表结构、确认编码、推导算法、编写 SQL 和检查结果。
保存最终答案无法适应参数和生产数据变化；保存文字经验能减少探索，却仍要求模型重新完成部分计算设计。

需要把一次成功执行中的知识按用途保存：

| 制品 | 解决的问题 | 例子 |
|---|---|---|
| Experience | 哪些判断和约束值得复用 | 月度事实表的单月取值与跨月求和采用不同聚合方式 |
| Skill | 这一类问题应如何组织求解 | 识别两个客户及月份，调用消费查询，再比较结果；仅在输入未知时探查 |
| Tool | 哪段已经成功执行的计算可以直接复用 | `customer_consumption_total(customer_id, start_period, end_period)` |

三者不是固定的串行产物链。一个 trace 可以形成多个制品，也可以只形成其中一类。Skill 可以引用多个
Tool，也可以只使用宿主已有能力；Tool 可以独立召回，不需要先找到 Skill。Tool 不包含 `SKILL.md`，
Skill 仍遵循既有标准包契约，并以 `SKILL.md` 为入口。

对于已经形成完整工具的相似任务，模型有机会用一次请求选择工具、一次请求生成最终回答。复杂问题仍可能需要
Skill、多个 Tool 或宿主原有能力。两次请求是可测量的效果目标，不是 API 对任意任务的保证。

# Guide-level explanation

## 显式选择教学轨迹

用户在宿主中选择一次已经确认正确的完整执行，宿主向目标 Scope 提交问题、最终答案，以及真实工具调用的
名称、参数、结果和调用身份。失败的中间尝试可以保留，最终正确性由导入方负责确认。

“完整、正确”是这一学习入口的使用前提，不表示 PowerContext 已拥有能自动证明任意答案正确的判分器。
服务端检查结构、大小、身份及被引用的执行证据；仅有问题和答案的材料不适合该入口。它不会猜测缺失结果，
也不会为了补 trace 自动重跑用户环境。

学习入口返回 LearningRun，后台继续处理。用户可以检查每个候选是否发布、暂存或拒绝，以及发生在哪个阶段。
已发布结果以精确 ArtifactRef 标识。后续导入新的正确 trace，可以补充经验或修订同一能力；原 revision 保留。

## 在新任务中使用

以“统计客户在若干月份内的消费总额”为例，生成的 SQL Tool 可以保留：

```sql
SELECT ROUND(SUM(Consumption), 6) AS total_consumption
FROM yearmonth
WHERE CustomerID = ? AND Date BETWEEN ? AND ?;
```

调用契约说明客户 ID、`YYYYMM` 月份编码、包含起止月份的边界、返回列及无数据时的 NULL 语义。
宿主收到模型给出的参数后绑定并执行 SQL，返回实时结果。教学时的数值只用于核查生成来源，不作为生产答案。

调用方可以按任务选择 `experience`、`skill`、`tool` 的任意子集。例如，工具优先的任务可以只启用 Tool；
需要流程指导的任务可以启用三者。关闭 Tool 时，需要学习 Tool 的 Skill 不会作为可用方法返回。
这些选择通过服务端函数和 API 控制，不要求增加产品页面。

首轮未找到合适工具时，宿主还可以向 Agent 暴露独立工具搜索。搜索返回契约，随后由宿主注册和执行；
PowerContext 的搜索接口本身不执行工具。没有适用制品时，Agent 继续使用原有能力。

## 平台与宿主边界

```text
用户选择正确 trace
  -> 宿主提交到 Scope
  -> PowerContext LearningRun / 既有 Supervisor
  -> 候选生成、审查、验证、合并
  -> Artifact revision + 检索索引发布

新任务 -> PowerContext prepare / tools search
       -> Experience/Skill 文本 + Tool 调用契约
       -> 宿主注册工具 -> 模型选择 -> 宿主数据访问层执行 -> 模型回答
```

PowerContext 管理证据、制品、学习和检索。宿主管理模型会话、数据源凭据、执行权限、参数绑定和结果回传。
PowerContext 不因发布或召回 Tool 而获得数据库执行权限，也不新增通用代码沙箱。

# Reference-level explanation

## 1. 与既有审核契约的关系

RFC 0050、0051 和 1351 建立了受管候选的审核边界。当前 Runtime 已支持按 Scope 显式开启 Experience/Skill
自动审批：Experience 覆盖显式生成与定时孵化，Skill 覆盖从已批准 Experience 生成的候选；导入、替换和直接
从 Source 生成的 Skill 等路径仍需显式审批。自动审批复用既有检查并记录 `auto_approved_by`，不授予宿主执行权。
详见[按 Scope 自动审批](../docs/operate/configuration.md#按-scope-自动审批)。

本 RFC 扩展的是学习来源及其适用范围：**部署须针对目标 Scope 显式启用正确 trace 学习及自动发布，且由
有权限的调用方导入轨迹，Runtime 才可自动发布通过检查的候选。**现有 E/S 自动审批配置本身不隐式开启
trace 学习。基础 Artifact Create/Replace、包导入、既有领域生成和发布目标管理保留各自当前授权语义。

上游实现复用既有候选审批检查和自动审批身份记录，不绕过它们，也不伪造人工批准。LearningRun 额外保存
学习候选、验证和模型审查证据；Runtime 在写入时重新检查审批身份、来源读取权限、目标 revision 及发布条件。
不能确认审批权限时保留待审或暂存结果，不能仅因导入成功就发布。模型提出内容与处理意见，不分配最终 Artifact
身份，不决定 Scope 权限，也不能改变宿主的执行策略。参考实现独立保存学习 outcome 的方式需要适配这一现有契约。

Tool 独立审查是质量反馈，区别于 Review Inbox 的授权操作。生成者可以逐项接受、部分接受或拒绝意见，
并请求结束审查；该决定单独记录为 `generator_self_pass`，不能写成 `reviewer_pass`。
确定性验证失败始终阻止发布。已授权的自动学习避免要求用户逐项点击确认，但不声称模型审查能证明语义正确。

## 2. 数据模型与持久化

| 对象 | 权威内容与生命周期 |
|---|---|
| 导入 trace | 有界、不可变的 Source 证据；保留真实 trace/call ID、参数和结果 |
| LearningRun | 幂等请求、配置身份、候选清单、messages、预算、用量、检查点和逐候选 outcome |
| Experience | 沿用 situation/action/outcome/lesson 内容及不可变 revision |
| Skill | 沿用标准 Skill 包；新增对学习 Tool 精确 revision 的依赖 |
| Tool | name、description、input/output JSON Schema 和执行实现 |
| 检索投影 | 可重建的文本和向量索引，不是另一份制品内容权威 |

E/S/T 的内容共用 `pc_artifacts` 与 `pc_artifact_heads`，来源和血缘复用 Source/Artifact lineage。
Skill 包复用包存储。新增 `pc_trace_learning_runs` 保存业务过程，不为每个候选新建一种制品表。
向量检索需要派生的 `pc_artifact_vector_entries` 及后端索引；“共用制品表”不表示把所有运行状态和向量塞入
一个内容字段。

Tool 作为新增 Family 接入通用 Artifact 身份与读取契约，并沿用 Family registry 的扩展方式。
候选没有可召回的 ArtifactRef；只有已发布 revision 可以进入读取和执行链路。

一个 SQL Tool 的执行实现包含：

```json
{
  "kind": "parameterized_sql",
  "sql": "SELECT SUM(Consumption) AS total_consumption FROM yearmonth WHERE CustomerID = ?",
  "parameter_order": ["customer_id"],
  "dialect": "mysql",
  "database_name": "analytics"
}
```

所有参数是必填的标量值，可以在 `parameter_order` 中重复绑定；不通过参数改变表名、列名或 SQL 结构，
执行器也不自动应用 JSON Schema default。输入和输出 schema 必须自包含，不引用外部 schema。
首版返回契约使用 SQL 宿主的 `columns`、`rows`、`truncated` 信封；这是一项明确的宿主限制，不冒充通用执行协议。

## 3. 准入、调度与恢复

导入的幂等域为 Scope、发起 principal 和 `idempotency_key`。相同键和相同内容复用已有 Run；相同键和
不同内容返回冲突。每批最多 32 条 trace，每条最多 256 个工具调用，请求序列化后不超过 4 MiB。
工具示例通过 `trace_id/call_id/query_index` 指向真实调用，不重新编造拆分后的调用身份。

`tool.trace-learning.v1` 是既有 Supervisor 的 processing binding。Supervisor 提供派发、worker 生命周期、
预算隔离、Lease 和 fencing；LearningRun 作为处理器业务状态保存生成过程，不另建调度器或复制一套 Job 系统。
该 binding 注册为拟新增 Tool Family 的处理器，不给 Experience/Skill 各自再注册第二个 binding。
Supervisor 只负责调度，学习处理器负责选择 trace、模型调用及候选推进；审批和 Artifact 写入仍由相应服务执行。
同一调度键的工作保持 single-flight，不同 Scope 可按 Supervisor 策略并行。一个 Scope 中的多个 trace
不承诺并行学习，也不采用多 SQLite 分片后人工合并作为产品协议。

Run 状态为 `queued/running/succeeded/failed`。候选独立经历生成、审查、修复和发布，终态为
`published/rejected/deferred`。`succeeded` 可以包含部分候选暂存，调用方必须检查 `candidate_outcomes`。
一个候选的失败不撤销已经发布的其他制品。

Worker 从已持久化的候选和 messages 恢复；已发布候选跳过。模型请求前持久化预留用量，失去响应的请求保守
保留预留，不当作免费重试。检查点绑定提示词和配置身份，升级不能把旧会话静默解释为新协议。
终态 Run 可通过显式 resume 继续可恢复候选，保持原证据、用量和审计记录，不重新发现整个候选集。

## 4. 候选发现、合并与产出

学习前先从同 Scope、兼容 host profile、调用方可读的 active 制品中融合全文和向量召回相关历史。
模型提出有界候选清单，区分整题计算、可复用子步骤、业务判断和方法说明。
首轮优先为 Tool 候选提供生成机会，再处理 Experience/Skill；额外修复按候选轮转，避免单个候选耗尽全部预算。

Skill 应对应实际执行证明的方法边界。已加载的通用宿主指南、表结构和工具说明是背景证据，不能直接当作
本次学到的通用大 Skill。其 description 说明能解决什么问题和必要条件；具体表名、工具依赖和操作步骤放在
正文或依赖结构中。仅业务实体或参数相似不足以认定两个方法相同。

生成后再以候选为查询，召回同 Family 的历史制品，并考虑本 Run 已先发布的内容。独立合并判断比较目标、
输入含义、计算方法和输出契约：同能力可更新同 ID revision，不同能力保持分开。
模型的相似性判断不是覆盖权限；目标 head 用 CAS 检查，不能根据一个复用 key 静默覆盖未确认的历史。
两个已有历史 ID 不因本流程自动合为一个 ID。

合并争议保留候选并标记 `consolidation_disputed`，已有制品保持可用。首版不在争议时静默发布重复能力。
这可能损失本轮产出，需要后续恢复或明确处理；它是有记录的取舍，而不是一次成功发布。

## 5. 参数计划、独立审查与验证

新 SQL Tool 的生成输出是参数化计划。模型选择一个完整成功 SQL，为每个字面量指定“参数”或“保留常量”，
代码按原始文本位置应用替换，生成占位符、绑定顺序和原值示例，保留其余 SQL 写法。
相同数值在不同表达式中可以属于不同角色；需要联动的位置共享参数。

教学题采用某个值，不代表该值必须固定。例如 Top N、时间窗口和查询对象通常是可变输入；
舍入精度、算法定义和业务口径是否固定，要根据其计算角色判断。将“固定”写入 description 本身不是证据。

独立 reviewer 看到 Tool 的名称、说明、schema、实现、实现中的字面量，以及有界的属性输入检查结果。
它不看教学问题、参考答案、trace、示例答案或生成者会话；Tool 的 description 也是被审查对象。
审查聚焦调用所需的完整说明、输入输出契约一致性，以及同一算法内遗漏的参数化。
不把可选的性能重构、新增诊断列、假设性功能扩展当作必修要求。

生成者通过保存的原始 messages 修复，对每条当前 finding 恰好给出一次处理决定及理由。
审查格式错误、确定性校验修复和语义修复使用独立额度，同时消耗共享的 Run 请求预算。
格式重试不等于增加功能修复轮次；截断 JSON 不能通过把单引号替换为双引号修好。

验证分为三层：

1. **结构和执行限制。** 有效 schema、参数覆盖、占位符数量、单条只读 SQL、允许的宿主和数据库。
2. **记录路径一致性。** 用原示例参数还原 SQL，与记录的成功 SQL 比较规范化 AST；有可用结果信封时检查
   输出 schema，更新已有工具时继续检查历史示例。
3. **宿主中的效果评测。** 独立执行原题和变化参数，验证答案、步骤和耗时。它属于验收，不由普通学习自动执行。

第二层只证明已覆盖的记录路径，不能证明所有参数角色正确，也不要求变化的生产表重复返回历史数值。
`covered_path_verified` 与 `live_execution_verified` 必须分开表示。普通导入结果的检查不等于严格完整性认证。

参考实现允许生成者处理全部 findings 后以 `self_pass` 结束审查，仍需通过确定性验证。
实验已发现同值字面量角色错绑绕过原值回放的案例。因此上游实现验收必须覆盖这种回归：审查指出实现与契约
不一致时，应展示实际组装 SQL 和参数影响位置，不以“原题通过”作为该事实争议已经解决的证据。
如何进一步自动核实有争议的语义仍是开放问题；本 RFC 不承诺通用语义证明器，也不引入每轮必经的第三方仲裁。

## 6. 发布与依赖

每个候选独立发布。模型生成和 embedding 在数据库事务外完成；提交前核验内容身份，再在同一短事务中写入
Artifact revision/head、lineage、Skill 包、文本索引、已配置的向量索引和候选状态。
索引是发布的一部分，不先发布制品再提交一个异步“补索引任务”。发布失败保持旧 head 和旧索引一致。

Skill 的 `tool_keys` 解析为当前 Run 已发布 Tool 的精确 ArtifactRef。依赖 Tool 未发布时，Skill 暂存，
独立 Experience 和其他 Tool 仍可发布。Tool 恢复成功后，仅因该依赖被阻塞的 Skill 可继续处理。
合并引起的依赖重定向与新 Tool 发布一起提交，不能用不兼容的旧 Tool 冒充新依赖。

精确依赖不能静默改成最新 revision。首版选择器只载入兼容的 active heads；Skill 钉住旧 Tool revision 时，
会因依赖不齐被跳过。该行为保留正确性但降低可用性。历史精确依赖解析和受验证的 Skill 依赖升级属于明确的
后续工作，不在本 RFC 中假称已经实现。

## 7. 混合检索与上下文组装

检索限定同 Scope、host profile 兼容的已发布制品，返回前验证读取权限。参考实现先排序和选择，再授权所选制品；
选中不可读制品时请求失败，不自动跳过并补入下一项。启用 Skill 模型筛选时，也在发送候选给模型前授权。
保存制品时建立向量索引；每个查询计算查询向量，不新增查询结果缓存。各类检索文本如下：

| Family | 用于全文和向量检索的内容 |
|---|---|
| Experience | situation、action、outcome 和 lesson |
| Skill | name 和 description；不使用工作流正文和实例 |
| Tool | name、description、input/output schema；不使用 SQL 字面量 |

采用加权、归一化的 RRF，排名从 1 开始，常数 `k=60`：

```text
score = 61 * (fts_weight / (60 + fts_rank)
              + vector_weight / (60 + vector_rank))
             / (fts_weight + vector_weight)
```

未命中的通道贡献为 0。`min_rrf_score` 在融合后按大于等于筛选，结果不足不补入低分项，允许返回空。
例如权重为 1:2 时，只有全文首位命中的候选得分为 1/3。RRF 分数不是余弦相似度，也不是相关概率。

向量准入与 RRF 阈值是两层条件。配置向量时，参考实现默认向量相似度门槛为 0.3；把向量权重设为 0
不会取消该门槛。已配置向量但请求失败时，全文降级保留 RRF 分母中的向量权重；完全未配置向量时，仅按全文
归一化。两种情况应记录为不同检索状态，不能在降级后无声抬高分数。

组装先选择适用 Skill 及其精确依赖，再允许独立匹配的 Tool 填入剩余容量；不能因选中 Skill 而关闭独立工具
召回。Skill 的明确依赖不要求独立 RRF 分数也达标，但仍受权限、宿主、数量和字节预算约束。
依赖缺失、名称冲突或预算不足时跳过 Skill，不截断工具参数契约。

首版每次最多 1 个 Skill、2 个 Experience，Tool 默认 3 个、可请求 1～8 个，包括 Skill 依赖。
这些是组装上限，不是“保证返回适用制品”的数量。显式关闭 Experience 时，普通上下文组装也不能把它重新带回。

Skill 的额外模型适用性筛选默认关闭，可按请求启用；它只判断 query 与名称/描述，不读取正文。
启用时，若调用方没有显式指定 Skill 向量门槛，参考实现不对 Skill 候选使用默认 0.3 门槛，交由模型筛选；
显式指定的门槛和 RRF 阈值仍然生效。
筛选失败时不返回 Skill，独立 E/T 保持可用；主动启用但未配置模型时返回能力不可用错误。
这一开关不改变 Memory 搜索，也不等于专用文档评分 Rerank API。

宿主应提交任务意图作为检索 query。答题格式、通用系统提示和评测契约可保留在宿主上下文中，不必一起送入检索。
参考实验已观察到原题检索和附加输出契约后的检索返回不同；首版不会自动替调用方提取查询意图。

## 8. HTTP 与 SDK 契约

本节为新增或扩展的目标接口；参考实现已验证相应流程，不表示当前上游 master 已提供这些学习字段和端点。
`host_profile.kind` 使用中性的目标值 `sql_host`，不承诺与实验宿主的标识直接兼容。
当前 `PrepareContextRequest` 和 `PreparedContext` 均禁止未声明字段；实现必须先扩展
`openapi/powercontext.yaml` 并生成 SDK，不能只在 Runtime 返回额外字段。

| 方法与路径 | 语义 |
|---|---|
| `POST /v1/scopes/{scope_id}/trace-learning` | 幂等导入；排队或运行中返回 202，已终结的幂等结果返回 200 |
| `GET /v1/scopes/{scope_id}/trace-learning/{run_id}` | 获取 Run、用量、精确产物引用和候选 outcome |
| `POST /v1/scopes/{scope_id}/trace-learning/{run_id}/resume` | 显式恢复选中的可恢复候选，并增加有界预算 |
| `POST /v1/context/prepare` | 按需返回学习文本和可调用工具 |
| `POST /v1/tools/search` | 仅搜索 Tool，返回 `{"tools": [...]}`，不执行 |

导入请求顶层包含 `idempotency_key`、`host_profile` 和 `traces`。每条 trace 包含 `trace_id`、`question`、
`tool_calls`、`final_answer` 和可选 `context`；每次调用包含 `call_id`、`name`、`arguments`、`result`、
`succeeded`。首版 `host_profile.kind` 只接受 `sql_host`，并携带实际 `dialect` 和 `database_name`。

准备上下文的完整请求示例：

```json
{
  "scope_id": "analytics",
  "query": "计算客户42在2026年1月至3月的消费总额",
  "assembly": {"sections": []},
  "max_bytes": 32768,
  "learned_families": ["experience", "skill", "tool"],
  "host_profile": {"kind": "sql_host", "dialect": "mysql", "database_name": "analytics"},
  "tool_limit": 3,
  "learned_skill_rerank": false,
  "learned_retrieval_options": {"fts_weight": 1, "vector_weight": 2, "min_rrf_score": 0.8}
}
```

这里的 0.8 是示例配置，不是各业务通用的推荐阈值。省略融合选项时，默认权重 1:1、RRF 阈值 0。
`learned_families` 支持任意唯一子集，空数组关闭三类学习制品；省略时沿用实验兼容字段 `learned_tools`，其默认
为 false，true 表示三类都启用。`max_bytes` 默认仍为 8000，允许 512～32768；宿主可自行提高，不改变 PC 默认值。
`learned_tools` 也是本提案需要新增的字段，不是当前主干已有接口。

响应沿用 `powercontext.prepared-context.v1`，增加可选 `learned_context`：Experience 带 `ref/text`，Skill 带
`ref/instructions/tool_dependencies`，Tool 带 `ref` 和完整 ToolContent。普通文本与学习内容共同受请求预算约束；
已有 `content_bytes` 只统计普通 content，不能将其当成整个响应大小。仅当省略 `learned_families` 且
`learned_tools` 为 false 时，响应省略新字段以保留旧客户端行为；显式传入空 family 数组仍采用扩展响应，
此时 `learned_context` 为 null。旧生命周期客户端严格校验原有字段，因此只有支持学习扩展的客户端才能显式启用它。

既有 `include_receipt` 回执继续保留，并区分学习召回、选择及省略原因，不在运行日志中记录制品正文。
现有 `include_reuse` 只支持有完整依赖的特定上下文；首版不将学习 Tool 自动纳入复用证明。
同时请求学习扩展和 `include_reuse=true` 时返回明确的不支持错误，不能忽略任一选项或复用旧绑定。
兼容性测试须覆盖默认旧响应、显式关闭学习、启用学习及上述组合；如采用新的响应判别值，必须与生成客户端一起评审。

独立 Tool 搜索采用相同 `scope_id/query/host_profile/max_bytes/learned_retrieval_options`，数量参数为
`limit`，默认 3、上限 8，不接收 E/S 选择或 Skill 筛选参数。
`learned_skill_min_similarity` 可在 prepare 中单独覆盖 Skill 向量门槛，范围 0～1；其值不等于 RRF 阈值。

resume 请求示例：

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

只有原发起者在仍有贡献权限时可以恢复；运行中、已发布或不可恢复的候选不接受恢复。
相同恢复键不重复加预算。配置变化默认拒绝，只有显式允许才使用当前配置，并保留历史身份与结果。

## 9. 宿主执行与权限

SQL 宿主将 Tool 的名称、说明和输入 schema 注册到模型工具集合；SQL 和数据库绑定由执行包装器使用。
执行前检查参数、只读模式、当前数据源和权限、数据库/方言匹配、单条只读语句及名称冲突，然后通过既有
Data Gateway 执行参数绑定的查询。结果回执保留 exact ref、调用参数、SQL 模板、结果和完整性标记；
它不是数据库驱动最终提交语句的完整录制。

自然语言答案正确性与 Tool 执行成功分开记录。执行成功只说明这次程序运行成功，不证明模型正确使用了结果。
工具不兼容或失败时，宿主可以回退原有工具，不静默修改已发布程序或转向另一个数据库。

主动搜索返回的新 Tool 由宿主动态注册后才供后续模型调用。独立工具可以在一个模型响应中并行选择；
有数据依赖的调用通常需要后续决策，除非组合计算已编码成一个工具。首版不新增动态 DAG 编排接口。

读取制品遵守 Scope 权限；发布时再次检查发起者、来源和目标写权限。Trace、模型 messages 和 SQL 结果可能
包含业务数据，沿用部署的数据访问与保留策略，不将凭据放入 Tool 或 Skill。盲审减少教学上下文偏置，不代替
权限控制或提示注入防护；被学习的文本不提升为系统指令。

## 10. 预算与兼容性

参考实现的默认 Run 预算如下；实验配置可以覆盖，不能把实验大预算冒充默认值。

| 配置 | 默认值 |
|---|---:|
| 整个 Run 模型请求上限 | 128 |
| 每个 Family 候选上限 | 32 |
| 单候选语义修复 / 确定性修复 / 审查额外重试 | 4 / 2 / 1 |
| 单请求输出 token / 输入与 messages 字符预算 | 16000 / 400000 |
| Run 截止时间 | 1800 秒 |
| 每次学习期历史召回上限 | 30 |
| 每 Scope 排队与执行中 Run 上限 | 32 |

格式修复次数可配置，并计入 provider 请求预算。所有学习请求，包括候选发现、合并、审查和修复，都进入同一
用量账本。学习成本与在线解题成本分别报告；减少在线步数不等于整个生命周期已节省成本。

学习默认关闭。已发布制品的读取和新学习准入应能分别控制；冻结评测需要保留读取服务并关闭新任务准入。
持久化升级遵循当前[数据库迁移流程](../docs/operate/database-migrations.md)：新增受管资源进入唯一未发布的
`000` 草案，同步后端布局、快照及来源注册，不修改已冻结修订，也不在启动时建表补索引。
实验数据库不是已发布版本的升级来源，不能直接标记为当前版本；如需迁移，必须另行验证导入并保留精确身份和证据。
旧 Artifact 身份、历史 revision 和 lineage 不改变。已有向量缺失的制品可以在
显式维护中补建索引，核对内容摘要；不通过维护重新生成或重写制品。每次查询正常计算查询向量。

本提案不要求先把整个实验分支合入 master。上游实现应按依赖分批引入 Tool Family、学习处理器、原子索引发布、
检索接口和宿主适配，并重新生成 OpenAPI 客户端。实验分支的配置和检查点兼容性需单独验证。

# Evaluation and acceptance

## 已有参考实验

2026-09-27 的 SQL 宿主实验导入 22 条已有的完整正确教学 trace；题集包含 23 个教学回放位置和 23 个泛化位置，
泛化集以参数变化为主，含 1 道同题改写，主要考察既有计算的复用，不代表全新方法迁移。
其中 1 个教学位置没有可导入 trace，仍保留在分母。泛化题不进入学习。
一个 Scope、一个 SQLite、原生 Supervisor 完成学习，冻结后分别运行 EST 和 T，各题每组一次独立会话。

学习与评测均使用同一 DeepSeek 服务模型，检索使用 text-embedding-v4、1024维；评测固定 6 并发、每题
900 秒和最多 20 次真实模型请求。学习配置为每 Run 2700 秒、192 次请求，显著高于在线预算。
工具实际在 MySQL 上运行，没有注入人工改写制品；数据库前后摘要一致。

| 指标 | 历史 A：无 PC 学习制品 | EST | T |
|---|---:|---:|---:|
| 教学回放正确 / 23 | 21 | 21 | 21 |
| 泛化正确 / 23 | 18 | 20 | 20 |
| 总正确 / 46 | 39 | 41 | 41 |
| 模型请求总数，含失败位置 | 303 | 133 | 119 |
| 全题平均模型请求 | 6.59 | 2.89 | 2.59 |
| 单题耗时中位数 | 66.0 秒 | 21.0 秒 | 18.7 秒 |
| 单题平均首轮 PC 召回耗时 | 0 | 5.09 秒 | 6.26 秒 |

模型请求包括最终回答、重试和压缩，不等于 Tool 调用次数。EST/T 均有 1 道错题、2 道超时、2 道粒度争议待定，
均保留分母。与 A 共同正确的 38 题上，A/EST/T 分别为 245/97/84 次请求；EST 相对 A 减少 60.4%。
EST/T 共同正确的 41 题为 105/90 次请求；正确且最多两次请求的题数为 22/37。

学习生成 94 个候选，80 次候选发布，14 次暂存，最终为 66 个活跃制品：20E、14S、32T。
发布次数包含对同一制品的修订，不能当成独立制品数。学习记录为 308 次模型调用，Run 执行时间合计约
248.4 分钟，中位数 10.7 分钟；离线学习成本不能从评估中隐去。

这些结果是方向性证据，有以下限制：

- A 是历史基线，4 并发，运行时段和宿主版本与本轮不同；不能把耗时差异解释为严格因果加速。
- EST/T 共享冻结池，但关闭 Skill 同时改变依赖工具分配，26/46 题首批 Tool 集合不同；不是固定工具集合的文本消融。
- 每题每组只运行一次，尚不能估计稳定性或推广到其他业务。
- 学习期间存在带记录的代码阶段切换，不把全部 trace 描述为同一源码快照生成。
- T 的 46 题都有3个工具返回，但仅37题可按完整主/等价工具复用且无已知绑定缺陷计入；另有原值通过但泛化错误的工具。
- 模型服务、数据库与原始业务 trace 未随本 RFC 公开；这些数字不是一个独立可复现的公共排行榜。

参考 PC 实现固定在
[2e0584d5](https://github.com/frf12/powercontext/tree/2e0584d5a4a21715dd27ebb8824e80cb5073331c)，
其中的 [工作流文档](https://github.com/frf12/powercontext/blob/2e0584d5a4a21715dd27ebb8824e80cb5073331c/docs/en/docs/workflows/learn-from-traces.md)
和测试用于实现审查；它们不替代独立效果复现。

## 已知缺口与上游验收

| 已观察问题 | 处理边界 / 验收要求 |
|---|---|
| 客户 ID 与 ROUND 精度同为6，错误参数计划仍能通过原值回放；reviewer指出后被self-pass拒绝 | 保留生成者拒绝越界意见的能力；新增字面量角色及变化参数回归，呈现实际参数影响位置，不能宣称原值验证证明泛化 |
| 按时间查客户分类的工具被误指向年度下降率工具，合并争议后暂存 | 不覆盖不兼容能力；独立测试候选恢复和冲突处理，报告尚未发布的能力 |
| 复杂 SQL 参数计划反复输出不完整 JSON | 保留失败和修复会话；验证更短的输出协议及上下文，不把继续加预算当作已证明有效的修复 |
| 原题可检索到工具，附加答题格式契约后未返回 | 比较宿主真实 query 与接口测试；分离检索意图与格式说明，记录候选而非仅记录命中数 |
| Skill 精确依赖历史 Tool revision，而候选只读 active head | 当前跳过；在实现历史依赖解析或受验证升级前保留可用性限制 |

上游实现应包含无需私有数据的最小 trace fixture，覆盖参数变化、同值不同角色、只读约束、权限变化、重复导入、
worker 恢复、部分发布、候选 resume、索引失败回滚、返回空及 family 关闭。
发布验收应分别核实“产出→可检索→注册→调用→执行→整题正确”，而不是以 Run 成功、HTTP 200 或执行成功代替。
泛化和原题回放分开报告；超时与超步数保留分母，网络重试保留原始记录。

# Drawbacks

离线学习可能消耗大量模型时间和 token，并不能保证每个正确 trace 都产生可泛化工具。
错误参数化或错误合并会把一次误判传播到后续任务；盲审和记录路径校验仍有语义盲区。
多个 family、修订与精确依赖增加了恢复和索引一致性的复杂度。更多召回工具也会增加上下文与选择负担。

自动发布把现有按 Scope 的授权扩展到直接 trace 学习，必须作为上游评审中的显式设计决策。
首版与 SQL 宿主紧密关联，不能据一个宿主的成功声称已经解决所有 Agent 的工具分发和执行环境问题。

# Rationale and alternatives

- **只生成 Experience/Skill。** 适合复用判断与流程，但仍需模型重新构造计算。保留这条能力，同时增加可独立调用的 Tool。
- **缓存问题和答案。** 精确重复可能更快，但不能安全复用变化参数和实时数据；本方案保存计算方法。
- **只把程序放进 Skill 包。** 包仍可包含脚本，但独立 Tool Artifact 提供精确契约、独立检索和宿主注册，
  无须把每次调用绑到一篇 Skill 正文。
- **要求每个候选人工批准。** 继续适用于既有管理路径；显式正确 trace 的受控自动学习路径用于减少逐项确认成本。
- **生成者必须无限满足 reviewer，或每轮都引入仲裁者。** 容易扩展问题边界并耗尽产出预算；采用有界反馈及可审计关闭，
  对已知事实争议保留专门的改进与验收要求。
- **独立学习服务和调度器。** 会重复预算、恢复与存储能力；学习处理器复用 Supervisor，业务检查点由 LearningRun 保存。

# Prior art

PowerContext 的 [Experience/Skill RFC](0051_experience_skill_artifact_families.md) 已定义方法知识的跨任务演化，
[Skill 包 RFC](1351_standard_skill_package_lifecycle.md) 已定义标准包和宿主执行权限的分离，
[Topic Memory](1417_topic_memory.md) 已建立检索辅助合并及索引发布基础，
[Supervisor RFC](1515_artifact_processing_supervisor.md) 已定义统一调度边界。
本提案将这些能力用于显式正确轨迹，并补充独立可执行 Tool、参数化生成和在线调用链路，不重新定义这些基础设施。

[Memory Rerank](0080_memory_search_reranking.md) 与
[Decision-model Rerank](1745-decision-model-rerank-seam.md) 的策略不因本提案改变。
学习 Skill 的请求级适用性筛选是本次学习上下文的可选步骤，不替换跨 Family 的推理端口。

# Unresolved questions

1. 上游是否接受将自动审批扩展到显式正确 trace，还是需要在部署策略上进一步收紧？本 RFC 推荐按 Scope 显式启用，
   复用现有审批检查，不提供请求级绕过其他审核路径的开关。
2. 生成者拒绝事实性审查问题时，需要哪种额外证据才能关闭？当前确定性检查不足以发现所有角色错绑；
   需要结合实际实现和变化参数验证，不能把这一点包装为已经解决。
3. 精确依赖的历史 revision 应按需解析，还是通过受验证的 Skill 修订跟进 active head？当前保证是缺依赖就跳过，
   不能无声替换；两种改进须另行验证。

# Future possibilities

在保留 Artifact 契约与宿主执行权限边界的前提下，扩展到其他参数化程序和宿主适配器。
复杂任务可进一步将已有工具组合编译成一次调用，或引入显式的数据依赖编排，但需要独立执行、预算和失败契约。
也可以增加受控的使用反馈和回归验证，提议后继 revision；首版持续学习仍仅由用户显式导入正确 trace 触发。

这些方向不是接受本 RFC 的前提，也不作为当前实验已经证明的能力。
