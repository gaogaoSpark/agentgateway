# EPP 前缀缓存 hash 下移到 agentgateway

分支：`yaochen/epp-prefix-cache-offload`（基于 `ea560864`，提交 `9b74ac0e`）。
配套改动在 EPP 侧仓库 `llm-d-inference-scheduler-internal` 的 `yaochen/ext_proc_optimize` 分支。

## 变更目的

llm-d 的 EPP（endpoint picker）收到每个推理请求后，要自己解析请求体、跑 tokenizer（vLLM `/render`）
再算前缀缓存 hash，才能挑后端。这段工作集中在单个 EPP 上，是 EPP 的主要 CPU 与尾延迟来源。

本改动把它下移到 agentgateway：

- **网关**读完请求体后，只把 EPP 调度需要的字段投影出去，同时算好 approximate / precise 两条 hash 链，
  把结果以保留键 `x-agentgateway-prefix-cache` 的"信封"塞进投影；
- **EPP** 的 `gateway-parser` 直接采纳信封里的 hash，不再解析 prompt、不再调 `/render`，只做调度；
- 计算开销分摊到各个网关实例，EPP 单点的 tokenize/hash 压力消失；发给 EPP 的 body 也从原文大小
  降到固定小体积（100k token 请求：690 KB → 约 22 KB）。

两条 hash 链与 Go EPP 字节级一致，5 组 golden vectors 在 Gateway 与 EPP 两侧同时断言。

## 变更清单

| 文件 | 变更 | 目的 |
|---|---|---|
| `crates/agentgateway/src/http/ext_proc/epp_prefix.rs` | **新建** | 配置类型 `PrefixCache`（schema 化、`validate()`）、`AGENTGATEWAY_EPP_PREFIX_CACHE` 进程级默认值、`PrefixCacheComputer`、信封 `Envelope`/`EnvelopePrompt`、approximate 与 precise 两条 hash 链、`estimate_tokens`/`pack_bytes`（复刻 EPP `estimate` 后端）、17 个单测（含 golden vectors 对拍） |
| `crates/agentgateway/src/http/ext_proc/epp_body.rs` | **新建** | `project_for_epp`：请求体字段白名单投影，算 hash 成功时剥掉 prompt 正文只留信封；`restore_original`：EPP 返回后换回客户端原始 body 与 `Content-Length`，只保留 EPP 的 header 变更。4 个单测 |
| `crates/agentgateway/src/http/ext_proc.rs` | 修改 | `AGENTGATEWAY_EPP_BODY_PROJECTION` 开关 + `epp_body_projection_enabled()`；`InferenceRouting` 增加 `prefixCache` 字段并在反序列化时校验；`InferencePoolRouter` 持有 `PrefixCacheComputer`，`mutate_request` 走投影/还原；`response_body_mode` 改为 `None`，新增 `relay_response_trailers`（响应 body 原样透传，只把 trailers 转给 EPP 读 `grpc-status`，EPP 的 trailers mutation 照常应用） |
| `crates/agentgateway/src/http/ext_proc/buffering.rs`、`ext_proc/mutation.rs` | 修改 | body 通道错误类型 `Infallible` → `http::Error`，使透传路径能把上游 body 错误传给客户端（2026-11-30 修复：此前出错会被静默截断） |
| `crates/agentgateway/src/http/ext_proc_tests.rs` | 修改 | 新增 `response_body_passes_through_when_relaying_trailers_only`、`response_body_error_is_forwarded_when_relaying_trailers` 两个端到端测试 |
| `crates/agentgateway/src/types/agent_xds.rs` | 修改 | xDS 转换 `InferenceRouting` 时 `prefix_cache: None`（proto 无该字段；`build()` 时回落到进程级默认） |
| `crates/agentgateway/tests/tests/dfp.rs` | 修改 | 结构体字面量补 `prefix_cache: None` |
| 根 `Cargo.toml` | 修改 | `twox-hash` 打开 `xxhash64` feature（precise 链的 xxh64 变体） |

EPP 侧（另一个仓库）：新增 `gateway-parser` 与 `precomputed` 采纳逻辑，`prefixhash` /
`preciseprefixcache` producer 命中信封即短路；详见本目录 `HANDOFF-epp-prefix-cache.md`。

## 运行时行为

开关打开后的数据流：

```
client body ──inspect(全文缓冲)──> project(字段白名单)
                                   ├─ 算 hash 成功 → 信封 + 剥正文 → 小 body → EPP
                                   └─ 失败 fail-open → 带正文投影 → EPP（EPP 自己算）
EPP ──header 变更(含目的端)──> 网关丢弃 EPP body，装回原始 body ──> vLLM
upstream 响应 body ──原样──> client；trailers ──> EPP ──mutation──> client
```

