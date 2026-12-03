# chat `tools` 计入网关前缀 hash：功能、使用方法与验证

日期：2026-12-01
分支：`release/v1.6.0-epp_parser`（提交 `27fb79d1`，基于 `fce64d1c`、`9b74ac0e`）
镜像：`ppio-harbor-registry.tencentcloudcr.com/polaris/agentgateway:v1.6.0-3_epp_parser`（amd64 + arm64）
配套 EPP：`ppio-harbor-registry.tencentcloudcr.com/polaris/epp:ext-proc-fa0b24b1`

本目录承接 `features/2026-11-30/`（EPP 前缀缓存 hash 下移的整体设计、协议、配置项）。本文只写这一轮新增的
内容：带 `tools` 的 chat 请求不再把正文发给 EPP。

## 功能

### 改了什么

网关在 `estimate` 模式下算前缀 hash 时，把 chat 请求的 `tools` 一起算进去，算完和 `messages` 一样从发给
EPP 的 body 里剥掉。

| | 改动前 | 改动后 |
|---|---|---|
| 带 `tools` 的 chat 请求 | 网关放弃计算，把 `messages`、`tools`、`tool_choice` 原样发给 EPP，由 EPP 自己算 | 网关算 hash，只发 6 个标量字段 + 信封 |
| 发给 EPP 的 body | 与客户端请求同量级（几十 KB～几百 KB） | 只剩 hash 数组（14.4 KB 的请求实测 905 B） |
| EPP 侧 | 解析全文、估算 token、算 hash | 直接采纳信封 |

`tools` 是 prompt 的一部分：chat template 会把它渲染进输入，而且排在最前面（GLM-5.3 的模板里 tools 段在
system 消息之前）。所以它既占 input token，也决定 KV 缓存前缀，必须参与 hash 和 token 计数，但不需要传输。

### 计算规则

- **位置**：`tools` 的字节拼在所有 `messages` 之前，与模板的实际渲染顺序、Go EPP 的 `chatCompletionsBytes` 一致。
- **序列化**：紧凑 JSON，保持客户端给出的键序。客户端 JSON 里的空白不影响结果；键序变了 hash 会变（模板也是按
  客户端键序输出的，真实前缀同样会变）。
- **token 计数**：信封里的 `tokenCount` 取自同一段字节（字节数 / 4），自动包含 `tools`。
- **`tools: []` 和 `tools: null`**：视为没有 tools，与不带该字段的请求 hash 相同。
- **`tools` 不是数组**：仍然回退（请求本身不合法）。
- **`tool_choice`**：不参与 hash，随正文一起剥掉。

这段字节与 Go EPP 自己 `json.Marshal(tools)` 的结果不保证逐字节相同（Go 会按键名排序、转义 HTML 字符）。
不需要对齐：有信封时 EPP 直接采纳网关的 hash，不会重算。

### 代码位置

| 文件 | 改动 |
|---|---|
| `crates/agentgateway/src/http/ext_proc/epp_prefix.rs` | `estimate_tokens`：tools 序列化后拼入伪 token 字节流，去掉"有 tools 就返回 None"；新增测试 `estimate_tokens_include_chat_tools` |
| `crates/agentgateway/src/http/ext_proc/epp_body.rs` | `envelope_replaces_prompt_content` 测试增加带 tools 的用例（有信封，无 `tools` / `tool_choice` / `messages`） |

同一镜像还包含上一轮的修复 `fce64d1c`：透传响应 trailers 时，上游 body 出错不再被静默截断，错误会传给客户端。

### 多模态与 `input` 形状（第二轮修复）

原先多模态 content、`/v1/responses`、`/v1/embeddings` 都走回退，把正文（含 base64 图片）发给 EPP。现在
`estimate_tokens` 直接处理这些形状，不再回退：

- `image_url` / `video_url`：把 `url` 字符串**原样**拼进字节流——就是
  `data:image/png;base64,iVBORw0KGgo...` 这一整串，不解码、不校验，也不需要读懂图片内容；
- `input_audio`：`data` + `format`；
- 未知 content 块类型：该块的紧凑 JSON；
- `/v1/responses`、`/v1/embeddings`：`instructions` + `tools` + `input` 序列化后参与 hash；`input` 是 token id
  数组时直接当 token 用。

