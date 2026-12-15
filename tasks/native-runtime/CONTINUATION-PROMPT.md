# 继续 Rust/Go 重构的提示词

<!-- docs-language-switcher:start -->
[中文](../../README.md) / [English](../../README.en.md)
<!-- docs-language-switcher:end -->

把下面整段内容交给下一个 agent。它自带全部上下文，不需要翻历史对话；动手前先按文档核对仓库现状。

---

## 任务

DeepSeek Infra 的 Rust/Go 原生重构已在 **5.0.0 GA** 完成（Tag `v5.0.0` @ `ebd3b5be296cc03719e2e28da290c56c6242f5e1`）：服务端、桌面端、Android、后台任务及全部生产能力由 Rust/Go 承载，**生产运行与发行产物不含 Python 解释器、Python 服务或 Python fallback**。当前工作是对 5.0 GA 之后分支的收口与文档/清单一致性维护；Wave 1–3 的 Python 瘦身已合入 `origin/main`，不得重新引入已归档的 Python 生产入口或 backup/DR/federation 引擎。

浏览器前端保留 React + TypeScript + Vite（构建产物位于 `static/ui/`）。

## 硬性约束（不可协商）

1. **保留现有功能、用户数据、公开接口、安全边界与恢复语义。** 严禁以删功能、缩平台、改云端代理或长期保留混合运行时来降工作量。
2. **One Table, One Authoritative Writer & 机械拒写：** Python（`.dot-dirs` 离线参考）、Go（`go-control/`）与 Rust（effect journal / checkpoints）绝不共享 SQLite 写入；Go/Rust 跨进程契约走版本化 Protobuf/gRPC（`proto/*/v1`），禁止 `cgo`（`CGO_ENABLED=0`）和私签私钥离开 Rust 托管。
3. **`actionId + executionEpoch` 全链路绑定，未知远端效应必须 fail closed 为 `EFFECT_UNKNOWN`。**
4. **不要每完成一小步就停下来问是否继续。** 常规工程决策自行推进；仅在缺少凭据/真机、需要不可逆/高风险操作，或需推送远端/改产品取舍时请示用户。
5. **不得声称未亲眼验证的 PASS；不得下调任何覆盖率或评测门槛。** 必须读取上传的 JSON 报告正文与精确 commit SHA，不能只看 workflow summary。
6. **未获得用户明确授权，不得擅自推送未审阅提交、合并 PR 或触碰真实生产数据。** 先完成可审阅的本地验证与提交，再按规范申请上云或合入。

## 工作位置与当前仓库真相

| 项 | 已核实状态 |
| :--- | :--- |
| 主工作区 | `D:/deepseek` |
| 当前分支 | `chore/docs-legacy-cleanup-20261215`（基于 `origin/main` `279c1d6c`，本地待审阅提交；旧的 `chore/wave2-prune-legacy-backup-python` @ `e2359f87` 已通过 PR #206 合入 `main`） |
| `origin/main` | `279c1d6cbbcce746560045c813297516c74023c5`（PR `#217` 合并结果；已包含 5.0.0 GA、Wave 1–3） |
| 保留未跟踪项 | `D:/deepseek` 下的 `.local/`、`ai-digest-2026-10-17.md` 及 `stash@{0}`（`a7ca1ce0`）——**禁止清理或改动** |
| 其他遗留 worktree | `D:/deepseek-worktrees/tip20261106`（`codex/rust-coverage-stage1-20261120` `10783fea`）、`C:/Users/12393/.codex/worktrees/1ed9/deepseek`（`codex/native-runtime-completion` `0caf8ec4`）等；未经审阅与确认不要直接删改 |

**先读** `tasks/native-runtime/HANDOFF.md` 与 `AGENTS.md`，再看 `release/native_runtime_ownership_v1.json`、`release/production_runtime_inventory_v1.json`、`release/native_runtime_5_0_evidence_v1.json`、`docs/plans/5.0-python-debloating-plan.md` 与 `scripts/archive/README.md`。

## 已核实的当前基线

