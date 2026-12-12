# 部署指南（Docker / Compose / 裸机）

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

适用版本：v5.0.0。

默认 Compose 在同一容器中运行 Rust 网关、Go 控制面和 Rust worker，由 Go 的 `deepseek-launch --server` 监督。网关提供 `/`、`/v1`、`/mcp`、`/a2a` 和 `/api/*`。Go 与 worker 的内部端口保留在回环地址。 [架构说明](ARCHITECTURE.md) · [入口脚本](../packaging/native/entrypoint.sh)

## 1. Docker Compose（推荐）

从仓库根目录准备 `.env`，填写所需的模型服务配置，然后启动。默认把容器 `8000` 发布到主机 `127.0.0.1:8000`，将 `deepseek-data` 挂载到 `/data`。

```bash
cp .env.example .env
docker compose up -d --build
docker compose logs --tail=50 deepseek-infra
curl --fail http://127.0.0.1:8000/healthz
curl --fail http://127.0.0.1:8000/readyz
```

通过 `AUTH_TOKEN` 指定本地访问凭据，或用 `docker compose exec deepseek-infra cat /data/.auth-token` 读取容器生成的 token。浏览器打开 `http://127.0.0.1:8000/`。保留数据卷以便重启后继续使用同一工作区。[默认 Compose](../docker-compose.yml) · [安全说明](SECURITY.md)

## 2. 独立无状态 MCP

独立的 Rust `deepseek-stateless-mcp` 服务使用 Redis 存储持久任务与幂等索引。配置 `MCP_AUTH_TOKEN` 后，用自己的 Compose 文件部署。工作区网关的 `/mcp` 继续处理本机工具请求。

```bash
docker compose -f docker-compose.stateless-mcp.yml up -d --build
curl --fail http://127.0.0.1:8010/healthz
```

[独立 MCP 配置、备份及故障演练](STATELESS_MCP.md)

## 3. 纯 Docker

```bash
docker build -t deepseek-infra:5.0.0 .
docker run -d --name deepseek-infra --env-file .env \
  -p 127.0.0.1:8000:8000 -v deepseek-data:/data deepseek-infra:5.0.0
```

镜像以非 root 用户运行，`/healthz` 用于健康检查，`DEEPSEEK_INFRA_STATIC_DIR` 指向编译进镜像的前端。需要分进程部署时，使用原生 Compose 配置，并按拓扑保持内部控制、worker 与浏览器连接。 [Dockerfile](../Dockerfile) · [分服务 Compose](../docker-compose.native.yml)

## 4. 原生主机与桌面

安装同一发布版本的 `deepseek-launch`、`deepseekd`、`deepseek-worker`、`deepseek-gateway` 及随包的 React assets。服务使用 `deepseek-launch --server`。由服务管理器提供 `DEEPSEEK_NATIVE_BIN`、`DEEPSEEK_INFRA_ROOT` 和 `DEEPSEEK_INFRA_STATIC_DIR`，并使用专属用户运行。桌面包通过其平台入口启动并监督原生进程。[托管启动](NATIVE_MANAGED_BOOTSTRAP.md) · [Android APK](APK.md) · [5.0.0 发布资产](releases/5.0.0.md)

## 5. 配置与持久化

| 配置 | 用途 |
| --- | --- |
| `DEEPSEEK_API_KEY` | 云端 DeepSeek provider 的密钥 |
| `AUTH_TOKEN` | 网关公开端点的本地访问凭据 |
| `DEEPSEEK_INFRA_ROOT` | 数据根目录，默认 Compose 为 `/data` |
| `GATEWAY_BIND_ADDR` | Rust 网关监听地址，默认容器内 `0.0.0.0:8000` |
| `DEEPSEEK_INFRA_STATIC_DIR` | 含 `ui/index.html` 的静态资源根 |
| `DEEPSEEKD_PRODUCTION_STORE` | Go 控制状态，默认 Compose 为 `/data/go-control` |

Rust 写入工作区持久状态，Go 独占控制状态。升级前从工作区的备份与恢复界面创建并验证备份。如需冷备，先停止整个原生进程树，再复制数据卷。联邦与远端恢复按受控入口和对象校验流程执行。[签名联邦与灾备](runbooks/SIGNED_FEDERATION_DR.md) · [原生 S3 验证](NATIVE_S3_TRANSPORT.md)

## 6. 暴露与排障

默认保留回环监听。需要在局域网提供服务时，在受控反向代理上配置 TLS 和访问限制，并限制 `/healthz`、`/readyz`、`/metrics` 的访问。Go 控制面和 worker 端口保留在进程网络边界内。[安全说明](SECURITY.md)

| 现象 | 核对 |
| --- | --- |
| 网关未启动 | `docker compose logs --tail=50 deepseek-infra` 中的原生进程退出、配置和目录权限 |
| `/readyz` 返回未就绪 | 以 `/healthz` 和容器日志检查启动进度与控制面或模型配置 |
| 工作区页面不可用 | 使用同一发行包的编译产物和 `static/ui/index.html` |
| 云端模型调用失败 | 在实际部署的环境配置中核对 provider URL 与 API key |

主机端诊断见 [Runtime Doctor](RUNTIME_DOCTOR.md)。发布检查见 [Release Checklist](RELEASE_CHECKLIST.md)。