同一张图 + 同一段文字得到相同 hash，换一张图得到不同 hash；hash 算完后整个 `messages`（含 base64）随投影
一起丢弃。token id 只作为本地算 hash 的中间值，任何时候都不会发给 EPP（`shipTokens` 默认关闭）。

### 不能投影时一律报错（第三轮，2026-12-03）

投影开关打开后，prompt 正文不再以任何方式发给 EPP：能算 hash 就只发信封，不能就拒绝请求。

| 情况 | 结果 |
|---|---|
| body 是 JSON 对象（任何形状），含单层 gzip / deflate / br / zstd 压缩体 | 只发信封 |
| body 不是 JSON，或顶层不是对象；POST / PUT / PATCH 没有 body | 400 `invalid request body: …` |
| 多重编码、未知编码、解压失败 | 500 `cannot decode request body: …` |
| body（或解压后）超过 `maxBufferSize` | 500 `request body too large: …` |
| `prefixCache` 配置非法（含 `AGENTGATEWAY_EPP_PREFIX_CACHE` 写错） | 500 `invalid prefixCache configuration: …` |
| 算 hash 失败（只在开 precise 链时：`/render` 不可达、形状不支持） | 500 `cannot compute prefix-cache hashes: …` |

- 错误文本前带 `ext_proc failed:`，访问日志 `reason` 为 `ExtProc`。
- 认不出的形状（`image_url` 为裸字符串或多层嵌套、`content` 为对象、`tools` 不是数组等）按紧凑 JSON 参与 hash，
  不再回退；标准形状的 hash 值不变。
- 压缩体只为算 hash 解压，上游收到的仍是客户端原始压缩体和原始 `Content-Encoding`。
- 没有 body 的 GET / HEAD / OPTIONS / DELETE 照旧放行；没有任何 prompt 内容的请求只发标量字段、不带信封。

## 使用方法

### 1. 网关

换镜像并打开投影开关。Kubernetes 下通过 `AgentgatewayParameters` 配置：

```yaml
spec:
  image:
    registry: ppio-harbor-registry.tencentcloudcr.com/polaris
    repository: agentgateway
    tag: v1.6.0-3_epp_parser
  env:
  - name: AGENTGATEWAY_EPP_BODY_PROJECTION
    value: "1"
  - name: AGENTGATEWAY_EPP_PREFIX_CACHE
    value: '{"disablePrecise": true}'
```

`AGENTGATEWAY_EPP_PREFIX_CACHE` 不配时用内置默认值（approximate 链、`estimate` 伪 token、块大小 64、最多
2048 块）。其余参数见 `features/2026-11-30/README.md`。

带 tools 的请求不需要额外配置，开关打开即生效。

### 2. EPP

- 镜像用 `epp:ext-proc-fa0b24b1`，配置里用 `gateway-parser` 替换 `openai-parser`：

  ```yaml
  plugins:
  - type: gateway-parser
  requestHandler:
    parsers:
    - pluginRef: gateway-parser
    - pluginRef: anthropic-parser
    - pluginRef: vllmhttp-parser
    - pluginRef: passthrough-parser
  ```

- `approx-prefix-cache-producer` 的块参数必须和网关一致，否则 EPP 不采纳信封，并且因为信封里没带 token，
  这个请求会完全没有前缀 hash：

  | EPP 参数 | 网关对应项 | 默认是否一致 |
  |---|---|---|
  | `blockSizeTokens`（低于 64 会被抬到 64） | `approximateBlockSizeTokens`，默认 64 | 一致 |
  | `maxPrefixTokensToMatch / blockSizeTokens`，默认 131072 / 64 = 2048 | `maxPrefixBlocks`，默认 2048 | 一致 |
  | `autoTune` | — | 需设为 `false` |

  EPP 改过 `maxPrefixTokensToMatch` 时网关要同步，例如 EPP 配 1048576 时网关配
  `AGENTGATEWAY_EPP_PREFIX_CACHE='{"disablePrecise":true,"maxPrefixBlocks":16384}'`。

### 3. 使用限制

- **投影开关是网关级的**。同一个网关后面所有 InferencePool 的 EPP 都必须配 `gateway-parser`。没配的 EPP 收到
  剥掉正文的请求会返回 400（`chat-completions request must have at least one message`）。改动前带 tools 的请求
  因为回退还能通过这类 EPP，改动后也会 400。