- **5.0.0 GA 证据**：`release/native_runtime_5_0_evidence_v1.json` 为 `DELIVERED`（`release: 5.0.0`，`provenance.exact_head: ebd3b5be296cc03719e2e28da290c56c6242f5e1`，`release_tag: v5.0.0`，15/15 gates、7/7 zero-Python measurements、6/6 platforms、0 blockers）。已提交的纯 JSON 证明文件位于 `release/native-runtime-evidence-5.0/ga-v5.0.0/`。
- **所有权矩阵**：`release/native_runtime_ownership_v1.json` 共 84 个域；`current_production_authority: "rust_go"`；生产域 owner 为 Rust 60、Go 21，Python 2 个参考域、TypeScript 1 个前端域。
- **生产入口清单**：`release/production_runtime_inventory_v1.json` 的 `legacy_production_entries: []`、`retired_python_entries` 18 项全部 `absent: true`、`http_routes_only_on_python: []`、`background_workers_still_python_or_typescript: []`、`android_activity.packaged_native_binary: true`。根目录 `launch.bat` / `launch.sh` / `launch_mobile.py` / `launch_mobile.sh` 与 `requirements-mobile.txt` 均已不在当前树。
- **Wave 2 归档**：Python backup / DR / resilience / federation 引擎与测试已从当前树移除，完整历史实现、测试和夹具生成器保存在只读 Tag `archive/python-oracle-v5.0.0`（`ebd3b5be296cc03719e2e28da290c56c6242f5e1`）；当前树保留离线 oracle / 诊断 / 发布工具，不再包含 Python `backup_*`、`resilience_*`、`federation_*`、`federated_*` 模块。
- **历史 CI 记录**：`release/native_runtime_gate_evidence_v1.json` 与 5.0 之前的分阶段门禁文件仍按测试固定；不要孤立修改它们。Wave 2 之后 Python 5-MinIO 作业已从 `ci.yml` 移除，当前真实 MinIO/双 Fleet 验证由 `native-s3-transport` job 与 Rust/Go 原生测试承担。
- **Wave 3 离线工具整合**：`origin/main` 已包含 Wave 3 离线 Python 工具整合；`scripts/production_runtime_inventory.py --check` 强制离线工具包源码不超过 19,999 行，当前为 19,999 行，新增脚本前需先腾出预算。

## 当前剩余工作（按优先级）

1. **收口当前分支**：审阅 `chore/docs-legacy-cleanup-20261215`（基于 `origin/main` `279c1d6c`）的文档/清单修正提交，确认后推送并创建 PR；不要重复合入已进 `main` 的 `chore/wave2-prune-legacy-backup-python`。
2. **完成文档与清单核对**：确认活跃文档不再把已删除的 Python 测试/脚本/入口描述为当前可用（历史引用应指向 `archive/python-oracle-v5.0.0`），并保持 `python scripts/check_doc_links.py`、`python scripts/update_docs_language_nav.py --check`、`python scripts/check_release_version.py`、`python scripts/production_runtime_inventory.py --check` 全绿。
3. **核对 EVIDENCE_INDEX 与 Evidence inventory**：5.0.0 当前有 15 个 required-for-GA 路径（4 个已提交的 `evals/reports/*` 报告，11 个为 CI 生成、不提交到工作树）和 11 个 optional 路径；如修改 `deepseek_infra/infra/diagnostics/evidence_inventory.py`，必须同步相关测试与文档。
4. **维护离线工具包预算**：`scripts/production_runtime_inventory.py --check` 当前强制 19,999 行预算；新增 `scripts/`、`evals/` 或 `deepseek_infra/infra/diagnostics/` Python 源码前必须先减少同等行数，并遵守 `docs/plans/5.0-python-debloating-plan.md` 与冻结契约。

## 本机环境与验证规则（Windows 11 / PowerShell）

- **遵循 `AGENTS.md` 与 `docs/NATIVE_CLOUD_VERIFICATION.md`**：本机禁止启动 Cargo 本地编译/测试、Go `-race`（缺少 MinGW 运行时 DLL `0xc0000139`）或 Docker 镜像/容器栈；这些验证一律经授权后在 GitHub Actions（`ci.yml` / `rust-cloud.yml` / `native-android-cloud.yml`）执行，且只下载小型报告/覆盖率，不下载编译缓存或镜像卷。
- **本机可用门禁**：
  ```powershell
  ruff check .
  mypy deepseek_infra tests scripts evals
  python scripts/check_go_gofmt_index.py
  python scripts/update_docs_language_nav.py --check
  python scripts/check_doc_links.py
  python scripts/check_release_version.py
  python scripts/native_runtime_contract.py --check
  python scripts/production_runtime_inventory.py --check
  python scripts/control_plane_shadow.py --check
  pytest -m "not integration and not slow" -p no:cacheprovider
  ```
- **PowerShell 注意事项**：不用 Bash `&&` 或 heredoc（Python 脚本用 `@' ... '@ | python -`，且 `@'` 必须位于管道左侧）；`rg` 禁止直接传未展开 `*` 通配；解析 `gh` CLI JSON 时设置 `$env:PYTHONIOENCODING = "utf-8"` 避免 Windows `gbk` 解码报错。
- **推送与派发**：本机 `git` HTTPS 传输可直接使用（如遇 TLS 瞬断再采用 API 建树推送并断言 tree 相等）；非 `main` 分支修改后需先获授权再推送并 `gh workflow run ci.yml --repo leizd/DeepSeek-Infra --ref <branch>`；新提交覆盖旧 run 时及时取消旧 run，避免误读中断失败。

## 每轮回报格式

每轮结束只陈述亲眼读过或执行过的结果：做了什么、本地及云端精确 commit / run URL / 产物实测数值证明了什么、还剩哪些具体阻塞项、下一步是什么。
