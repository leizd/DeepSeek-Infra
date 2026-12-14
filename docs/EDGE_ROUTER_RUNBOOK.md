# 边缘路由运维手册

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

适用版本：v5.0.0。

Rust 网关负责公开的 OpenAI 兼容入口与模型接入。使用 `/v1/models` 查看可用模型。`OLLAMA_ENABLED=1` 启用 Ollama，`OLLAMA_BASE_URL` 指向网关能够访问的服务地址。主机运行时的默认 Ollama 地址为 `http://127.0.0.1:11434`，Compose 中请根据两项服务实际的网络位置设置地址。[Rust 网关的 Ollama 分支](../rust/crates/deepseek-gateway/src/chat_cascade.rs)

## 在网关主机上运行 GGUF 文本模型

在网关所在主机安装原生 `llama-server` 并准备一个支持对话的 GGUF 模型。服务自行管理模型加载和进程生命周期。

```text
llama-server --host 127.0.0.1 --port 8081 --model /path/to/chat-model.gguf --alias llama/local
```

在网关进程环境中设置以下变量。使用认证的模型服务还需配置它自己的 `EDGE_LLAMA_TOKEN`。

```dotenv
EDGE_INFERENCE_ENABLED=1
EDGE_INFERENCE_PROVIDER=llama_server
EDGE_LLAMA_BASE_URL=http://127.0.0.1:8081
EDGE_MODEL_NAME=llama/local
```

当 `GET /api/edge/status` 的 `edgeInference.loaded` 为 `true` 且 `/v1/models` 返回 `llama/local` 后，在工作台选择该本地模型，或在 `POST /v1/chat/completions` 的 `model` 字段中使用相同别名。使用 `/api/chat` 的客户端也可以通过 `edgeMode: "local"` 选择配置的本地模型。API 支持文本 JSON 和 SSE，工作台使用 NDJSON。本地模型服务不可用会返回 `LOCAL_MODEL_UNAVAILABLE`，客户端可以保留当前模型选择并在服务恢复后重试。联网、记忆和多 Agent 需要选择相应的云端模型。

[llama-server 参数与 HTTP 接口](https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md)

## 由原生启动器托管模型包

在与目标平台架构一致的 Windows、macOS 或 Linux 主机上，使用 Node.js 24 准备模型包。

```text
node scripts/provision_local_ai_models.mjs /path/to/native-bundle
```

下载约 1.6 GB。脚本校验固定版本的 llama.cpp、对话模型、多语言向量模型和重排模型，再将完整文件写入发行包的 `local-ai/`。移动整个发行包即可在离线主机上运行，启动器会自动加载模型包。[模型资产与校验值](../release/local_ai_model_pack_v1.json)

模型包启用由本地向量模型驱动的对话缓存。工作台和 SDK 共用缓存，并按生成参数、模型校验值、项目及检索片段限定复用范围。SDK 缓存命中返回 `x-deepseek-semantic-cache: hit` 和零生成用量。手动托管时，通过 `EDGE_MODEL_SHA256` 提供已验证的 GGUF 校验值。

配置本地模型后，可在工作台的模型菜单选择「端云自动」。本地服务就绪时，简单的纯文本请求交给 GGUF 模型，复杂或需要联网的请求由工作台默认云端模型处理。工作台检测到离线或缺少云端密钥时，会发送 `privacy: "local_only"` 并提供本地检索选项。也可通过 `EDGE_MODE=auto` 或在工作台聊天请求中指定 `edgeMode: "auto"` 启用自动路由。

### Android 离线模型版

准备模型时使用与项目一致的 Android NDK 27.3。构建命令生成 `arm64-v8a` 和 `x86_64` 的原生模型服务，两种 ABI 共用一组 GGUF 权重。

```text
node scripts/provision_android_local_ai.mjs /path/to/ndk/27.3.13750724 /path/to/android-local-ai
gradle -p android -PdeepseekLocalAiPack=/path/to/android-local-ai :app:assembleDebug
```

安装此 APK 后，应用会校验并流式解包模型，再通过 Go 启动器加载设备对应的 ABI 配置。工作台出现本地模型后即可离线对话。手动运行 `native-android-cloud.yml` 时启用 `local_ai_models`，会在关闭设备网络的模拟器上执行文件上传、跨语言检索和真实 GGUF 对话。

### 自定义模型包

将平台对应的 `llama-server` 放入启动器的原生二进制目录。Windows 使用 `llama-server.exe`，Android 使用 `libdeepseek_llama_server.so`。在发行包的 `models/local-inference.json` 配置模型，或通过 `DEEPSEEK_LOCAL_AI_PROFILE` 指定模型包清单。每个 GGUF 路径相对于清单所在目录。