- **不要和读请求正文的 EPP 插件同时用**：`prefix-session-affinity-scorer`、`new-session-rate-filter`、
  `session-based-pd-decider`、`outlenbucket` 读 `messages` / `tools`，在快路径下拿不到。
- **上线时带 tools 的会话要重新积累一次前缀索引**：这些请求之前由 EPP 自己算，改完由网关算，是另一套 hash。
- **gRPC 消息大小**：`epp-parser-fix1` 起，发给 EPP 的 body 消息按 256 KiB 切片（常量
  `EXTPROC_BODY_CHUNK_BYTES`），不需要调整 EPP 的 `--grpc-max-recv-msg-size`。更早的镜像
  `v1.6.0-3_epp_parser` 存在超过 4 MiB 返回 500 的问题，见"失败原因"第 3 条。
- **超过网关 `maxBufferSize` 的请求返回 500**（第三轮起）：网关读不完整个 body 就算不了 hash。上线前确认
  `maxBufferSize` 大于最大请求（压缩请求按解压后大小算）。
- **token 数是估算值**：`estimate` 模式下 = 字节数 / 4，与真实 tokenizer 有偏差（模板额外加的工具调用说明没有
  计入，JSON 外层包装多算了一点，两者方向相反）。按 token 数设阈值的插件（如 `compute-token-admitter`）要留意。

### 4. 滚动更新注意

网关副本要求分布在不同节点（required anti-affinity），而带 `polaris.novita.ai/polaris-gateway=enable` 标签的节点
只有两个。默认滚动策略会先起新 pod，新 pod 无处调度，一直 Pending，旧 pod 继续服务——改了镜像或环境变量后
**表面上 rollout 了，实际没生效**。两种处理方式：

```yaml
# AgentgatewayParameters：先停一个旧的再起新的
spec:
  deployment:
    spec:
      strategy:
        type: RollingUpdate
        rollingUpdate: {maxSurge: 0, maxUnavailable: 1}
```

或者改完后手动逐个删除旧 pod。无论哪种，都要确认运行中 pod 的镜像和环境变量：

```bash
kubectl -n <ns> get pods -l gateway.networking.k8s.io/gateway-name=<gw> \
  -o custom-columns='POD:.metadata.name,IMAGE:.spec.containers[0].image,PROJ:.spec.containers[0].env[?(@.name=="AGENTGATEWAY_EPP_BODY_PROJECTION")].value'
```

共用网关 `polaris-gateway/llmd-gateway` 目前是默认策略，存在这个问题。

### 5. 怎么确认生效

看 EPP 的指标（`:9090/metrics`）：

| 指标 | 生效时的表现 |
|---|---|
| `inference_objective_request_sizes` | EPP 收到的 body 大小。带不带 tools 都应该只有几百字节到十几 KB，与客户端请求大小无关 |
| `inference_extension_prefix_indexer_size` | 新前缀到来时增长；说明 EPP 拿到了 hash |
| `inference_extension_prefix_indexer_hit_bytes` | 重发相同请求时增长；说明 hash 稳定 |
| `inference_extension_plugin_duration_seconds{plugin_type="token-producer"}` | 约 1 µs（直接采纳，没有估算） |

## dev182 上的部署

| 资源 | 位置 | 说明 |
|---|---|---|
| 测试网关 | `yaochen-simulator/epp-parser-gw`（Gateway + `epp-parser-gw-gp` + `epp-parser-gw-policy`） | 2 副本，规格和环境变量照抄 `llmd-gateway`（32 核 / 16Gi） |
| 路由 | `yaochen-simulator/yaochen-simulator-epp-parser` | 匹配请求头 `X-Infer-ID: yaochen-simulator`，后端 `yaochen-simulator-ip` |
| EPP | `yaochen-simulator/yaochen-simulator-epp` | 镜像换成 `epp:ext-proc-fa0b24b1`，配置未改 |
| 压测脚本 | ConfigMap `yaochen-loadtest/agw-epp-parser-lt` | `open_loop_tools.py`（支持 `TOOLS_KB`）、`open_loop_diag.py`（失败时输出诊断） |

