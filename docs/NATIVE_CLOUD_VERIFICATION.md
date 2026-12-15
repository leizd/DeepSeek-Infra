# Rust、Go 和 Docker 云端验证

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

本任务在 GitHub Actions 上编译、测试 Rust/Go，以及构建、启动 Docker 验证容器。
本机保留源码、已安装的工具和小型报告。日常源码修改、格式和类型检查仍可在本机完成。

> **状态说明（v5.0.0 GA）：** 本文记录 5.0 迁移与平台验收过程，部分章节保留了当时的迁移期判断（如“NOT_READY”）。最终 5.0.0 GA 交付状态以 `release/native_runtime_5_0_evidence_v1.json`（`DELIVERED`）与 [5.0.0 发布说明](releases/5.0.0.md) 为准。

Go 与 Docker 使用已有的 `.github/workflows/ci.yml`。它包含 Go 格式、vet、测试、
race、默认与 Android 变体的原有 95% 覆盖率门槛，以及实际 Go/Rust 进程边界。
Docker 作业验证原生发行包、Compose、实际容器和零 Python 全栈。`native-s3-transport` 单独运行真实 MinIO，并为当前提交保留实际通过的用例清单。
历史 Python 五实例作业可以从 [归档标签](../scripts/archive/README.md) 手动重放。
`rust-cloud.yml` 在五个 runner 上并行验证完整 Rust 工作区、80% 行覆盖率、
原生启动与媒体读取、媒体写入，以及原生发布包与 Agent 进程。媒体读取在同一
runner 上跟随默认原生启动验收，复用 Go 构建缓存。各进程作业使用自己的临时
目录、端口和构建输出。

`Rust checks` 等所有作业通过后，核对报告的提交和运行编号，并生成
`rust-cloud-checks-<SHA>`。覆盖率仍由 `rust-cloud-coverage-<SHA>` 提供。
可在各作业的 `rust-cloud-check-<作业>-<SHA>` 产物中查看失败日志和存储用量。

`scripts/replay_native_checks.py verify_native_default_bootstrap` 另外验证实际生产启动器从空数据目录启动，
通过公共 Agent API 暂停确认计划、重启整条启动链，再完成依赖任务和综合回答。
该验收不预置控制库，不调用离线签名初始化工具，不手动提供签名或私有 TLS 配置；
Python 只充当离线受控模型服务与结果检查器。首次测试提交的生产启动实现保持原样，
必须收集实际公共 API 的语义失败后再补齐默认初始化。编译或夹具失败不算该项 RED。
通过此项也不代表真实供应商、Android worker、全部功能或完整迁移已获验收。