- **开关关闭**（默认）：请求路径与上游一致；但 `response_body_mode = None` + trailers 透传**始终生效**。
- **fail-open**：空 body、非 identity 的 `Content-Encoding`、超过缓冲上限、非对象 JSON、多模态、
  `/render` 不可达、信封编码失败 —— 都只打 warn，退回"不带信封的投影"或原样转发，
  EPP 自行兜底。
- **chat 带 `tools`**：`estimate` 模式下 tools 由网关算进 hash（紧凑 JSON、客户端键序，拼在 messages
  之前），算完和正文一起剥掉，不发给 EPP。这段字节与 Go EPP 自己 `json.Marshal(tools)` 的结果不保证
  逐字节一致，所以带 tools 的请求一旦回退到 EPP 自己算，会落在另一套 hash 上。
- **EPP 采纳条件**：model、cache salt、prompt 数、token 数、block 参数、算法、seed 全部一致；
  任一不符 EPP 回退本地计算（debug 日志含 "recomputing"）。

## 使用方式

**最小可用（默认近似链，零 `/render` 调用）**：Deployment 加一个环境变量：

```yaml
env:
  - name: AGENTGATEWAY_EPP_BODY_PROJECTION
    value: "1"
```

内置默认：approximate 开（`estimate` 伪 token）、precise 关、`blockSizeTokens=64`、
`maxPrefixBlocks=2048`。EPP 的 `approximate-prefix-cache-producer` 必须同时钉死
`autoTune: false, blockSizeTokens: 64, maxPrefixTokensToMatch: 131072`，否则 autoTune 漂移会导致
采纳永远失败、静默回退。

**改参数**，两个落点：

1. 本地 YAML（`agentgateway -f config.yaml`）：`routes[].backends[].policies.inferenceRouting.prefixCache`
   （与 `endpointPicker` 平级，按后端配置）。示例：

   ```yaml
   inferenceRouting:
     endpointPicker: epp/...
     prefixCache:
       disablePrecise: false          # 开 precise 链
       tokenizerUrl: http://vllm:8000 # precise / render 模式的 tokenizer
       blockSizeTokens: 16
       hashAlgorithm: cbor-fnv
   ```

2. Kubernetes / xDS：proto 的 `InferenceRouting` 没有 `prefixCache` 字段，用环境变量
   `AGENTGATEWAY_EPP_PREFIX_CACHE` 放 JSON，作为所有未单独配置的后端的默认值（读一次，非法则 warn
   并用内置默认）：

   ```yaml
   - name: AGENTGATEWAY_EPP_PREFIX_CACHE
     value: '{"disablePrecise":false,"tokenizerUrl":"http://vllm:8000"}'
   ```

   要在控制面按后端下发，需要给 proto 加 `PrefixCache` 消息并改控制面转换（后续事项）。

**EPP 侧配合**：配置里用 `gateway-parser` **替换**（不是并存）`openai-parser`，参考 EPP 仓库
`deploy/config/epp-gateway-approximate-prefix-cache-config.yaml`（默认场景）与
`epp-gateway-precomputed-prefix-cache-config.yaml`（precise 场景）。gateway 快路径只适用于
agentgateway 之前（依赖 `restore_original` 丢掉 EPP 回传 body），且不能和读 `Body.ChatCompletions`
的旧插件同配。

**验证**：

- EPP 日志不再出现 render 调用；vLLM access log 没有 `/render`；
- 转发给 vLLM 的 body 里没有 `x-agentgateway-prefix-cache` 键；
- EPP debug 日志没有 "recomputing"（表示信封全部被采纳）。

## 运维注意

- **内存**：`inspect_body` 会缓冲整个请求体，且原始 body 在 EPP 往返期间一直持有。EPP 变慢时在途
  请求会堆积（每个在途持有约 1 份 body）。建议配 `AgentgatewayPolicy.spec.frontend.http.maxConcurrentRequests`
  和有限的 `HTTPRoute.timeouts.request`，让 EPP 卡死时快速失败而不是 OOM。
- **参数一致性**：`blockSizeTokens` / `approximateBlockSizeTokens` / `maxPrefixBlocks` / `hashSeed` /
  `hashAlgorithm` 必须与 EPP 实际值一致，否则信封不会被采纳（回退本地计算，功能不坏但优化失效）。
- **`shipTokens`**：默认关（只发 hash + tokenCount）。打开会在 body 里带上 base64 的 token ids，
  体积约为原文的 1.33 倍，只在需要 EPP 用不匹配参数本地重算时使用。

## 本目录其他文档

- `HANDOFF-epp-prefix-cache.md`：完整交接文档（协议、采纳条件、对拍基准、EPP 侧改动清单）。
- `optimize.md`：性能分析（为什么下移后反而慢、OOM 根因与应对）。