```json
{
  "schemaVersion": 1,
  "serverSha256": "<llama-server SHA-256>",
  "chat": {"file": "chat.gguf", "sha256": "<SHA-256>", "alias": "llama/local", "gpuLayers": 0, "sleepIdleSeconds": 300},
  "additionalChat": [
    {"file": "coder.gguf", "sha256": "<SHA-256>", "alias": "llama/coder", "contextTokens": 8192}
  ],
  "embeddings": {"file": "embed.gguf", "sha256": "<SHA-256>", "alias": "llama/embed", "dimensions": 1024},
  "reranker": {"file": "reranker.gguf", "sha256": "<SHA-256>", "alias": "llama/rerank"}
}
```

启动器先校验二进制和模型文件的 SHA-256，再托管配置中的模型进程。默认端口依次为 8081、8082、8083，附加对话模型（`additionalChat`）从 8084 起顺延，均监听回环地址。每项模型可以配置 `port`、`contextTokens`、`threads`、`gpuLayers`（`LLAMA_ARG_N_GPU_LAYERS`）与 `sleepIdleSeconds`（`LLAMA_ARG_SLEEP_IDLE_SECONDS`）。启动器为每个进程生成独立令牌，并将主模型配置与附加模型列表（`EDGE_LOCAL_MODELS`）仅隔离交付给 Rust 网关。

## 配置本地语义检索和缓存

启动第二个 `llama-server`，加载具有池化配置的多语言 embedding GGUF。

```text
llama-server --host 127.0.0.1 --port 8082 --model /path/to/embedding-model.gguf --alias llama/embed --embeddings
```

将 `LOCAL_RAG_EMBEDDING_PROVIDER` 设为 `llama_server`，将 `LOCAL_RAG_LLAMA_BASE_URL` 设为 `http://127.0.0.1:8082`。在 `LOCAL_RAG_EMBEDDING_MODEL` 中填写别名，在 `LOCAL_RAG_EMBEDDING_DIMENSIONS` 和 `LOCAL_RAG_EMBEDDING_MODEL_SHA256` 中分别填写模型的向量维数和文件 SHA-256。更新模型文件时同步更新 SHA-256。模型服务需要认证时，使用专用的 `LOCAL_RAG_LLAMA_TOKEN`。

语义缓存只向回环向量服务发送最新一轮用户文本。复用要求会话上下文、模型文件版本和向量维数一致。系统生成的时间上下文按小时归组，时效性问题和需要外部查证的问题会绕过缓存。向量服务不可用时，匹配当前上下文的重复文本仍可命中精确缓存，语义复用会跳过并记录 `embedding_unavailable`。

`/v1/chat/completions` 的纯文本请求可以设置 `tool_choice: "none"` 启用语义缓存。JSON 和 SSE 响应共用缓存，命中时直接返回已完成的文本，trace 记录 `semanticCacheHit`。

使用 `POST /api/rag/reindex` 更新工作区文件的向量索引：
- `{"action":"reindex"}` 默认执行**增量向量同步**，按分块内容摘要复用未变更向量、仅重新向量化新增/改动分块并清理已删除分块（响应中 `nativeSync` 返回 `reusedVectors` / `embeddedVectors` / `prunedVectors`）。
- `{"action":"rebuild"}` 强制清空并全量重建向量索引。

原生检索采用 **BM25 + 稠密向量 RRF 融合排序**（含精确子串加权，`GET /api/rag/status` 中 `hybridSearch` 为 `local_bm25+dense` 或 `local_bm25+dense+rerank`），兼顾跨语言语义理解与错误码/标识符精确命中。完成后，`GET /api/rag/status` 的 `nativeIndexReady` 为 `true`。在工作台选择本地模型并打开「本地检索」，或向 `/v1/chat/completions` / `/v1/responses` 添加 `localRagEnabled: true`。项目会话只查该项目的文件，未关联项目的会话查工作区根范围的文件。`search_files` 和 `/api/rag/eval` 也使用原生混合索引。

此外，配置本地向量与重排服务后，网关直接对外暴露标准接口：
- `POST /v1/embeddings`（OpenAI 兼容，支持 `float` / `base64` 编码与自动分批）
- `POST /v1/rerank`（支持 `top_n` 与 `return_documents`）

如需对候选文件片段再排序，请运行支持 `--reranking` 的 GGUF 模型服务，并配置 `LOCAL_RAG_RERANKER_BASE_URL` 与 `LOCAL_RAG_RERANKER_MODEL`。每次查询最多将相关性最高的 32 个候选片段发往回环重排服务。

