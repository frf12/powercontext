---
title: 上下文准备与无状态隐私检查
description: 准备一次上下文，再按当前授权扫描最终请求与响应的准确字节。
---

# 上下文准备与无状态隐私检查

先准备上下文，再在每次模型请求发出前、每次完整响应交付前扫描其准确字节。先按[推理隐私保护](inference-protection.md)配置目标和隐私模式；需要完整隐私检查的调用方必须使用 enforcing 模式。调用方负责模型执行与响应交付；检查本身不会调用模型，也不会授予模型调用额度。

升级带有此 API 的 Server 前，请遵循 [SDK/CLI 协调升级要求](../get-started/install-and-run.md#更新或替换安装)。本次发布移除了旧客户端会读取的能力字段与检查结果字段，Server 与客户端需要一起升级。

## 准备上下文

`POST /v1/context/prepare` 返回 `schema`、`status`、`content`、`content_bytes`：

```json
{
  "schema": "powercontext.prepared-context.v1",
  "status": "ready",
  "content": "<完整的历史上下文>",
  "content_bytes": 26
}
```

增加 `include_code: true` 可同时召回 Scope 代码索引中的代码证据。增加 `include_receipt: true` 可请求有界、
无正文的准备回执；回执位于 `context.receipt`，不会改变注入正文。

以上尖括号内容和字节数只是文档示例，不是运行时脱敏格式。实际使用返回的准确正文。
Python Client 返回 `PreparedContext`；进程内沿用 `runtime.context.for_scope(scope_id).prepare(request)`。
嵌入式应用自行提供当前可信授权上下文。

准备结果是一份快照：它不带凭据、不带存活时间、也不带复用证明，Core 也不再记录或复验所召回内容的依赖。
调用方可以在一个回合的工具续写之间保留同一准备块并重复注入相同文本；它只在下一次 prepare 时变化。
没有新增 prompt 或响应缓存表。

## 检查真正的最终载荷

统一调用 `POST /v1/context/check`，扁平操作名 `check_context`，分两个时机：

1. `before_send`：原生协议渲染和缓存设置完成后，写出任何模型请求之前。
2. `before_release`：收齐完整原始响应后，交付正文、工具参数或错误内容之前；请求需声明 `completion: "complete"`。

两个阶段都沿用根级 `scope_id`、当前认证/委托和当前 Scope、资料权限。
`scope.read` 不授予模型付费或工具执行权限；请求字段不能降低部署策略。

每个阶段都是对所保护字节的一次无状态、点刻隐私扫描。释放阶段不引用发送阶段：Core 不签发、不携带、
也不复验任何凭据、绑定、期限或关联窗口；对一份载荷的裁决不会授权另一份载荷。

版本化载体保存原始 JSON 文本，不接受重新拼装的摘要对象：

```json
{
  "scope_id": "<已有 Scope>",
  "phase": "before_send",
  "target_profile": "coding",
  "payload": {
    "schema": "powercontext.model-json-payload.v1",
    "headers": {"content-type": "application/json"},
    "body": "{\"model\":\"approved-model\",\"max_tokens\":1024,\"messages\":[{\"role\":\"user\",\"content\":\"Hello\"}]}"
  }
}
```

注入的准备块作为普通请求文本被扫描。`BEGIN_POWERCONTEXT_PREPARED_CONTEXT_V1` 标记只保留为面向人和工具的
渲染约定；Core 不再定位注入块、不再验证其来源，也不再要求声明字节区间。

检查不会脱敏，也不会还原占位符。网关不能在请求获准后脱敏，或在响应获准后还原值，再把原批准用于
变化后的字节。变化后的载荷需要单独检查；本 API 不提供占位符映射，也不授予逆转隐私变换的权限。

响应转换改变提供方字节时，应在 `before_release` 的 `upstream_payload` 中携带原始响应。Core 同时检查原始 JSON 或 Responses SSE 与最终交付载荷；两份正文共用响应字节上限。请先升级 Core，再升级发送此字段的 Gateway。旧版 Core 会拒绝该字段，不会批准放行。

要求完整隐私检查的调用方，只有在 `allow` 且 `coverage.complete=true` 时才能继续对应动作。
`block`、`withhold` 虽然返回 HTTP 200，但都禁止执行：block 发送零字节，withhold 释放零内容；
只判断 HTTP 成功是不够的。载体不合法返回 422，权限失败返回 401/403，正文超限返回 413。
通过请求校验但字节无法被完整检查的请求（例如正文不是合法 JSON 或存在重复键）不算请求错误，而是一次不完整扫描：
enforcing 模式返回 `withhold`，其他模式返回 `allow` 且 `coverage.complete=false`。
必需检查不可用时不发送、不交付。
在 `disabled`、`shadow` 和 `advisory` 模式下，Core 验证授权后可以返回 `allow`，
但会如实返回 `coverage.complete=false`。Disabled 跳过隐私检查；shadow 和 advisory 对请求进行不阻断的观察，
不检查响应；enforcing 保留请求和响应的强制检查。
Gateway 只有在可信的 Core 能力发现明确返回 `enforcing=false` 时才接受不完整隐私覆盖，
仍要求允许的决定；能力发现失败不会开启这种行为。
修改 Core 隐私模式后应重启 Gateway，刷新启动时获取的模式信息。外部执行器示例仍要求完整隐私覆盖。

结果是对所提交字节的一次性结论，只包含 `schema`、`phase`、`decision`、`reason_codes`、`coverage` 和
`policy_version`。`before_release` 提交完整响应载体及 `completion: "complete"`，Core 在当前 policy 与授权下
扫描这些字节；裁决不提供恰好一次执行保证。

已弃用的请求字段 `before_send` 的 `prepared_contexts`、`before_release` 的 `request_binding`，以及已弃用的
prepare 选项 `include_reuse`，仍会被接受并忽略，以便旧调用方继续工作。响应不再携带 `binding`、`valid_until`、
`correlate_until`、`target_endpoint`、`target_protocol`，`POST /v1/context/prepare` 也不再返回复用信封；
读取这些字段的调用方必须升级。

公开 carrier 当前支持完整 JSON。显式设置 `allow_streaming=true` 后，本地 protected transport 另外支持
单 choice 的 OpenAI Chat SSE，以及以成功的 `response.completed` 事件结束的 Responses SSE。
其他流式 profile 暂缓交付。按字节、时间、并发上限缓冲并检查完整流后，才交付原始字节；
不能把 SSE 摘要包装成 JSON 并声称是完整原始响应。
Strict 缓冲会推迟首段内容到达时间。

HTTP over UDS 与远端 HTTP(S) 使用相同 DTO。UDS 不替代 bearer 认证；Gateway 的客户端密钥必须与 Core
服务凭据不同，单一服务身份也不提供逐客户端的 Scope 授权。
`examples/context_protection/external_executor.py` 给出了外部执行器示例：
用检查结果控制一次准确 JSON 请求和响应，落实字节上限、取消和本地期限。
执行侧必须保留获准的准确字节、遵守自己的期限、拒绝后停止、传播取消，并记录失败或不确定发送的用量。
本功能不安装具体第三方网关插件或 Rust 网关。
Core 无法证明任意外部执行器实际发送了哪次获准请求。
对于不透明上游网关，保护只到实际观察的端点，不能证明其内部路由、保留策略、账号/区域物理隔离或隐藏重试。

## 能力与成本边界

在一个回合内保留同一准备块，可以避免该回合内重复检索与组装，但不会创建服务端上下文缓存，也不会管理
模型提供方的 KV cache。核算任务成本时，应把重复准备与已有的一次准备基线做比较。API 验证当前授权并扫描
准确的载荷字节，无法证明外部执行器实际发送或交付了它所提交的字节。

响应获准不代表模型正确理解了证据或选择了正确动作。字面模板标记仍是普通内容；
API 不会推测缺失的值，也不会证明这些标记可直接作为执行参数。
应用在运行工具或持久化生成的事实之前，仍需验证动作、目标和授权。
模型选错了操作，随后还原真实路径也不能让该操作变得正确。
