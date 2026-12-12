# 实现状态

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

适用版本：v5.0.0。

5.0.0 已交付。所有权清单中的 82 个生产与客户端域归 Rust（60）、Go（21）和 TypeScript（1）。发布验收绑定 `v5.0.0` 对应的提交 `ebd3b5be`。后续提交的资格以各自的 CI 和同一提交证据为准。[所有权清单](../release/native_runtime_ownership_v1.json) · [5.0.0 的交付报告](../release/native_runtime_5_0_evidence_v1.json)

## 生产与客户端模块

| 模块 | 实现与权威边界 | 验证入口 |
| --- | --- | --- |
| 网关、模型路由与公共协议 | Rust 网关提供 React assets、HTTP/SSE、OpenAI 兼容、MCP 与 A2A 门面。控制请求委托 Go 控制面。 | [原生公开路由](NATIVE_PUBLIC_ROUTES.md) · [API](API.md) |
| Agent 与控制面 | `deepseekd` 管理调度、租约、执行授权及控制状态。Rust worker 通过 Protobuf/gRPC 执行已授权操作。 | [控制面接口](GO_PUBLIC_API.md) · [Worker 授权账本](NATIVE_WORKER_AUTHORITY_STORE.md) |
| 检索、工作区与本地状态 | Rust 持久化数据、搜索、媒体与工作区对象。40 个 Rust 持久域由 Rust 运行时写入，Go 独占 `go-control/`。 | [架构说明](ARCHITECTURE.md) · [持久数据路由](DATA_ROUTES.md) |
| 浏览器与媒体 | Rust 浏览器引擎承载 CDP；网关提供浏览器会话、媒体与检索入口。Android 提供平台 OCR。 | [浏览器](BROWSER.md) · [媒体](MEDIA.md) · [Android](APK.md) |
| 备份、存储与灾备 | Rust 负责备份加密、对象传输、恢复和独立联邦节点，Go 编排控制流程。签名与存储效果由原生用例验证。 | [原生 S3](NATIVE_S3_TRANSPORT.md) · [签名联邦](runbooks/SIGNED_FEDERATION_DR.md) |
| 客户端与交付 | React + TypeScript 负责工作区界面。Docker、桌面和 Android 使用同一类 Go/Rust 原生进程。 | [前端模块](FRONTEND_MODULES.md) · [部署](DEPLOYMENT.md) |
| 独立无状态 MCP | Rust 服务在独立 Compose 中运行，Redis 保存任务状态。 | [独立 MCP](STATELESS_MCP.md) |

## 离线工具与当前验证

Python 工作区提供 RAG、安全、工具策略、提示注入与 Agent 评测，以及发布证据、平台诊断和冻结的协议对照。`scripts/production_runtime_inventory.py --check` 检查生产入口与离线源码预算。[离线评测](../evals/README.md) · [归档重放](../scripts/archive/README.md)

主 CI 检查默认和 Android 版 Go 的覆盖率与 race、Rust 行覆盖率、真实 MinIO 和原生全栈容器。独立平台工作流校验发行产物与设备运行情况。[云端验证](NATIVE_CLOUD_VERIFICATION.md) · [证据索引](EVIDENCE_INDEX.md)

早期模块表与原 Python 测试、基准结果保存在发布时的版本记录中。[5.0.0 交付快照中的历史矩阵](https://github.com/leizd/DeepSeek-Infra/blob/ebd3b5be296cc03719e2e28da290c56c6242f5e1/docs/IMPLEMENTATION_STATUS.md)