默认版和 Android 版 Go race 各用五个 GitHub runner。两个 runner 各执行四个
`store` 分片，两个 runner 各执行一个 `internal/api` 分片，其余包在独立
runner 上运行完整的 `go test -race -json`。分片依据实际二进制列出的 Test、
Fuzz 种子测试和 Example，使用锚定选择器和 `-test.count=1`。
`store` 分组参考 [CI 计时报告](https://github.com/leizd/DeepSeek-Infra/actions/runs/45959038227)
中耗时最长的 48 项，其余用例使用剩余用例的平均时长。

两个汇总作业验证同一提交、运行编号、Go 版本、构建标签和完整测试目录，并复核
逐组原始日志，拒绝遗漏、重复、缓存结果、失败或新增跳过。Android 覆盖率在独立
runner 上与 race 并行执行，Android 汇总作业要求覆盖率门槛和 race 同时通过。
`tests/native/go_race_baseline_v1.json` 绑定此前精确提交的通过记录，要求原有
默认1339项与 Android1323项顶层用例仍在，并显式保留唯一原有的向量生成器跳过。
这些计数包含该跳过，不能全部表述为通过。

每次 Go 测试调用限时 90 分钟。汇总作业按最早分组开始到最后分组结束的间隔，
核验每个完整变体的 150 分钟墙钟预算。完整分组结果和 95% 覆盖率分别验收。
原有汇总产物名继续使用，`native-complete-go-race-v2` 报告分别列出 `store`、
`internal/api` 和其余包的日志。分片构建日志与二进制 SHA256 记录在对应的分片产物中。
编译二进制和缓存留在云端临时目录，下载范围仅含报告。JSON framing 使用
Go 官方 [`test2json`](https://pkg.go.dev/cmd/test2json) 的独立测试二进制模式。

专用分支不会自动触发主 CI；在已经审阅、授权上传的快照上手动启动：

```powershell
gh workflow run ci.yml --repo leizd/DeepSeek-Infra --ref codex/rust-cloud/20261010
gh run list --repo leizd/DeepSeek-Infra --workflow ci.yml --branch codex/rust-cloud/20261010 --limit 3 --json databaseId,headSha,status,conclusion,url
gh run watch <run-id> --repo leizd/DeepSeek-Infra --exit-status --interval 60
```

云端运行使用远端提交。未上传的修改必须先冻结、审阅并取得具体上传授权；
核对运行的 `headSha` 与该快照一致，再把通过的结果用于当前源码。
保留失败作业和精确提交证据；Go/Docker 的通过不能替代其他发布门槛。

2026-10-11 已授权的 Go 到期测试修复已上传为
`9dd2ea89eecc19b93b2afbd69b412b61d85601a7`，树为
`a5dbe4d362b30f2c0e785843499e27b952c3fd24`。
[Go/Docker 云端运行 38101509722](https://github.com/leizd/DeepSeek-Infra/actions/runs/38101509722)
在该精确提交上完成，14 项 Go/Docker 作业全部通过，包括默认和 Android 的
普通测试、race、Android 兼容 SQLite 检查及实际原生进程边界。默认覆盖率为
10277/10816 = 95.016642%，Android 为 10103/10626 = 95.078110%，
两者均达到原有 95% 门槛。只取回 1,259,118 字节报告，源码匹配与结果记录于
`artifacts/native-20261011-go-docker-cloud-retry/cloud-evidence.json`。
整条 CI 仍有 6 项其他失败；先前运行 `38098810886` 的 race 失败记录保留。

编译缓存、下载的依赖、Docker 镜像层和验证卷位于云端 Runner。
没有配置持久化云端缓存的作业会在 Runner 结束时释放临时产物。
收集时只下载覆盖率文件、作业状态和小型证据；不下载 Go/Cargo 缓存、镜像归档或卷。
用户已经授权清理迁移后不再需要的本机缓存。2026-10-11 清理了两个专用 Go 缓存目录、
1354 个项目归档、43 个停止的任务容器、14 个任务镜像和 64 个选定构建记录，
清空两个任务编译缓存卷；没有执行 system/volume prune。
全部 25 个卷对象和 23 个保留卷内容均已校验保留，3574 个源码文件及 Git 状态一致。
标准离线压缩后，观察到 C: 新增约 1.7 GiB、D: 新增约 73.6 GiB 可用空间。
34 个项目归档（约 18.3 MiB）的补充删除被自动审批拒绝，保留精确名单；
21 个引用相关的任务构建记录也保留，避免影响其他缓存依赖。
Docker 已恢复关闭状态。详见 `artifacts/native-20261011-go-docker-cloud/cleanup-summary.json`。
云端运行不会自动移动用户的旧数据，也不需要取回编译缓存或镜像。

执行位置与原始证据记录在
`artifacts/native-20261011-go-docker-cloud/{policy.json,dispatch.json}`。
全项目迁移在该时点继续保留 `NOT_READY`，直到实际工作负载、恢复、平台和发布证据全部满足要求；最终 5.0.0 GA 交付状态见 [5.0.0 发布说明](releases/5.0.0.md) 与 `release/native_runtime_5_0_evidence_v1.json`（`DELIVERED`）。

依据：[GitHub Go 验证文档](https://docs.github.com/en/actions/tutorials/build-and-test-code/go)，
[GitHub 依赖缓存文档](https://docs.github.com/en/actions/concepts/workflows-and-actions/dependency-caching)，
[Docker 的 GitHub Actions 指南](https://docs.docker.com/guides/gha/)。

## Android 构建和模拟器验收

[Native Android cloud workflow](../.github/workflows/native-android-cloud.yml)
在已上传的 `codex/rust-cloud/android-platform-*` 分支 push、main 的 PR 候选或手动触发时执行。
独立记录 APK 源码提交、事件、ref、run/attempt 和两份 APK 的 SHA256；源码 push 与 PR 合并候选分别验收。
Go、Rust、Java/Gradle、NDK 和双 ABI APK 构建，以及 API 24、26、28、30、34 的 x86_64 模拟器验收都在云端。
APK 仅在同次云端作业间传递，本机只收集 JSON/日志，不下载 APK、编译缓存或模拟器镜像。

设备验收安装隔离的 debug applicationId，清空该云端测试沙盒，运行源码登记的全部 Java instrumentation 方法。
[报告校验器](../scripts/verify_native_android_cloud.py) 逐一要求方法开始和成功结束，拒绝跳过、重复、缺失或只有成功摘要的日志。
构建检查还核对两 ABI 载荷、产品资产哈希和 APK 中无 Python 文件。

当前 Android 包包含 Go 启动器与控制面、Rust 网关与 worker。启用 `local_ai_models` 后，作业先将签名 APK 传到模拟器，再由 Android Package Manager 安装。传输和安装分别保留日志。
带模型的 API 24 作业使用 Android 7 AOSP x86_64 镜像，并保留 ADB 启动和模拟器内核日志。应用测试在断网的普通应用沙盒中执行。
[ARM64 设备校验器](../scripts/verify_native_android_arm64_device.py) 也会按 APK 清单运行离线模型用例。真机验收使用已断网的测试手机，通过 USB ADB 连接。

2026-10-19 的精确源码 `286bd0e1` 已构建两 ABI APK，并在 API34 完成七项仪器测试；
API24 的原生进程就绪失败，整组设备验收仍失败。仅有 logcat 和 Java 超时堆栈不足以定位子进程退出原因。
后续运行在确认源码/APK并成功重置隔离 debug 沙盒后，额外读取该沙盒
`.native-runtime-logs/{native-launcher,gateway,control,worker}.log` 的末尾各最多 128 KiB；缺失日志明确标记不可用。
源绑定失败时不读取应用私有目录。APK、数据库、凭据、缓存和镜像均不下载。

历史上的 [Control RPC development workflow](https://github.com/leizd/DeepSeek-Infra/blob/ebd3b5be296cc03719e2e28da290c56c6242f5e1/.github/workflows/control-rpc-development.yml) 运行了选定的 config/lifecycle race 回归。当前控制面回归、默认和 Android 版 Go race 与覆盖率由 [主 CI](../.github/workflows/ci.yml) 验证。


## API24 SQLite 连接诊断

精确7d4497af / Android39251758715再次在API34通过全部七项，在API24失败。
子进程stderr首次证明Go control反复拒绝SQLite连接，消息为
`sqlite3: invalid _pragma: sqlite3: disk I/O error`；此时不能把Rust linker的兼容警告当作退出根因。
连接诊断识别SQLite错误对象、主错误码值和扩展错误码值，保留实际extended code。
只有原始错误链包含OS原因时才记录errno数值；缺失OS证据明确为`errno=UNAVAILABLE`。
原错误链、连接拒绝及所有持久化配置不变。
不改变WAL、同步、文件锁、控制schema或写入权，也不重试未知远端副作用。

设备报告只增加`uname -r/-m`两项固定内核事实，用于区分运行内核和VFS失败位置；
这些不是成功工作负载或平台验收。缺失内核事实明确标记不可用。
调试沙盒日志改用带远端退出状态的`adb shell -T`；`exec-out`可把缺失文件的错误作为成功传输输出，
因此旧7d报告中71字节的worker错误文本虽标记COLLECTED，不能证明worker存在。
该次Android快照仍缺Rust worker；其报告不能证明生产/ARM64/完整迁移资格。

参考：[固定SQLite VFS实现](https://github.com/ncruces/go-sqlite3/blob/v0.35.6/vfs/README.md)
与[ADB shell选项](https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/docs/user/adb.1.md)。
ad7131b9的实际API24镜像报告内核`3.10.0+`，API34报告Linux6.1，缺失worker日志已正确标记不可用。
VFS文档要求OFD锁依赖Linux3.15且不同锁族并发访问不兼容；旧内核兼容性是有源码依据的线索，
还不是实际失败syscall的观测。不能直接换锁族、降低SDK或跳过API24来取得绿色结果。

固定版本的[连接实现](https://github.com/ncruces/go-sqlite3/blob/091633ebb62b0c78988d3e079149333b36337599/conn.go)
以`%w`保留pragma错误链；没有附加消息或OS信息时可以返回错误码值。
[错误类型实现](https://github.com/ncruces/go-sqlite3/blob/091633ebb62b0c78988d3e079149333b36337599/error.go)
允许三种表示通过`errors.As`转换为`ExtendedErrorCode`。因此已撤回上游字符串抹除错误链的推断。
fc5ef9c4/开发运行39350633836实际复现了旧诊断漏识别三条错误码值路径，其原有检查通过。
修复后仍须核对新提交的Go回归、原覆盖率和真实设备报告，不能把错误诊断改进当作API24修复。

## Android database locking on older kernels

The APK and Linux Android-tagged Go gates use the pinned driver's official
`sqlite3_flock` build variant, together with `deepseek_android`. The same
WAL/shared-memory support, busy timeout, defensive configuration, `query_only`
cache, schema, writer lease and coverage floors remain required. There is no
no-lock/dot-lock fallback and the minimum Android API remains 24. The preceding
real API24 run returned `SQLITE_IOERR_RDLOCK` (2314) on Linux 3.10.0+; the
upstream default OFD implementation requires Linux 3.15. The original driver's
OS errno was unavailable, so do not invent one from the kernel version.

The JVM-owned lease in the following paragraph describes the earlier shadow
APK. The helper is now instrumentation-only; the current managed entry uses
the Go-owned control-file guard described below.

BSD locks are not compatible with concurrent POSIX/OFD SQLite users. Before
spawning control, Android startup acquires a whole-database POSIX exclusive
lock in the Java parent. The Go child uses the separate BSD family, while
older POSIX/OFD readers and writers are mechanically excluded. This descriptor
never executes SQL, checkpoints a WAL or writes a row. A process-wide canonical
path registry prevents a second Java open/close from releasing the first
process-owned POSIX lock. No other Java component opens the Go control database.
The lease stays held until the actual bound child exits, including cancellation
and delayed shutdown; new startup refuses an existing legacy holder. Final-file
and control-directory symlinks fail before opening the database.

Keep Android Auto Backup enabled. The existing manifest has no custom backup
agent or foreground-backup override; Android documents that Auto Backup shuts
down the app. This source fact does not substitute for complete backup/restore
or process-group kill acceptance. The device suite must retain all seven
original methods and qualify the two added lock methods, including real
separate-process probes, duplicate JVM acquisition, premature close while a
child lives, legacy-owner refusal and reopen after exit. A recreated supervisor
waits at most three seconds for a registered bound child using a monitor
notification; it never opens a duplicate descriptor during the wait. This
handoff happens outside the spawn/shutdown monitor so UI cancellation stays
available, and a late exit waiter must not release the successor's lease. Probe payloads are
restricted to the test APK and never open SQLite or read/write database bytes.

References: [pinned VFS locking contract](https://github.com/ncruces/go-sqlite3/blob/091633ebb62b0c78988d3e079149333b36337599/vfs/README.md),
[Java file-lock descriptor lifetime](https://docs.oracle.com/javase/8/docs/api/java/nio/channels/FileLock.html),
[Android Auto Backup lifecycle](https://developer.android.com/identity/data/autobackup).
This repair does not by itself qualify Rust worker availability, Go production ownership,
ARM64 device execution or the complete zero-Python product; at this checkpoint `NOT_READY`
remained until their original evidence gates passed. The final 5.0.0 GA delivery is recorded in the [5.0.0 release notes](releases/5.0.0.md) and `release/native_runtime_5_0_evidence_v1.json` (`DELIVERED`).

For managed native Android control, Go must own the legacy SQLite exclusion;
the JVM lock used by the shadow APK cannot authorize native database creation.
`store.OpenControl` first performs the original signed-origin and read-only
foreign-store checks, then acquires the process guard and repeats admission
before opening the writer. The required Android build tags remain
`deepseek_android,sqlite3_flock`. A native authority build without the BSD tag
fails before creating its database.

The tracked VFS keeps one full-file POSIX guard in the actual Go writer process.
Its bounded physical-file pool defers same-inode descriptor closes until the
guard and remaining SQLite connections finish. Each logical connection receives
fresh SHM, mmap and file-control state; the OS IO handle is reused only after its
SQLite lock is released. Native readonly observers do not claim a writer guard.
The wrapper preserves the pinned Linux VFS's F2FS atomic file-control interface.
Pending atomic state is aborted before a handle can be reused. A failed abort
quarantines that inode, refuses new native opens and remains visible at guard
release even when SQLite's close API drops the original VFS error. Adapter fault
fixtures are distinct from qualification on an actual F2FS device.
Other Go code must use the SQLite adapter to access a live control database;
raw same-process database reads followed by `close()` would invalidate POSIX
locks. See [SQLite's descriptor-close warning](https://sqlite.org/howtocorrupt.html#_posix_advisory_locks_canceled_by_a_separate_thread_doing_close_).

The development workflow requires actual independent-process lock probes,
64 readonly open/close cycles with bounded descriptor growth, acknowledged-row
recovery after owner SIGKILL, and a temporary eager-close copy that must fail
at the lost-lock assertion. These host checks do not qualify Android devices,
the default authoritative APK, ARM64, VM-lifetime recovery, or all product features.
The default APK now requires four signed packaged images: the managed Go
launcher, Go control process, Rust worker and Rust gateway. Both the staging
and final-APK inspectors verify every role before accepting the artifact. The
Java entry starts only the Go launcher; it never opens or precreates a control
database. The Go launcher resolves the APK's immutable native-library filenames
and performs its existing signed native-origin bootstrap and private RPC setup.
The public readiness response must report Go authoritative ownership and an
active production writer; a shadow backend cannot satisfy APK startup.

The JVM retains the write end of the launcher's standard-input lifetime pipe.
Actual EOF cancels the Go root context, after which its guardians stop the native
child tree. Unknown protocols, non-pipe inputs and descriptor exhaustion refuse
admission. A host pipe test and a temporary omitted-cancellation negative copy
are required in the development workflow. These tests are not actual JVM-death
or device proof. The Android cache directory reaches native children through
TMPDIR; the ML Kit bridge address/credential reaches only the Rust gateway.

Real API24/API34 and ARM64 managed startup, JVM SIGKILL with native descendants,
intermediate API/seccomp behavior, all retained features, long-lived credential
renewal, complete recovery and release Evidence were unqualified at this checkpoint; `NOT_READY`
remained until their original platform and whole-product gates passed. The final 5.0.0 GA delivery is recorded in the [5.0.0 release notes](releases/5.0.0.md) and `release/native_runtime_5_0_evidence_v1.json` (`DELIVERED`).