专门建测试网关而没有改共用的 `polaris-gateway/llmd-gateway`：共用网关后面有其他 namespace 的 EPP 没配
`gateway-parser`，新镜像会让它们带 tools 的请求变成 400。

集群内访问：

```bash
curl http://epp-parser-gw.yaochen-simulator.svc.cluster.local/v1/chat/completions \
  -H 'X-Infer-ID: yaochen-simulator' -H 'Content-Type: application/json' \
  -d '{"model":"deepseek-ai/DeepSeek-V4.1-Flash","messages":[{"role":"user","content":"hi"}],
       "tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{}}}}]}'
```

清理测试资源：

```bash
kubectl -n yaochen-simulator delete gateway,agentgatewayparameters,agentgatewaypolicy,httproute \
  -l app.kubernetes.io/part-of=epp-parser-loadtest
kubectl -n yaochen-loadtest delete job,cm -l app.kubernetes.io/part-of=epp-parser-loadtest
# EPP 回滚到之前的镜像
kubectl -n yaochen-simulator set image deploy/yaochen-simulator-epp \
  epp=ppio-harbor-registry.tencentcloudcr.com/polaris/epp:optimize-body-parser
```

## 验证结果

### 功能验证（单请求）

同一段约 8 KB 的 prompt，依次发送：

| 用例 | 客户端 body | EPP 收到的 body | 前缀索引变化 | HTTP |
|---|---|---|---|---|
| 不带 tools | 8284 B | 649 B | 新增 62 | 200 |
| 不带 tools，重发 | 8284 B | 649 B | 新增 0，命中 7936 B | 200 |
| 带 8 个 tools | 14463 B | 905 B | 新增 110 | 200 |
| 带同样的 tools，重发 | 14463 B | 905 B | 新增 0，命中 14080 B | 200 |
| 换另一组 tools | 14415 B | 905 B | 新增 110 | 200 |
| 带 tools，流式 | 14459 B | 905 B | 新增 0，命中 14080 B | 200 |

- tools 没有发给 EPP：14.4 KB 的请求到 EPP 只有 905 B。
- tools 参与了 hash：带 tools、换 tools 都产生新的索引块，重发全部命中。
- 上游收到的是客户端原文：模拟器返回了 `tool_calls`。

`tools: []` 的请求返回 500，直接请求模拟器也是同样的错误（`no tools available to create tool calls`），是
模拟器对空 tools 的处理，与网关无关。

### 压测

环境：`llm-d-inference-sim` prefill、decode 各 1 副本，模型 `deepseek-ai/DeepSeek-V4.1-Flash`。负载：开环泊松
到达，prompt 长度对数正态分布（中位数 64000 词，平均约 6.9 万 token，body 约 400 KB），流式，每档 3 分钟、
2 个压测 pod。带 tools 的档位每个请求附 8 KB 固定 tools（11 个工具定义）。

32 QPS 下投影开 / 关对比（每档开跑前校验了运行中 pod 的开关值）：

| 档位 | 成功 / 总数 | 延迟 p50 / p99 | TTFT p50 / p99 | 网关 CPU（2 副本合计） | 网关内存峰值 | EPP CPU | EPP 收到的 body 均值 | EPP 入流量 |
|---|---|---|---|---|---|---|---|---|
| 投影开 | 5734 / 5734 | 0.28 s / 1.12 s | 0.22 s / 0.81 s | 0.58 核 | 105 MiB | 0.29 核 | 16 KB | 0.54 MiB/s |
| 投影开 + tools | 5810 / 5810 | 0.26 s / 0.93 s | 0.22 s / 0.81 s | 0.42 核 | 101 MiB | 0.32 核 | 16 KB | 0.52 MiB/s |
| 投影关 | 5699 / 5699 | 0.28 s / 1.09 s | 0.22 s / 0.79 s | 0.59 核 | 46 MiB | 0.62 核 | 412 KB | 11.1 MiB/s |
| 投影关 + tools | 5645 / 5645 | 0.27 s / 0.96 s | 0.23 s / 0.80 s | 0.44 核 | 46 MiB | 0.60 核 | 426 KB | 11.5 MiB/s |

EPP 内部每个请求的处理耗时（插件耗时指标的均值）：

