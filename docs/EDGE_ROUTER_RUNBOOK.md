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

## 配置本地语义检索和缓存

启动第二个 `llama-server`，加载具有池化配置的多语言 embedding GGUF。

```text
llama-server --host 127.0.0.1 --port 8082 --model /path/to/embedding-model.gguf --alias llama/embed --embeddings
```

将 `LOCAL_RAG_EMBEDDING_PROVIDER` 设为 `llama_server`，将 `LOCAL_RAG_LLAMA_BASE_URL` 设为 `http://127.0.0.1:8082`。在 `LOCAL_RAG_EMBEDDING_MODEL` 中填写别名，在 `LOCAL_RAG_EMBEDDING_DIMENSIONS` 和 `LOCAL_RAG_EMBEDDING_MODEL_SHA256` 中分别填写模型的向量维数和文件 SHA-256。更新模型文件时同步更新 SHA-256。模型服务需要认证时，使用专用的 `LOCAL_RAG_LLAMA_TOKEN`。

语义缓存只向回环向量服务发送最新一轮用户文本。重用回答要求会话上下文、模型文件版本和向量维数都匹配。向量服务不可用时，重复文本的精确缓存仍可命中，语义复用会跳过并记录 `embedding_unavailable`。

`/v1/chat/completions` 的纯文本请求可以设置 `tool_choice: "none"` 启用语义缓存。JSON 和 SSE 响应共用缓存，命中时直接返回已完成的文本，trace 记录 `semanticCacheHit`。

使用 `POST /api/rag/reindex` 更新工作区文件的向量索引。完成后，`GET /api/rag/status` 的 `nativeIndexReady` 为 `true`，`search_files` 和 `/api/rag/eval` 会使用该索引。文件内容或向量模型变更后需要重建索引。

如需对候选文件片段再排序，请运行支持 `--reranking` 的 GGUF 模型服务，并配置 `LOCAL_RAG_RERANKER_BASE_URL` 与 `LOCAL_RAG_RERANKER_MODEL`。每次查询最多将相关性最高的 32 个候选片段发往回环重排服务。

```text
llama-server --host 127.0.0.1 --port 8083 --model /path/to/reranker.gguf --alias llama/rerank --reranking
```

## 检查原生服务

1. 按 [部署指南](DEPLOYMENT.md) 启动网关，并确认 `/healthz` 返回可用状态。
2. 用本地访问 token 查询 `/v1/models`，选择实际返回的 `ollama/<模型名>` 或云端模型。
3. 通过 `/v1/chat/completions` 发起一次请求。端侧路由配置用 `GET /api/edge/status` 核对，`POST /api/edge/route-preview` 用于查看给定请求的路由判断。

[状态路由](../rust/crates/deepseek-gateway/src/edge_status_routes.rs) · [预览路由](../rust/crates/deepseek-gateway/src/edge_action_routes.rs) · [公开 API](API.md)

## 证据与故障排查

模型不可用时，核对网关实际访问到的 provider 地址、模型服务状态和认证配置。路由预览描述判定结果，实际推理需要请求真实模型服务并验证返回内容。主 CI 的受控 provider 结果与实机模型报告各自绑定其运行环境。

旧 Python GGUF、MLC 和 Ollama 冒烟步骤保存在[归档文档](https://github.com/leizd/DeepSeek-Infra/blob/dcd5ebb832c292826de83fdc49228e1b3ee66085/docs/EDGE_ROUTER_RUNBOOK.md)中。