单槽 CPU 推理可能串行处理一批输入。向量请求的默认时限为每条 5 秒，重排请求的默认时限为每个候选 5 秒且至少 10 秒，两者默认每批最多 30 秒。显式设置 `LOCAL_RAG_LLAMA_TIMEOUT_SECONDS` 或 `LOCAL_RAG_RERANKER_TIMEOUT_SECONDS` 后，配置值直接作为整批时限，范围为 1 至 120 秒。

```text
llama-server --host 127.0.0.1 --port 8083 --model /path/to/reranker.gguf --alias llama/rerank --reranking
```

## 检查原生服务

1. 按 [部署指南](DEPLOYMENT.md) 启动网关，并确认 `/healthz` 返回可用状态。
2. 用本地访问 token 查询 `/v1/models`，选择实际返回的 `ollama/<模型名>` 或云端模型。
3. 通过 `/v1/chat/completions` 发起一次请求。端侧路由配置用 `GET /api/edge/status` 核对，`POST /api/edge/route-preview` 用于查看给定请求的路由判断。

[状态路由](../rust/crates/deepseek-gateway/src/edge_status_routes.rs) · [预览路由](../rust/crates/deepseek-gateway/src/edge_action_routes.rs) · [公开 API](API.md)

## SDK 多模型网关

通过 `DEEPSEEK_PROVIDER_MODELS` 登记允许调用的完整模型 ID。网关会在 `/v1/models` 和 `/api/config` 列出已配置的模型，并通过 `GET /api/providers/status` 暴露实时熔断状态、EMA 延迟与定价摘要。支持以下入口与能力：
- **入口协议**：`POST /v1/chat/completions`、`POST /v1/responses`（OpenAI Responses API JSON + SSE，自动适配所有多模型后端、`route/auto`、本地 `llama/*` 与原生 `deepseek-*`）以及工作台 `POST /api/chat`（支持在模型下拉框直接选择多 Provider / `route/auto`，并在「连接设置」切换路由优先级与隐私边界）。
- **跨 Provider 统一能力**：全链路支持多模态图片（`image_url` HTTPS / `data:image/*;base64`）、函数工具调用（`tools` / `tool_choice` / `tool_calls` / `role: "tool"`）、结构化输出（`response_format`: `json_object` / `json_schema`）、`stop` 停止词以及推理摘要透传。
- **自定义 HTTPS 代理与有序 Failover**：默认仅允许官方 HTTPS 端点或回环地址；可通过 `DEEPSEEK_PROVIDER_ALLOWED_HOSTS`（逗号分隔域名白名单）或 `DEEPSEEK_PROVIDER_ALLOW_CUSTOM_ORIGINS=1` 启用受控 HTTPS 代理（始终拦截内网/私网 IP）。`route/auto` 以及显式 `fallbackModels` / `DEEPSEEK_PROVIDER_FALLBACK_MODELS` 在首个字节发出前发生可重试故障（5xx/429/熔断/本地不可用）时自动顺延至下一个健康候选，并通过响应头 `x-deepseek-provider-used` 与 `x-deepseek-failover-count` 透出路由结果。
- **多信号端云路由预览**：`POST /api/edge/route-preview` 支持 `privacy`、`maxEstimatedCostUsd` 与 `routingPriority`，并输出多信号复杂度评分（`complexity.score` / `tier` / `signals`）与候选模型排序（`providerRouting`）。

| 模型 ID | 上游接口 | 网关环境变量 |
| --- | --- | --- |
| `deepseek/deepseek-v4-flash`、`deepseek/deepseek-v4-pro` | DeepSeek Chat Completions | `DEEPSEEK_API_KEY`、`DEEPSEEK_API_URL` |
| `openai/<model-id>` | OpenAI Responses | `OPENAI_API_KEY` |
| `anthropic/<model-id>` | Anthropic Messages | `ANTHROPIC_API_KEY` |
| `gemini/<model-id>` | Gemini GenerateContent | `GEMINI_API_KEY` |
| `vllm/<model-id>` | vLLM Chat Completions | `DEEPSEEK_VLLM_ORIGIN`、按需设置 `VLLM_API_KEY` |
| `ollama/<model-id>` | Ollama OpenAI 兼容接口 | `DEEPSEEK_OLLAMA_ORIGIN`、按需设置 `OLLAMA_API_KEY` |