| | 请求解析 | token-producer | 前缀 producer | 合计 |
|---|---|---|---|---|
| 投影开 | 117 µs | 1 µs | 11 µs | 约 0.13 ms |
| 投影关 | 388 µs | 299 µs | 99 µs | 约 0.79 ms |
| 投影开 + tools | 123 µs | 1 µs | 58 µs | 约 0.18 ms |
| 投影关 + tools | 461 µs | 394 µs | 150 µs | 约 1.0 ms |

结论：

- **带 tools 的请求和不带 tools 的表现一致**，成功率 100%，EPP 收到的 body 同样只有 16 KB。
- **EPP 的负担明显下降**：收到的 body 缩小约 25 倍，入流量从 11 MiB/s 降到 0.5 MiB/s，CPU 减半，单请求处理耗时
  从约 0.8 ms 降到约 0.13 ms。
- **网关 CPU 没有增加**：算 hash 的开销和少发给 EPP 的数据量大致抵消。
- **网关内存多了约 60 MiB**：投影需要缓冲整个请求体。绝对值很小，远低于 16 Gi 上限。
- **端到端延迟没有可见变化**：这个环境里延迟由模拟器决定，EPP 省下的不到 1 ms 体现不出来。这套 EPP 用的是
  `estimate` 后端，本来就不调 `/render`；EPP 配 `vllm` 后端（每个请求一次 `/render`）时节省会更大，这里没有测。

带 tools 的档位网关 CPU 更低，是因为模拟器对带 tools 的请求输出更短（输出 TPM 1.5M 对 2.7M），流式转发的
数据少，不是 tools 本身的效果。

各档位的容量情况（投影开，不带 tools）：

| 目标 QPS | 实际成功 QPS | 结果 |
|---|---|---|
| 16 | 16.1 | 正常，p99 0.57 s |
| 32 | 31.9 | 正常，p99 1.1 s |
| 64 | 41.2 | 35% 返回 429，p50 7.9 s |
| 128 | 52.0 | 55% 返回 429，30 秒后压测脚本自动中止 |

整个过程网关日志没有 warn / error，网关和 EPP 重启次数为 0。

### 失败原因

**1. 64 QPS 以上的 429：prefill 模拟器容量不够**

错误信息是 EPP 返回的 `ResourceExhausted - no available prefill workers for disaggregated serving`。

| 指标（Prometheus） | 32 QPS | 64 QPS |
|---|---|---|
| prefill 运行中请求数 | 平均 7 | 平均 191，最高 256（`--max-num-seqs` 上限） |
| prefill 排队请求数 | 0 | 平均 52，最高 175 |
| prefill CPU 被限流的周期占比 | 7% | 25%～38%（上限 2 核） |

prefill 模拟器只有 1 副本、2 核，64 QPS × 400 KB 的请求让它 CPU 被限流，排队数超过 EPP
`workload-filter-prefill` 的 `maxWaitingSize: 100` 后，EPP 按设计拒绝请求。要测更高的 QPS 需要加模拟器副本
或放宽它的 CPU 上限。

**2. 低负载下 0.04%～0.19% 的 `IncompleteStream`：压测脚本误判**

前几轮每档有 1～11 个请求被记为 `IncompleteStream`（HTTP 200 但没读到 usage）。加诊断后复现了 11 个，全部
收到了完整的流（有 `[DONE]`，usage 里的 `completion_tokens` 等于请求的 `max_tokens`）。

原因在压测脚本：它直接在原始 socket 字节上用正则找 `"completion_tokens":N`，没有先解 HTTP chunked 编码。分块
边界恰好落在这段文字中间时，字节流是 `"completion_t\r\n6B\r\nokens":1405`，正则匹配不到。

修复：匹配前去掉分块长度行（`open_loop_tools.py` 里的 `CHUNK_SIZE_RE`）。修复后重跑的四档共 22888 个请求，
失败数为 0。集群里原有的 `yaochen-fe-lt-openloop`、`yaochen-dyn-lt-openloop` 有同样的问题，没有改动。

**3. 500 `ext_proc failed: no more response messages`：投影作为单条 gRPC 消息超过了 EPP 的接收上限**

压测没有触发这个错误（压测请求都能算出 hash，投影只有十几 KB）。用超过 4 MiB 的多模态请求可以稳定复现：

