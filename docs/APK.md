# Android APK 打包说明

<!-- docs-language-switcher:start -->
[中文](../README.md) / [English](../README.en.md)
<!-- docs-language-switcher:end -->

适用版本：v5.0.0。

Android APK 用 WebView 打开同一套 React 工作区。`libdeepseek_launch.so` 在应用内监督 `libdeepseek_control.so`、`libdeepseek_worker.so` 和 `libdeepseek_gateway.so`。网关通过回环地址服务 WebView，运行时状态保存在应用私有目录。Android 平台进程提供 ML Kit OCR，Rust 持久化提取结果。[原生进程与 OCR 实现](../android/app/src/main/java/com/deepseek/mobile/NativeRuntime.java)

## 构建环境

- 构建 `arm64-v8a` 与 `x86_64` 两种 ABI。应用的最低 API 为 24，编译与目标 API 为 34。
- 云端工作流使用 JDK 17、Gradle 8.9、Android SDK 34、Build Tools 34.0.0、NDK 27.3.13750724、Rust 1.85.0、Go 1.27.1 和 Node 24。以 [Android 云端工作流](../.github/workflows/native-android-cloud.yml) 的当前配置为准。
- Gradle 调用 [原生构建脚本](../scripts/build_android_native.py) 生成双 ABI 二进制，并单独构建 React assets。可通过 `DEEPSEEK_BUILD_PYTHON` 选择构建机的 Python，APK 内运行 Go、Rust 和 Android 平台代码。

## 构建与运行

默认走云端 `package` 作业。具备上述工具链的构建机可执行同一构建命令。

```powershell
npm ci --prefix frontend
gradle -p android --no-daemon --console=plain :app:assembleDebug :app:assembleDebugAndroidTest
```

应用 APK 位于 `android/app/build/outputs/apk/debug/app-debug.apk`，测试 APK 位于 `android/app/build/outputs/apk/androidTest/debug/app-debug-androidTest.apk`。测试时请使用同一次构建的应用与测试 APK。安装应用后，打开 DeepSeek Infra 启动本机原生进程。[Gradle 配置](../android/app/build.gradle)

## 验收与发布

云端工作流在 API 24、26、28、30、34 上验证同一提交的 APK 与 instrumentation。`arm64-v8a` 真机报告单独收集，正式发布证据绑定提交、APK 和结果报告。获取面向用户的正式资产请看对应版本 release。[5.0.0 发布说明](releases/5.0.0.md) · [发布证据索引](EVIDENCE_INDEX.md)
