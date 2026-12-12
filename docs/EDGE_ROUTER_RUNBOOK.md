# 边缘路由运维手册

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

适用版本：v5.0.0。

Rust 网关负责公开的 OpenAI 兼容入口与模型接入。使用 `/v1/models` 查看可用模型。`OLLAMA_ENABLED=1` 启用 Ollama，`OLLAMA_BASE_URL` 指向网关能够访问的服务地址。主机运行时的默认 Ollama 地址为 `http://127.0.0.1:11434`，Compose 中请根据两项服务实际的网络位置设置地址。[Rust 网关的 Ollama 分支](../rust/crates/deepseek-gateway/src/chat_cascade.rs)

## 检查原生服务

1. 按 [部署指南](DEPLOYMENT.md) 启动网关，并确认 `/healthz` 返回可用状态。
2. 用本地访问 token 查询 `/v1/models`，选择实际返回的 `ollama/<模型名>` 或云端模型。
3. 通过 `/v1/chat/completions` 发起一次请求。端侧路由配置用 `GET /api/edge/status` 核对，`POST /api/edge/route-preview` 用于查看给定请求的路由判断。

[状态路由](../rust/crates/deepseek-gateway/src/edge_status_routes.rs) · [预览路由](../rust/crates/deepseek-gateway/src/edge_action_routes.rs) · [公开 API](API.md)

## 证据与故障排查

模型不可用时，核对网关实际访问到的 provider 地址、模型服务状态和认证配置。路由预览描述判定结果，实际推理需要请求真实模型服务并验证返回内容。主 CI 的受控 provider 结果与实机模型报告各自绑定其运行环境。

旧 Python GGUF、MLC 和 Ollama 冒烟步骤保存在[归档文档](https://github.com/leizd/DeepSeek-Infra/blob/dcd5ebb832c292826de83fdc49228e1b3ee66085/docs/EDGE_ROUTER_RUNBOOK.md)中。
