# 2 分钟 Demo 路径

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

从 [入门指南](GETTING_STARTED.md) 启动原生工作区，用本地 token 登录 `http://127.0.0.1:8000/`。没有模型 Key 时仍可检查网关和 MCP 目录。聊天与多 Agent 演示需要已配置的模型服务。

## 工作区与 RAG

在 React 工作区创建项目，导入一份文本或 PDF，在项目会话中提问。使用回答里的引用打开原始资料，核对检索结果。离线语料可复跑检索质量评测。[项目空间](WORKSPACE.md) · [离线评测](../evals/README.md)

```powershell
$env:PYTHONHASHSEED = '0'
python evals/runners/run_rag_eval.py
```

## MCP 工具目录

把客户端的 Streamable HTTP 地址指向 `http://127.0.0.1:8000/mcp`，发送本地 Bearer token。先做 `initialize`，再查看 `tools/list`。服务端采用目录能力和工具策略限制调用。[MCP 方法与请求格式](API.md) · [MCP Hub](MCP_HUB.md)

独立无状态 MCP 的持久任务与故障接管使用自己的 Compose、token 和 Redis 状态。[独立 MCP 演练](STATELESS_MCP.md)

## OpenAI 兼容与 Agent

用 OpenAI SDK 将 `base_url` 指向 `http://127.0.0.1:8000/v1`，把本地访问 token 作为客户端凭据。先获取 `/v1/models`，再选择实际可用的模型发起请求。DeepSeek provider 的 API key 在服务端配置。多 Agent 任务可在工作区查看规划、节点状态与综合结果。[OpenAI 兼容接口](API.md) · [A2A 互操作](A2A_HUB.md)

`/healthz`、`/readyz` 和 `/metrics` 提供网关状态。旧 Python demo 与基准样本见[归档说明](../scripts/archive/README.md)。
