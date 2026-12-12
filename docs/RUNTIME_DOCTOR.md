# Runtime Doctor

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

Runtime Doctor 是源码工作区里的 Python 诊断工具。它检查运行环境并可探测已启动的 Rust 网关。[诊断入口](../scripts/doctor.py) · [检查实现](../deepseek_infra/infra/diagnostics/runtime_doctor.py)

## 用法

```powershell
python scripts/doctor.py --offline --json
python scripts/doctor.py --with-server --base-url http://127.0.0.1:8000 --json
```

`--offline` 跳过网络探测，`--with-server` 检查已运行网关的 `/healthz`、`/readyz` 和 `/metrics`。可通过 `--root` 指定要检查的数据目录，使用 `--host` 与 `--port` 选择端口可用性探测地址。诊断会检查目录写入权限，建议对测试目录或当前用户有权管理的工作区运行。

## 结果

- `PASS` 表示该项检查通过。
- `WARNING` 提示可选配置、模型凭据、端口占用或前端 assets 等需要核对。网关已监听时，端口占用符合预期。
- `FAIL` 使命令退出码为 1。JSON 输出适合 CI 与离线排障。

Python 版本和依赖项属于诊断机的工具环境，Docker、桌面与 APK 的原生运行状态由对应的启动与包验证作业提供。正式验收需核对同一提交的证据。[部署](DEPLOYMENT.md) · [云端验证](NATIVE_CLOUD_VERIFICATION.md)
