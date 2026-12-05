---
title: "RFC 0000: 无凭证的无状态上下文检查"
description: "修订 RFC 2086，移除复用上下文凭证及其存活时间，将带凭证关联的两阶段上下文检查替换为无状态的输入、输出隐私扫描。"
---

- Proposal Name: `stateless_context_check`
- Start Date: 2026-12-05
- RFC PR: [oceanbase/powercontext#0000](https://github.com/oceanbase/powercontext/pull/0000)
- Tracking Issue: [oceanbase/powercontext#3047](https://github.com/oceanbase/powercontext/issues/3047)

# Summary

本 RFC 修订 [RFC 2086](2086-core-inference-gates-and-optional-gateway.md)，移除复用上下文凭证及其五分钟存活时间，
将「带凭证关联的 `context/check`」替换为两个无状态的、点刻的隐私扫描，并把注入的召回上下文块视为一段
对话快照，其新鲜度语义与一条工具结果等同。四档隐私治理（`disabled`、`shadow`、`advisory`、`enforcing`）保持
RFC 2086 不变。

Gateway 保留两阶段准入：它仍然在发送前检查最终请求、在释放前检查原始响应。只是不再把释放阶段与发送阶段
用凭证绑定起来，也不再签发、携带或复验任何复用证明。

# Motivation

Issue #3047 是一个生命周期缺口，而非 provider 延迟问题。复用的召回上下文证明可能在 `before_send` 时仍然有效，
却在 provider 生成期间过期；Core 继而扣留这条已完成、可能已计费的答案，Gateway 返回 HTTP 409
`context-refresh-required`。普通工具循环没有任何安全的方式跨越这次过期。

RFC 2086 引入的凭证机制干两件事，而这两件事都没有必要：

- 它用 `request_binding` 把释放阶段与发送阶段**关联**起来。
- 它**复验**复播的召回块，好让 Core 证明这个块仍然「新鲜」、且确实由 Core 组装。

**新鲜度是一个伪命题。** 模型上下文是 append-only 的：一个块一旦被 tokenize 就无法被「撤销看见」，模型会像
复用几轮之前通过工具读出的结果一样复用它。扣留下一条响应无法修复已经基于该快照计算出的答案，只会惩罚
一直老实回调 Core 的诚实路径。因此，注入的召回块应当被当作与工具结果语义相同的快照，只在下一个上下文
边界到来时重新组装。

**来源验证防不住恶意的边界。** 一个能到达上游模型的恶意调用方会干脆跳过检查、直接与 provider 对话，于是
凭证根本不会执行。binding 只能防「诚实但出了 bug」的情况，而这种情况用契约与回归测试覆盖，比用一份
可认证封装更便宜。给每一次诚实请求都加上一个挡不住恶意请求的检查，并不是有效安全边界。

移除凭证就同时消灭了存活时间、过期竞争，以及围绕它们长出的整片刷新恢复机制。#3047 报告的失败随之消失，
因为已经没有任何东西可以过期了。

# Guide-level explanation

## 隐私档位

隐私 policy 保持 RFC 2086 的四档治理，不做改动。档位描述两次检查点扫描的行为；其中的任何一档都不签发、
不携带、不复验任何上下文凭证或存活时间。

- `disabled` — 模型边界上不做任何拦截。
- `shadow` — 在两个检查点观测，但不阻断。
- `advisory` — 在两个检查点观测，但不阻断。
- `enforcing` — 在两个检查点 block 或 withhold；内容只有在 allow 之后才会离开。

`shadow` 与 `advisory` 的精确区别，仍属于 RFC 2086 的 policy 治理范畴，本 RFC 不做改动。对本 RFC 而言，
只有 `enforcing` 会 block 或 withhold。

**`disabled`。** Gateway 自行完成授权与召回、组装上下文、发送请求，并把模型的回答或工具调用直接交给宿主：

1. 新用户请求到达，Gateway 做必要的权限检查。
2. Gateway 请求 Core 召回并组装上下文。
3. Gateway 把请求发送给模型。
4. 模型返回回答或工具调用，Gateway 直接交给宿主。
5. 宿主执行工具后再次调用模型，或新的用户问题重新从第 1 步开始。

**`shadow`、`advisory`、`enforcing`。** Gateway 在模型调用前后运行同样的两次无状态扫描，只有 `enforcing`
会把不利裁决转化为 block 或 withhold：

1. 新用户请求到达，Gateway 做必要的权限检查。
2. Gateway 请求 Core 召回并组装上下文。
3. Gateway 把组装好的上下文交给 Core 做输入扫描。
4. Gateway 把请求发送给模型。
5. 模型返回回答或工具调用，Gateway 把输出交给 Core 做输出扫描。
6. Gateway 把结果直接交给宿主。
7. 宿主执行工具后再次调用模型，或新的用户问题重新从第 1 步开始。

`disabled` 意味着没有任何拦截：字节可以不受阻碍地离开可信边界。其余档位在字节即将流动的那一刻，在当前
policy 下扫描实际请求与实际原始响应，只有 `enforcing` 会 block 或 withhold。任何档位都不签发、不携带、不
复验任何凭证，也都没有凭证存活时间。

## 如何看待注入的上下文

注入的召回上下文块就是一条**工具结果**。模型已经读过了它，并在循环的剩余部分直接复用这段文本、不再回读
源，正如它复用早先通过工具读出的代码一样。因此，新鲜度不是释放阶段能够或应当维护的属性。上下文块只在
下一个召回边界到来时重建，而不是在模型生成中途重建。

## 用户可见的变化

- 循环中途不再出现 HTTP 409 `context-refresh-required`，也不再出现「重试会二次生成」的歧义。
- 在一个回合的工具续写之间，召回上下文保持稳定；它只在下一次 prepare 时变化。
- `enforcing` 部署在发送前、释放前 block 或 withhold；`shadow` 与 `advisory` 只观测、不阻断；`disabled` 没有拦截。

# Reference-level explanation

## 契约变化

### 上下文准备

`POST /v1/context/prepare` 移除可选的 `include_reuse` 字段与 `prepared-context-with-reuse.v1` 信封。结果回归
严格的四字段 prepared-context 形态。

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

不再返回 `reuse` 成员、`expires_at`、`constraints` 或 `binding`。

### 检查阶段：发送前

`POST /v1/context/check` 的 `phase: "before_send"` 保留 `scope_id`、`target_profile` 与 `payload`，移除
`prepared_contexts`。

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

允许结果保留 `schema`、`phase`、`decision`、`reason_codes`、`coverage`、`policy_version`，移除 `valid_until`、
`correlate_until`、`binding`、`target_endpoint` 与 `target_protocol`。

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

输入扫描沿用既有的整包检查算法，保持不变：它在当前 policy 下扫描实际字节。它不再定位注入块、不再验证其
来源、也不再校验 binding。

### 检查阶段：释放前

`POST /v1/context/check` 的 `phase: "before_release"` 保留 `scope_id`、`target_profile`、`payload`、`completion`
与可选的 `upstream_payload`，移除 `request_binding`。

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

释放扫描沿用既有的原始输出检查。它在当前 policy 下评估响应字节，并在 enforcing 时运行既有的上游载体检查。
它不再把响应与已发送的请求关联，也不再复验任何保留的上下文证明。

## Gateway 执行器

- 重放缓存保留按会话锚点索引的召回块，并在该回合的工具续写之间复用它。它只存块文本、移除 `binding` 字段；
  保留期由条目总数、每会话锚点数和五分钟本地缓存窗口界定，它们都不是授权约束，也不是凭证有效期。
- 准入记录移除 `binding` 与 `valid_until`。无关的单调请求截止时间仍然限制本地工作，且不属于授权约束。
- 释放路径移除携带的 `request_binding`。释放是独立的响应字节扫描。
- 在 `disabled` 下，Gateway 完全跳过两个检查阶段；在 `shadow`、`advisory`、`enforcing` 下，它运行两个无状态
  阶段，且仅 `enforcing` 会 block 或 withhold。
- 移除 `context-refresh-required` 代码、其 HTTP 409 的「可重试」归类，以及与之配套的刷新与重新准备分支。
  被 withhold 的结果不再被描述为「可通过刷新重试」。

## 被移除的面

- 复用信封 `prepared-context-with-reuse.v1` 与 `include_reuse` 选项。
- 复用证明的签发与复验，包括依赖快照比对以及 `context_reuse.py` 中的解释机制。
- `context_check.py`、`context_reuse.py` 及其接线中对 `context-check` 与 `context-reuse` 信封的 `BindingCodec`
  签发与打开。
- 携带 `PreparedContextLocation` / `ModelJsonTextLocation` 的 `prepared_contexts` 检查输入，以及「每个注入标记
  都必须被 binding 覆盖」的要求。`BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1` 标记只保留为渲染约定。
- `request_binding`、`prepared_bindings`、`valid_until`、`correlate_until`，以及检查结果中的 `binding`。
- Gateway DTO 与执行器字段中携带 binding、由它推导的准入截止时间，以及释放关联的部分。
- 能力字段 `reuse_versions`、`reuse_families`，以及与绑定相关的限额 `binding_bytes`、`prepared_contexts`、
  `dependencies`、`send_seconds`、`correlate_seconds`。
- 高权限请求头 `X-PowerContext-Resolve-Target`，以及披露 `target_endpoint`、`target_protocol` 的分支。
- 未被接线的 `pc_gateway_core::replay_epoch` 关联模块、它的示例、契约测试，以及 `gateway/README.md` 中对应段落。
- `pc_gateway_types::time` 的 RFC3339 解析模块，它只为读取已移除的 `valid_until` 与 `correlate_until` 而存在。

## 保留与变更的不变量

| 关注点 | 结果 |
| --- | --- |
| 两阶段门控：block 发送零字节、withhold 释放零内容 | 保留 |
| policy 只在 Core；Gateway 只执行裁决 | 保留 |
| 仅确定性失败重试；不确定时不自动重发 | 保留 |
| 上游凭据仅服务端持有 | 保留 |
| 释放阶段必须携带发送阶段的 binding | 移除 |
| 释放时须复验召回上下文的新鲜度 | 移除 |
| 注入上下文须对照 binding 做来源验证 | 移除 |

原有不变量「释放调用必须携带发送阶段返回的 binding」被替换为：每个检查阶段都是对其所保护字节的无状态扫描，
释放阶段不再引用发送阶段。

# Drawbacks

- 长循环或活跃的工具循环可能继续基于底层证据中途已变化的上下文作答。这与一条过期的工具结果行为相同，是
  被接受的快照语义，属于有意选择而非遗漏，也非回归。
- Core 不再区分召回块与宿主自撰文本，也不再验证 `historical-data` 块确实由 Core 组装。调用方被信任，且所有
  字节无论来源都会被扫描。
- `disabled` 是一等档位，且没有任何拦截。选择它的部署接受了「在模型边界上不做任何 block 或 withhold」。
- 复用信封与若干检查字段已经发布，本次移除它们是一次破坏性契约变更：请求侧旧字段在弃用窗口内被接受并忽略，
  响应侧字段直接移除。

# Rationale and alternatives

本设计移除有状态的凭证，而不是在它之上继续叠加行为，这是唯一能在根源上消除过期竞争的改法。

已考虑并被否决的方案：

- **交出手前预留生命周期。** 复用证明剩余时间不足时拒绝发送并重新准备。这是一种启发式，没有明确的恢复
  契约，且可能在循环中途改变注入字节。
- **无存活时间地复授权已完成结果。** 保留凭证但在释放时豁免其过期。这保留了一个本 RFC 论证并不存在的
  新鲜度属性，并保留了凭证面。
- **增加显式复授权协议。** 为一个非属性增加更多的往返与一套新的宿主恢复契约。

不做这件事会让 #3047 继续开放，而后续每一次修复都继续围绕着一个两项职责都不必要的凭证做加法。

# Prior art

RFC 2086 引入了本 RFC 所废止的复用证明与关联检查。RFC 2199 定义了消费这两个阶段的 Gateway。RFC 1435 提出了
可解释的复用回执。快照心智模型正是工具结果的既有且已被接受的行为：读一次、复用、不复验。

# Decisions

- **破坏性版本与边界。** 本次移除是一次破坏性契约变更。请求侧的旧字段 `include_reuse`、`prepared_contexts`、
  `request_binding` 在弃用窗口内被接受并忽略。响应侧的面——复用信封、`binding`、`valid_until`、`correlate_until`、
  `target_endpoint`、`target_protocol`——以及能力字段 `reuse_versions` / `reuse_families` 与绑定相关限额直接移除，
  依赖它们的旧客户端会 fail-closed，而不会静默误用。
- **replay-epoch 范围。** 未被接线的 replay-epoch 关联模块纳入本 RFC 并移除，包括它的示例、契约测试与
  `gateway/README.md` 对应段落；相关的重放/会话生命周期工作不纳入本 RFC，留作未来工作。

# Future possibilities

如果新鲜度或来源验证将来成为某个真正、且能狭义论证的需求，只为该需求重新引入最小机制，作为显式可选项，
而非普适凭证。流式释放与更多载体仍是独立的未来工作，不受本变更影响。