[OpenAI Responses](https://developers.openai.com/api/reference/resources/responses/methods/create) · [Anthropic Messages 流](https://platform.claude.com/docs/en/build-with-claude/streaming) · [Gemini GenerateContent](https://ai.google.dev/api/generate-content) · [vLLM Chat Completions](https://docs.vllm.ai/en/stable/serving/online_serving/openai_compatible_server/) · [Ollama OpenAI 兼容接口](https://docs.ollama.com/api/openai-compatibility)

启用 `DEEPSEEK_PROVIDER_AUTO_ENABLED=1` 后可使用 `route/auto`。简单文本优先使用可用的端侧模型。复杂任务优先挑选符合预算的云端候选。通过 `DEEPSEEK_PROVIDER_PRICES` 配置每百万输入和输出 token 的美元估算价，未配置价格的云端模型仍可显式选择。`maxEstimatedCostUsd` 为单次路由估算上限，`routingPriority` 可设为 `cost` 或 `latency`。

在 `DEEPSEEK_PROVIDER_MODELS` 中加入 `deepseek/deepseek-v4-flash` 或 `deepseek/deepseek-v4-pro`，即可让 DeepSeek 参加自动选模。这两个别名默认使用网关内置的价格估值，可在价格表中覆盖。端点限官方 HTTPS 地址或回环地址，路径为 `/chat/completions` 或 `/v1/chat/completions`。不带前缀的 DeepSeek 模型继续使用原生工具和记忆流程。

```dotenv
DEEPSEEK_PROVIDER_AUTO_ENABLED=1
DEEPSEEK_PROVIDER_MODELS=deepseek/deepseek-v4-flash,vllm/local-chat
DEEPSEEK_VLLM_ORIGIN=http://127.0.0.1:8002
```

请求中设置 `privacy: "local_only"` 后，网关只会选择本地 GGUF、vLLM 或 Ollama。设置 `localRagEnabled: true` 需要可用的 GGUF 模型。复杂请求在没有符合预算和健康条件的候选时，也可以选用支持当前输入的 GGUF 模型。网关在发出请求前完成选择。上游连续出现传输错误、限流或服务端错误时，网关会暂停向该模型发起请求，冷却后允许一次探测。

### 检查每次调用的用量

- `maxEstimatedCostUsd` 用于发送前估算，设为 0 只允许零估价的调用。原生 DeepSeek 按组装后的首轮请求估算，后续工具轮次会增加实际开销。账本使用上游报告的用量，按 `memoryScope`、项目、全局的顺序归集。缓存命中不增加模型调用次数。
- SDK 可以通过 `context_summary` 传入先前的摘要，工作台也支持 `contextSummary`。本地和已登记的文本模型在滑动窗口中保留系统指令和最新用户轮次。
- 原生追踪开启时，从 JSON 或 SSE 的 `x-deepseek-trace-id` 响应头取出 ID，读完响应后查询 `GET /api/traces/{traceId}`。查看 `metadata.semanticCacheHit`、`summary.totalTokens` 和 `spans[].usage`。检查缓存时可读取 `x-deepseek-semantic-cache`。设置 `semanticCacheEnabled: false` 可跳过缓存。

SDK 请求可传入 `context_summary`，使用 [上下文压缩 API](API.md) 返回的摘要，并附上最近消息。网关使用现有的上下文窗口和 token 裁剪策略。

模型包会把 GGUF 上下文大小传给网关。输入超过预算时，网关优先保留系统消息和最近的完整轮次，SDK 响应以 `x-deepseek-context-dropped-messages` 返回裁掉的消息数。独立托管时可通过 `EDGE_CONTEXT_TOKENS` 传入与 llama-server 一致的窗口大小。`/api/compress-context` 接收 `compressionModel` 为本地模型别名，也可用 `privacy: "local_only"` 生成离线摘要。

## 证据与故障排查

手动运行主 CI 时可以启用 `local_ai_models`。作业安装固定模型，在只开放回环接口的网络命名空间启动发行包，并记录跨语言检索指标和 GGUF 对话结果。报告路径为 `real-local-ai-models.json`。

同一作业启动 Rust stateless MCP 和 Redis，用一个原生命令产生任务日志。网关在客户端同意后把日志交给本地模型，并把摘要通过 MCP 返回。链路证据写入 `native-stateless-mcp.json`。

`native-ai-clients.json` 记录 LangGraph 和 CrewAI 的 A2A 任务，以及 Claude Code 的 MCP 文件读取。Claude Code 的验收用回环 Messages 服务提供工具调用指令，再校验网关返回的文件内容。

模型不可用时，核对网关实际访问到的 provider 地址、模型服务状态和认证配置。路由预览描述判定结果，实际推理需要请求真实模型服务并验证返回内容。主 CI 的受控 provider 结果与实机模型报告各自绑定其运行环境。

旧 Python GGUF、MLC 和 Ollama 冒烟步骤保存在[归档文档](https://github.com/leizd/DeepSeek-Infra/blob/dcd5ebb832c292826de83fdc49228e1b3ee66085/docs/EDGE_ROUTER_RUNBOOK.md)中。