| 请求（含一张 base64 图片） | body 大小 | 投影开 | 投影关 | 投影开 + EPP 加 `--grpc-max-recv-msg-size=64MiB` |
|---|---|---|---|---|
| 100 KB 图片 | 0.13 MiB | 200 | 200 | 200 |
| 2 MiB 图片 | 2.67 MiB | 400（模拟器：超出上下文长度） | 同左 | 同左 |
| 3.2 MiB 图片 | 4.27 MiB | **500 `ext_proc failed: no more response messages`** | 400（后端） | 400（后端） |
| 6 MiB 图片 | 8.00 MiB | **500 `ext_proc failed: no more response messages`** | 400（后端） | 400（后端） |

出错时网关日志里紧挨着的一行 warn 是：

```
failed to initialize extproc client: Status { code: ResourceExhausted,
  message: "grpc: received message larger than max (4474146 vs. 4194304)" }
```

原因：

- ext_proc 把请求 body 的每一帧作为一条 gRPC 消息发出。不开投影时，body 是客户端连接上读到的一帧一帧，每帧
  很小。
- 开投影后，网关把投影整体作为一帧放进请求，于是整个投影是一条消息。算出 hash 时投影只有十几 KB，没问题；
  算不出 hash 而回退时（多模态等），投影里带着 `messages` 正文，大小接近原始请求。
- EPP 的 gRPC 接收上限默认 4 MiB（`--grpc-max-recv-msg-size` 未设置），超过就拒绝并关闭流。网关在请求阶段
  等不到 EPP 的决策，按 FailClosed 返回 500。

"投影关"和"加大 EPP 上限"两列里 4 MiB 以上的请求返回的是另一个 400（`the input json is empty`），不是
ext_proc 错误。从错误格式看来自后端的 decode sidecar，是这套模拟环境自身对大 body 的限制，没有继续查。

修复（在 `ext_proc.rs` 的 `send_body_stream`，工作区，未提交）：发给 ext_proc 的 body 消息统一按 256 KiB
切片，`end_of_stream` 只标在最后一片上。放在这一层而不是投影层，是因为投影失败时（多模态、embeddings、
非 JSON body）请求体会被 `inspect_body` 缓冲成一帧，同样会超过上限；在这一层切分覆盖所有路径，效果等同于
不开投影时的按帧流式转发。

对应测试 `buffered_request_body_is_sent_in_bounded_messages`：5 MiB 的缓冲 body（`inspect_body` 处理后的
形态）发出的每条消息不超过 256 KiB，字节总数不变，只有一条带 `end_of_stream`。

上游 `v1.2.1` 没有投影路径，body 按客户端的小帧转发，所以不会触发这个错误；这是本改动引入的回归。

这个错误信息本身只表示"EPP 的流在网关拿到应答之前结束了"，其他情况也会出现：EPP 重启或崩溃时在途的请求、
EPP 以 gRPC 错误（而不是 ImmediateResponse）结束流、网关到 EPP 的连接中断。判断是哪一种，看网关日志里同一
时刻的 warn（`failed to initialize extproc client` 或 `ext_proc response stream failed`）后面带的 gRPC 状态。

## 后续

- 多模态已改为本地哈希（见上）。若希望更贴近 vLLM 的真实 token 块，可以按 EPP 的思路对资源取内容 hash、
  按占位 token 数重复填充，同样不需要和 Go 对齐。
- `InferenceRouting::build` 每个请求都新建一个 HTTP 客户端（`PrefixCacheComputer::new`），`estimate` 模式下用不到
  但仍有创建开销，可以改成进程级复用。
- 更高 QPS、以及"EPP 变慢时网关内存如何增长"的压力场景还没有测，需要先扩模拟器。

## 第二轮修复与验证（镜像 `epp-parser-fix1`）

针对"多模态请求返回 500 `ext_proc failed: no more response messages`"的两处修改：

| 文件 | 改动 |
|---|---|
| `crates/agentgateway/src/http/ext_proc/epp_prefix.rs` | 多模态 content、`/v1/embeddings`、`/v1/responses` 在网关本地算 hash，不再回退发送正文 |
| `crates/agentgateway/src/http/ext_proc.rs` | `send_body_stream` 把超过 256 KiB 的 body 帧切成多条 gRPC 消息（`end_of_stream` 只标在最后一片），作为兜底 |

