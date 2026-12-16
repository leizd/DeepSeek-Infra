# 30 秒极速安装与分发渠道（v5.0.0 零 Python 原生包）

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

适用版本：v5.0.0。

DeepSeek Infra 5.0 全部 82 个生产与客户端域已迁移至原生 Rust + Go（`CGO_ENABLED=0`），彻底移除 Python 运行时依赖。以下 5 个渠道均直接分发零 Python 单体原生包（含 `deepseek-launch`、`deepseekd`、`deepseek-gateway`、`deepseek-worker`、`deepseek-cli`、`deepseek-federation-node` 与 React 工作台 UI）。

## 1. Homebrew（macOS Apple Silicon / Intel & Linux）

```bash
# 从本地仓库或 Tap Formula 安装
brew install --formula packaging/homebrew/deepseek-infra.rb

# 启动本地工作台（http://127.0.0.1:8000）
deepseek-infra --server

# 或作为后台守护服务运行
brew services start deepseek-infra

# 使用原生单文件编码 Agent CLI
deepseek-cli --help
```

Formula 源文件：[packaging/homebrew/deepseek-infra.rb](../packaging/homebrew/deepseek-infra.rb)

## 2. Winget（Windows 10 / 11 x64）

```powershell
winget install --id leizd.DeepSeekInfra --version 5.0.0

# 启动工作台与编码 CLI
deepseek-infra --server
deepseek-cli --help
```

Winget v1.6 清单目录：[packaging/winget/manifests/l/leizd/DeepSeekInfra/5.0.0/](../packaging/winget/manifests/l/leizd/DeepSeekInfra/5.0.0/leizd.DeepSeekInfra.yaml)

## 3. Scoop（Windows 便携绿色版）

```powershell
scoop install packaging/scoop/deepseek-infra.json
deepseek-infra --server
```

Scoop 清单源文件：[packaging/scoop/deepseek-infra.json](../packaging/scoop/deepseek-infra.json)（内置 `persist` 保留 `data` 与 `.env`，自动配置 `DEEPSEEK_RUNTIME_MODE=python_disabled` 与 `DEEPSEEKD_MODE=authoritative`）。

## 4. Docker / GHCR（多架构 `linux/amd64` + `linux/arm64`）

```bash
docker run -d --name deepseek-infra \
  -p 127.0.0.1:8000:8000 \
  -v deepseek-data:/data \
  -e DEEPSEEK_API_KEY="$DEEPSEEK_API_KEY" \
  ghcr.io/leizd/deepseek-infra:5.0.0
```

独立无状态 MCP 执行平面镜像：

```bash
docker pull ghcr.io/leizd/deepseek-stateless-mcp:5.0.0
```

## 5. Android APK（零 Python 原生 `arm64-v8a` + `x86_64`）

每次发布标签（`v*`）通过 [release-distribution.yml](../.github/workflows/release-distribution.yml) 自动构建并上传 `deepseek-infra-5.0.0-android-universal.apk` 与 `SHA256SUMS.txt`：

```bash
adb install -r deepseek-infra-5.0.0-android-universal.apk
```

打包细节见 [Android 原生构建说明](APK.md)。

## 自动化发布与校验

所有包管理器清单由 [generate_distribution_manifests.mjs](../scripts/generate_distribution_manifests.mjs) 与根 [VERSION](../VERSION) 保持强同步：

```bash
# 本地校验版本号与清单结构一致性
node scripts/generate_distribution_manifests.mjs --check

# 发布流水线填入真实 SHA256SUMS.txt
node scripts/generate_distribution_manifests.mjs --version 5.0.0 --checksums dist/SHA256SUMS.txt
```