在 dev182（amd64）上的回归。测试环境的模拟器本身有两个限制，会掩盖结果，先用
`--max-request-body-size-mb=64`（模拟器默认 4，fasthttp 默认值）和 `--max-model-len=4194304`
（默认 131072，base64 按 4 字符 1 token 计）把两个限制放开，再对比：

| 请求 | 客户端 body | `v1.6.0-3_epp_parser` | `epp-parser-fix1` | EPP 实收 body |
|---|---|---|---|---|
| 纯文本 | ~0 MiB | 200 | 200 | ~0 KB |
| 100 KB 图片 | 0.13 MiB | 200 | 200 | 6 KB |
| 3.2 MB 图片 | 4.27 MiB | **500 `ext_proc failed: no more response messages`** | **200** | 21 KB |
| 同一请求重发 | 4.27 MiB | 500 | **200** | 21 KB |
| 6 MB 图片 | 8.00 MiB | **500** | **200** | 21 KB |

- 500 消失，网关日志零 warn/error。
- base64 不再发给 EPP：4 MB 和 8 MB 的请求 EPP 只收到 21 KB 的信封，与请求大小无关。
- 放开模拟器限制前，同一组请求返回的是模拟器自己的 400：
  - body ≥ 4 MiB 时是 `Syntax error ... the input json is empty`（fasthttp 的 4 MB 请求体上限，读空）或
    连接被重置；
  - body < 4 MiB 时是 `maximum context length is 131072 tokens`（base64 按 4 字符 1 token 计，几百 KB 的图片
    就超限）。
  直接请求模型 Pod（绕过网关）表现相同，可以确认这些 400 与网关无关。

## 第三轮：投影的完整判定矩阵（2026-12-03）

目标：投影开关打开后，任何情况下都不把 prompt 正文发给 EPP。

### 修改前后

| 结果 | 修改前（fix1 / fix2） | 修改后（`v1.6.0-5-g75f2a45b`） |
|---|---|---|
| 只发信封 | 仅标准形状 | 所有 JSON 对象形状 |
| 投影但带正文（静默） | 形状不认识时 | 不存在 |
| 完全不投影（静默） | 压缩体、超上限、非 JSON | 不存在（改为报错） |

### 逐条

| 情况 | 修改前 | 修改后 |
|---|---|---|
| 标准 chat / completions / embeddings / responses | 信封 | 信封 |
| `image_url` 为裸字符串 | 带正文 | 信封（提取字符串参与 hash） |
| `image_url` 多层嵌套（`{"url":{"url":"..."}}`） | 带正文 | 信封（提取最内层字符串） |
| `content` 是对象、content 块不是对象 | 带正文 | 信封（按紧凑 JSON 参与 hash） |
| `tools` 不是数组 | 带正文 | 信封（按紧凑 JSON 参与 hash） |
| `prompt` 是混合数组或对象 | 带正文 | 信封（按紧凑 JSON 参与 hash） |
| 单层 gzip / deflate / br / zstd 压缩体 | 整块发给 EPP | 解压后算 hash，只发信封；上游仍收原始压缩体 |
| 多重编码、未知编码、解压失败 | 整块发给 EPP | 500 `cannot decode request body: …` |
| body 不是 JSON，或顶层不是对象 | 整块发给 EPP | 400 `invalid request body: …` |
| POST / PUT / PATCH 无 body | 整块发给 EPP（空） | 400 `invalid request body: request body is required` |
| body 或解压后超过 `maxBufferSize` | 整块流式发给 EPP | 500 `request body too large: … exceeds the gateway buffer limit of N bytes` |
| `prefixCache` 配置非法 / `AGENTGATEWAY_EPP_PREFIX_CACHE` 写错 | warn + 用默认参数（带正文） | 500 `invalid prefixCache configuration: …` |
| 算 hash 失败（仅 precise 链：`/render` 不可达或不支持该形状） | 带正文 | 500 `cannot compute prefix-cache hashes: …` |
| 无 body 的 GET / HEAD / OPTIONS / DELETE | 不投影 | 不投影（无内容可发） |
| 没有任何 prompt 内容（无 `messages`/`prompt`/`input`） | 带正文 | 只发标量字段，不带信封 |
| 读 body 失败（客户端中断等） | 503 | 503 |

### 改动

| 文件 | 内容 |
|---|---|
| `epp_prefix.rs` | `estimate_tokens` 对所有 JSON 形状都产出字节流（认不出的块按紧凑 JSON）；`default_from_env` 返回 `Result`，非法配置不再回退默认值；`render` 模式下形状不支持时报错而不是返回 `None` |
| `epp_body.rs` | 新增 `ProjectionError`（`Read` / `InvalidBody` / `Encoding` / `TooLarge` / `Hash`）；超过缓冲、解压失败、算 hash 失败都变成错误；无 body 的写请求报 400；压缩体解压后投影 |
| `ext_proc.rs` | 新增 `InvalidRequestBody` / `RequestBodyEncoding` / `RequestBodyTooLarge` / `PrefixCacheConfig` / `PrefixCacheCompute` 错误；`NoMoreResponses` 和 `RequestSendReason` 带上断流原因；响应阶段断流（body 模式为 None 时）不再 500，透传响应 |
| `proxy/mod.rs` | `InvalidRequestBody` 映射 400，其余 `ExtProc` 错误保持 500 |

### 测试

- 2249 个单测通过，其中与本轮相关：`unprojectable_requests_are_errors`、`odd_shapes_are_projected_to_an_envelope`、
  `projection_errors_map_to_400_and_500`、`compressed_body_is_projected_and_restored`、
  `estimate_tokens_never_give_up_on_a_shape`、`estimate_tokens_accept_any_image_url_nesting`、
  `buffered_request_body_is_sent_in_bounded_messages`。
- 标准形状的 hash 值不变，已有前缀索引不受影响。

### 上线前需要确认

1. `frontend.http.maxBufferSize` 必须大于最大请求（压缩请求按解压后大小），否则请求 500。
2. `AGENTGATEWAY_EPP_PREFIX_CACHE` 必须合法，写错会导致所有推理请求 500（启动日志有 error）。
3. 客户端若对大 body 做压缩，解压后的大小同样受 `maxBufferSize` 限制。

## 附：10 秒 EPP 调用超时（issue #4146）

`ext_proc failed: no more response messages` / `failed to send request` 的一个独立成因：v1.6.0 给所有策略调用
（含 InferencePool 的 ext_proc）加了硬编码 10 秒 `BackendRequestTimeout`（`httpproxy.rs` 的
`get_or_insert(BackendRequestTimeout(Duration::from_secs(10)))`），计时到 EPP 返回第一条 gRPC 响应为止。
EPP 要收完整个请求体才回，所以在慢链路上大 body 必然超过 10 秒，返回 500，网关日志同时出现
`failed to initialize extproc client: Status { message: "upstream call timeout", source: Some(UpstreamCallTimeout) }`。

- v1.2.1 没有这行默认值，所以旧版本不受影响。
- 上游修复 `aa22c8d0`（PR #4157）只让 `AgentgatewayPolicy` 能挂到 EPP Service 上，不改 10 秒默认值，且只在 v1.7.0+。
- 控制器 v1.2.1 的 CRD 与 xDS 转换都支持 `backend.http.requestTimeout`，可以用锚定 HTTPRoute 绕开（见下方配置）。
- 投影生效后不再受此影响：网关先读完 body、算完 hash 才打开到 EPP 的流，10 秒从流建立时开始计。

### 锚定路由 + requestTimeout

```yaml
apiVersion: gateway.networking.k8s.io/v1
kind: HTTPRoute
metadata: {name: epp-policy-anchor, namespace: <ns>}
spec:
  parentRefs: [{group: gateway.networking.k8s.io, kind: Gateway, name: <gateway>}]
  rules:
  - matches:
    - path: {type: PathPrefix, value: /_epp-policy-anchor}
      headers: [{type: Exact, name: X-Epp-Policy-Anchor, value: "disabled"}]
    backendRefs: [{kind: Service, name: <epp-svc>, port: 9002, weight: 0}]
---
apiVersion: agentgateway.dev/v1alpha1
kind: AgentgatewayPolicy
metadata: {name: epp-call-timeout, namespace: <ns>}
spec:
  targetRefs: [{group: gateway.networking.k8s.io, kind: HTTPRoute, name: epp-policy-anchor}]
  backend: {http: {requestTimeout: 330s}}
```

这条锚定路由不承接流量（路径和 header 都不会命中，权重 0），只用来让 policy 有挂载点。
